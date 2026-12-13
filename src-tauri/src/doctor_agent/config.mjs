// Read the same profile and credential layers dsh uses. Values never leave
// this process except as the authorization header of the configured AI call.
import { access, readFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { say } from './i18n.mjs'

// The user's name out of a path before it is shown or sent anywhere.
function tilde(text) {
  const home = homedir()
  return home ? String(text).split(home).join('~') : String(text)
}

function parseYaml(yaml, text, path) {
  try {
    return yaml.parse(text, {
      customTags: [{ tag: 'tag:yaml.org,2002:js', resolve: value => value }],
    })
  } catch {
    // The parser quotes the offending line. In a credential file that line can
    // itself be the secret, so never pass its message on.
    throw new Error(say(`无法解析 YAML 配置：${tilde(path)}`, `Could not parse the YAML configuration: ${tilde(path)}`))
  }
}

async function readYaml(yaml, path) {
  try {
    return parseYaml(yaml, await readFile(path, 'utf8'), path)
  } catch (error) {
    if (error?.code === 'ENOENT') return undefined
    throw error
  }
}

/**
 * The rows of a profile layer that do parse, when the file as a whole does
 * not. A layer is a list of plugin rows, one top-level `- ` item each, so it
 * is cut at those items and each is parsed alone: a typo in one plugin's row
 * no longer hides the model settings in another's. This is only for finding
 * the model; the file stays as broken as it is, for dsh and for the model to
 * see.
 */
function lenientRows(yaml, text) {
  const chunks = []
  let current = []
  for (const line of text.split(/\r?\n/)) {
    // A new row, a document marker, or anything else at the top level that is
    // not a comment starts a chunk of its own.
    if (/^(-(\s|$)|---|\.\.\.|[^\s#-])/.test(line) && current.length) {
      chunks.push(current.join('\n'))
      current = []
    }
    if (line === '---' || line === '...') continue
    current.push(line)
  }
  if (current.length) chunks.push(current.join('\n'))
  const kept = []
  let skipped = 0
  for (const chunk of chunks) {
    // A chunk of comments alone parses to null and is simply passed over.
    if (!chunk.trim()) continue
    try {
      const value = yaml.parse(chunk, {
        customTags: [{ tag: 'tag:yaml.org,2002:js', resolve: value => value }],
      })
      if (Array.isArray(value)) kept.push(...value)
      else if (value != null) skipped++
    } catch {
      skipped++
    }
  }
  return { rows: kept, skipped }
}

function rows(document) {
  return Array.isArray(document) ? document : []
}

function pluginConfig(document, id) {
  let config = {}
  for (const row of rows(document)) {
    if (row?.id === id || row?.name === id || row?.name === `@deepseek-ai/${id}` || row?.name === `@deepseek-ai/dsh-${id}`) {
      config = { ...config, ...(row.config ?? {}) }
    }
  }
  return config
}

function parseEnv(text) {
  const values = {}
  for (const line of text.split(/\r?\n/)) {
    const match = /^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)\s*$/.exec(line)
    if (!match) continue
    let value = match[2]
    if ((value.startsWith('"') && value.endsWith('"')) || (value.startsWith("'") && value.endsWith("'"))) {
      value = value.slice(1, -1)
    }
    values[match[1]] = value
  }
  return values
}

async function readEnv(path) {
  try {
    return parseEnv(await readFile(path, 'utf8'))
  } catch (error) {
    if (error?.code === 'ENOENT') return {}
    throw error
  }
}

function credentialFromRecord(record) {
  if (!record) return undefined
  if (record.kind === 'api-key') {
    return {
      type: 'api_key',
      ...(record.key === undefined ? {} : { key: record.key }),
      ...(record.env === undefined ? {} : { env: { ...record.env } }),
    }
  }
  return record.payload
}

export async function loadConfig(input) {
  const require = createRequire(join(input.dshRoot, 'package.json'))
  const yaml = require('yaml')
  const home = input.dshHome
  const profileDir = input.profileDir ?? join(home, 'profiles', 'web')
  const doctorNotes = []

  let credentialsDocument = {}
  try {
    credentialsDocument = (await readYaml(yaml, join(home, '.credentials.yaml'))) ?? {}
  } catch (error) {
    doctorNotes.push(`credentials file unusable, falling back to the environment: ${tilde(error.message)}`)
  }
  const refs = credentialsDocument.refs ?? {}
  const records = credentialsDocument.records ?? {}
  let homeEnv = {}
  try {
    homeEnv = await readEnv(join(home, '.env'))
  } catch (error) {
    doctorNotes.push(`.env file unusable: ${tilde(error.message)}`)
  }

  async function resolveRef(name) {
    if (!name) return undefined
    if (typeof refs[name] === 'string' && refs[name]) return refs[name]
    if (process.env[name]) return process.env[name]
    return homeEnv[name] || undefined
  }

  const credentials = {
    async read(providerId) {
      return credentialFromRecord(records[`llm-pi-ai/${providerId}`])
    },
    async list() {
      return Object.entries(records)
        .filter(([key]) => key.startsWith('llm-pi-ai/'))
        .map(([key, record]) => ({
          providerId: key.slice('llm-pi-ai/'.length),
          type: record.kind === 'api-key' ? 'api_key' : 'oauth',
        }))
    },
    async modify() {
      throw new Error(say('Doctor 是只读的，不会写入或刷新凭据。', 'Doctor is read-only and does not write or refresh credentials.'))
    },
    async delete() {
      throw new Error(say('Doctor 是只读的，不会删除凭据。', 'Doctor is read-only and does not delete credentials.'))
    },
  }

  const authContext = {
    env: resolveRef,
    async fileExists(path) {
      const expanded = path === '~' || path.startsWith('~/')
        ? join(homedir(), path === '~' ? '' : path.slice(2))
        : path
      try {
        await access(expanded)
        return true
      } catch {
        return false
      }
    },
  }

  // The model settings live in the very files most likely to be what broke
  // dsh. A file that does not parse is read row by row instead, for the rows
  // that do; the notes tell the model the file is broken, so it looks there.
  const broken = []
  async function layer(file) {
    const path = join(profileDir, file)
    let text
    try {
      text = await readFile(path, 'utf8')
    } catch (error) {
      if (error?.code !== 'ENOENT') doctorNotes.push(`${tilde(path)} cannot be read: ${tilde(error.message)}`)
      return []
    }
    try {
      return parseYaml(yaml, text, path) ?? []
    } catch {
      broken.push(file)
      const { rows: kept, skipped } = lenientRows(yaml, text)
      doctorNotes.push(`${tilde(path)} is not valid YAML, which is likely why dsh fails to start. Read row by row for the AI settings: ${kept.length} rows parse, ${skipped} part(s) do not.`)
      return kept
    }
  }
  const profileDocument = await layer('cordis.patch.yml')
  const baseDocument = await layer('cordis.yml')
  if (doctorNotes.length) {
    input.diagnostics = { ...(input.diagnostics ?? {}), doctorNotes }
  }

  return {
    providers: {
      ...pluginConfig(baseDocument, 'llm-pi-ai').providers,
      ...pluginConfig(profileDocument, 'llm-pi-ai').providers,
    },
    defaultModel: {
      ...pluginConfig(baseDocument, 'agent-default-model'),
      ...pluginConfig(profileDocument, 'agent-default-model'),
    },
    records,
    broken,
    resolveRef,
    credentials,
    authContext,
    // What dsh resolves its proxy from: real variables over ~/.dsh/.env.
    env: { ...homeEnv, ...process.env },
  }
}
