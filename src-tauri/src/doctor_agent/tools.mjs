// The doctor's hands: what the model may look at and, in repair mode, change.
//
// Reading is limited to the dsh folder (DSH_HOME) and the installed dsh
// package; writing to DSH_HOME alone, outside node_modules. Secrets files are
// never opened. Everything shown to the model is redacted first, and every
// change is backed up into one folder that the app can put back in one click.
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { copyFile, mkdir, readdir, readFile, realpath, rename, rm, stat, writeFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { homedir } from 'node:os'
import { basename, dirname, isAbsolute, join, relative, resolve } from 'node:path'
import { say } from './i18n.mjs'

const WINDOWS = process.platform === 'win32'
const MAX_FILE = 512 * 1024
const MAX_LINES = 300
const MAX_ENTRIES = 200
const MAX_HITS = 40
const MAX_SCANNED = 4000
const MAX_EDITS = 10
const PLUGIN_TIMEOUT = 240000
/** How long output may still arrive after a child exits, from a grandchild holding its pipes. */
const EXIT_GRACE = 1000
export const REDACTED = '<redacted>'

/** Files that hold secrets, and the backups this module writes. */
const DENY = [
  /[\\/]\.credentials\.ya?ml$/i,
  /[\\/]\.env(\.[^\\/]*)?$/i,
  /\.(pem|key|p12|pfx|crt)$/i,
  /[\\/]doctor-backups([\\/]|$)/i,
]

/** A refusal the model can read and work around; nothing was changed. */
export class Refused extends Error {}

const escape = text => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

export function makeRedactor(dshHome) {
  const home = homedir()
  const swaps = []
  const add = (path, shown) => {
    if (!path) return
    const flags = WINDOWS ? 'gi' : 'g'
    swaps.push([new RegExp(escape(path), flags), shown])
    if (WINDOWS) swaps.push([new RegExp(escape(path.replace(/\\/g, '/')), flags), shown])
  }
  const norm = path => (WINDOWS ? String(path).replace(/\\/g, '/').toLowerCase() : String(path))
  const inside = !!home && norm(dshHome).startsWith(norm(home))
  if (dshHome && !inside) add(dshHome, '<DSH_HOME>')
  add(home, '~')
  return function redact(text) {
    let out = String(text)
    for (const [pattern, shown] of swaps) out = out.replace(pattern, shown)
    return out
      .replace(/(https?:\/\/)[^\s/@"']+@/gi, `$1${REDACTED}@`)
      .replace(/([A-Za-z0-9_.-]*?(?:api[_-]?key|apikey|token|secret|password|passwd|authorization|credential|cookie)["']?\s*[:=：]\s*["']?)([^\s"',;}]+)/gi, `$1${REDACTED}`)
      .replace(/(Bearer\s+)[^\s"',;]+/gi, `$1${REDACTED}`)
      .replace(/(^|[^A-Za-z0-9_-])sk-[A-Za-z0-9_-]{16,}/g, `$1${REDACTED}`)
  }
}

function same(a, b) {
  return WINDOWS ? a.toLowerCase() === b.toLowerCase() : a === b
}

function within(root, path) {
  const rel = relative(root, path)
  return rel === '' || (!!rel && !rel.startsWith('..') && !isAbsolute(rel))
}

async function real(path) {
  try {
    return await realpath(path)
  } catch {
    // Not there yet: resolve the nearest folder that is, and put the missing
    // names back on top. Resolving only the parent would leave a link higher
    // up unresolved, and a write there would follow it out of the root.
    const parent = dirname(path)
    if (parent === path) return path
    return join(await real(parent), basename(path))
  }
}

/**
 * Kill a child and everything it started. `dsh plugin` runs pnpm or npm,
 * which run their own children; killing only the first leaves them writing
 * node_modules and the lock file after the run has been called off. The agent
 * itself is in a process group of its own (see process.rs), so the app's
 * cancel already takes all of this; this is for the agent's own time limit.
 */
function killTree(pid) {
  if (!pid) return
  if (WINDOWS) {
    spawnSync('taskkill', ['/T', '/F', '/PID', String(pid)], { windowsHide: true, stdio: 'ignore' })
    return
  }
  const children = new Map()
  try {
    for (const line of execFileSync('ps', ['-A', '-o', 'pid=,ppid='], { encoding: 'utf8' }).split('\n')) {
      const [child, parent] = line.trim().split(/\s+/).map(Number)
      if (!child || !parent) continue
      if (!children.has(parent)) children.set(parent, [])
      children.get(parent).push(child)
    }
  } catch {}
  const all = []
  const walk = id => {
    all.push(id)
    for (const child of children.get(id) ?? []) walk(child)
  }
  walk(pid)
  for (const id of all) {
    try {
      process.kill(id, 'SIGKILL')
    } catch {}
  }
}

function parseJsonOrYaml(yaml, file, text) {
  if (/\.ya?ml$/i.test(file)) {
    const error = yaml.parseAllDocuments(text).flatMap(document => document.errors)[0]
    return error ? `not valid YAML: ${String(error.message).split('\n')[0]}` : undefined
  }
  if (/\.json$/i.test(file)) {
    try {
      JSON.parse(text.replace(/^﻿/, ''))
    } catch (error) {
      return `not valid JSON: ${error.message}`
    }
  }
  return undefined
}

/** Every change of one repair run, in one folder, with a manifest the app reads to undo it. */
class Backup {
  constructor(dir, profile) {
    this.dir = dir
    this.profile = profile
    this.entries = []
    this.changes = []
    this.reinstall = false
    this.count = 0
  }

  has(path) {
    return this.entries.some(entry => same(entry.path, path))
  }

  async ready() {
    await mkdir(this.dir, { recursive: true })
  }

  /** Keep the file as it is now, once per run: undo goes back to the start. */
  async keep(path) {
    if (this.has(path)) return
    await this.ready()
    const exists = await stat(path).then(s => s.isFile(), () => false)
    if (!exists) {
      this.entries.push({ path, action: 'create' })
      return
    }
    const saved = `${++this.count}-${basename(path)}`
    await copyFile(path, join(this.dir, saved))
    this.entries.push({ path, action: 'restore', saved })
  }

  async moveAway(path) {
    await this.ready()
    const saved = `${++this.count}-${basename(path)}`
    if (this.has(path)) {
      // Already kept as it was at the start; the current copy is not needed.
      await rm(path, { force: true })
    } else {
      await rename(path, join(this.dir, saved)).catch(async () => {
        await copyFile(path, join(this.dir, saved))
        await rm(path, { force: true })
      })
      this.entries.push({ path, action: 'restore', saved })
    }
  }

  /**
   * Whether the files backed up since entry `mark` are still as they were
   * backed up: a command that failed before touching them changed nothing.
   */
  async unchangedSince(mark) {
    for (const entry of this.entries.slice(mark)) {
      if (entry.action === 'create') {
        if (await stat(entry.path).then(() => true, () => false)) return false
        continue
      }
      const now = await readFile(entry.path).catch(() => undefined)
      const was = await readFile(join(this.dir, entry.saved)).catch(() => undefined)
      if (!now || !was || !now.equals(was)) return false
    }
    return true
  }

  /** Forget the entries since `mark`, as if they had never been backed up. */
  async dropSince(mark, reinstall) {
    for (const entry of this.entries.splice(mark)) {
      if (entry.saved) await rm(join(this.dir, entry.saved), { force: true })
    }
    this.reinstall = reinstall
    await this.flush()
  }

  async note(change) {
    this.changes.push(change)
    await this.flush()
  }

  async flush() {
    if (!this.entries.length) {
      // Nothing left to undo: no manifest, so the app sees no change.
      await rm(join(this.dir, 'manifest.json'), { force: true })
      return
    }
    await this.ready()
    await writeFile(join(this.dir, 'manifest.json'), JSON.stringify({
      version: 1,
      created: new Date().toISOString(),
      profile: this.profile,
      reinstall: this.reinstall,
      entries: this.entries,
      changes: this.changes,
    }, null, 2))
  }
}

export function createTools({ dshHome, dshRoot, profileDir, profile, backupDir, mode, emit }) {
  const redact = makeRedactor(dshHome)
  const require = createRequire(join(dshRoot, 'package.json'))
  let yaml
  try {
    yaml = require('yaml')
  } catch {}
  const backup = backupDir ? new Backup(backupDir, profile) : undefined
  const roots = { read: [], write: [] }
  const rootsReady = (async () => {
    const home = await real(dshHome)
    const pkg = await real(dshRoot)
    roots.read = [home, pkg]
    roots.write = [home]
  })()

  function expand(requested) {
    let path = String(requested ?? '').trim()
    if (!path) throw new Refused('path is required')
    if (path === '~' || path.startsWith('~/') || path.startsWith('~\\')) path = join(homedir(), path.slice(1))
    else if (path.startsWith('<DSH_HOME>')) path = join(dshHome, path.slice('<DSH_HOME>'.length))
    return resolve(path)
  }

  async function target(requested, kind) {
    await rootsReady
    const path = await real(expand(requested))
    const allowed = kind === 'write' ? roots.write : roots.read
    if (!allowed.some(root => within(root, path))) {
      throw new Refused(kind === 'write'
        ? `${requested} is outside DSH_HOME; only files under DSH_HOME may be changed`
        : `${requested} is outside DSH_HOME and the dsh install; nothing else can be read`)
    }
    if (DENY.some(pattern => pattern.test(path))) throw new Refused(`${requested} holds secrets or backups and is never opened`)
    if (kind === 'write' && path.split(/[\\/]/).includes('node_modules')) {
      throw new Refused('files inside node_modules are installed code and are never edited; use the plugin tool to reinstall or remove a plugin')
    }
    return path
  }

  const shown = path => redact(path).replace(/\\/g, '/')
  const step = (zh, en) => emit?.({ event: 'step', text: say(zh, en) })

  async function listDir({ path }) {
    const dir = await target(path, 'read')
    step(`查看 ${shown(dir)}`, `List ${shown(dir)}`)
    const entries = await readdir(dir, { withFileTypes: true })
    const lines = []
    for (const entry of entries.slice(0, MAX_ENTRIES)) {
      if (entry.isDirectory()) lines.push(`${entry.name}/`)
      else {
        const size = await stat(join(dir, entry.name)).then(s => s.size, () => 0)
        lines.push(`${entry.name}  ${size} B`)
      }
    }
    if (entries.length > MAX_ENTRIES) lines.push(`… ${entries.length - MAX_ENTRIES} more`)
    return lines.join('\n') || '(empty)'
  }

  async function readText(file) {
    const info = await stat(file)
    if (!info.isFile()) throw new Refused('not a file')
    if (info.size > MAX_FILE) throw new Refused(`the file is ${info.size} bytes, too large to read`)
    const text = await readFile(file, 'utf8')
    if (text.includes('\u0000')) throw new Refused('binary file')
    return text
  }

  async function readFileTool({ path, start_line, max_lines }) {
    const file = await target(path, 'read')
    step(`读取 ${shown(file)}`, `Read ${shown(file)}`)
    const lines = (await readText(file)).split(/\r?\n/)
    const start = Math.max(1, Number.parseInt(start_line, 10) || 1)
    const count = Math.min(MAX_LINES, Math.max(1, Number.parseInt(max_lines, 10) || MAX_LINES))
    const slice = lines.slice(start - 1, start - 1 + count)
    const body = slice.map((line, index) => `${start + index}: ${redact(line).slice(0, 400)}`).join('\n')
    const rest = lines.length - (start - 1 + slice.length)
    return `${shown(file)} (${lines.length} lines)\n${body}${rest > 0 ? `\n… ${rest} more lines; pass start_line to read on` : ''}`
  }

  async function searchFiles({ path, text }) {
    const needle = String(text ?? '').toLowerCase()
    if (needle.length < 3) throw new Refused('text must be at least 3 characters')
    const dir = await target(path, 'read')
    step(`在 ${shown(dir)} 中搜索 “${String(text).slice(0, 40)}”`, `Search ${shown(dir)} for "${String(text).slice(0, 40)}"`)
    const hits = []
    let scanned = 0
    const walk = async (folder, depth) => {
      if (hits.length >= MAX_HITS || scanned >= MAX_SCANNED || depth > 8) return
      let entries
      try {
        entries = await readdir(folder, { withFileTypes: true })
      } catch {
        return
      }
      for (const entry of entries) {
        if (hits.length >= MAX_HITS || scanned >= MAX_SCANNED) return
        const full = join(folder, entry.name)
        if (entry.isDirectory()) {
          // Nested dependency trees are huge; the folder asked for is searched, not what it pulls in.
          if (entry.name === '.git' || entry.name === 'doctor-backups' || (entry.name === 'node_modules' && folder !== dir)) continue
          await walk(full, depth + 1)
        } else if (entry.isFile() && !DENY.some(pattern => pattern.test(full)) && /\.(m?js|cjs|ts|json|ya?ml|md|log|txt)$/i.test(entry.name)) {
          scanned++
          let body
          try {
            const info = await stat(full)
            if (info.size > MAX_FILE) continue
            body = await readFile(full, 'utf8')
          } catch {
            continue
          }
          if (!body.toLowerCase().includes(needle)) continue
          body.split(/\r?\n/).forEach((line, index) => {
            if (hits.length < MAX_HITS && line.toLowerCase().includes(needle)) {
              hits.push(`${shown(full)}:${index + 1}: ${redact(line.trim()).slice(0, 240)}`)
            }
          })
        }
      }
    }
    await walk(dir, 0)
    return hits.length ? hits.join('\n') : `no match in ${scanned} files`
  }

  function needWrite() {
    if (mode !== 'repair' || !backup) throw new Refused('changes are only allowed after the user pressed the repair button')
  }

  async function editFile({ path, edits }) {
    needWrite()
    if (!Array.isArray(edits) || edits.length === 0 || edits.length > MAX_EDITS) {
      throw new Refused(`edits must be 1 to ${MAX_EDITS} {old, new} pairs`)
    }
    const file = await target(path, 'write')
    const exists = await stat(file).then(s => s.isFile(), () => false)
    let next
    let original = ''
    if (!exists) {
      if (edits.length !== 1 || edits[0]?.old !== '') throw new Refused(`${path} does not exist; to create it pass one edit with old "" and the whole content as new`)
      next = String(edits[0].new ?? '')
      if (next.includes(REDACTED)) throw new Refused(`a new file cannot contain ${REDACTED}`)
    } else {
      original = await readText(file)
      const bom = original.startsWith('﻿') ? '﻿' : ''
      const eol = original.includes('\r\n') ? '\r\n' : '\n'
      let lines = original.slice(bom.length).split(/\r?\n/)
      edits.forEach((edit, index) => {
        const where = `edits[${index}]`
        if (typeof edit?.old !== 'string' || typeof edit?.new !== 'string') throw new Refused(`${where} needs old and new strings`)
        if (!edit.old) throw new Refused(`${where}.old is empty; copy the exact current text you replace`)
        if (edit.new.includes(REDACTED)) throw new Refused(`${where}.new contains ${REDACTED}; leave lines with hidden values alone`)
        const view = lines.map(line => redact(line))
        const joined = view.join('\n')
        let old = edit.old.replace(/\r\n/g, '\n')
        // Copied straight out of read_file with its line numbers still on.
        if (old.split('\n').every(line => /^\d+: /.test(line))) old = old.replace(/^\d+: /gm, '')
        const at = joined.indexOf(old)
        if (at < 0) throw new Refused(`${where}: old was not found (copy it from read_file without the "N: " prefixes)`)
        if (joined.indexOf(old, at + 1) >= 0) throw new Refused(`${where}: old occurs more than once; include more surrounding text`)
        const first = joined.slice(0, at).split('\n').length - 1
        const last = first + old.split('\n').length - 1
        for (let line = first; line <= last; line++) {
          if (view[line] !== lines[line]) throw new Refused(`${where}: line ${line + 1} holds a hidden value or your home path and cannot be edited`)
        }
        const block = lines.slice(first, last + 1).join('\n')
        const offset = at - (joined.lastIndexOf('\n', at - 1) + 1)
        const replaced = block.slice(0, offset) + edit.new.replace(/\r\n/g, '\n') + block.slice(offset + old.length)
        lines = [...lines.slice(0, first), ...replaced.split('\n'), ...lines.slice(last + 1)]
      })
      next = bom + lines.join(eol)
      if (next === original) throw new Refused('the edits change nothing')
    }
    if (yaml) {
      const broken = parseJsonOrYaml(yaml, file, next)
      if (broken) throw new Refused(`after these edits the file would be ${broken}; nothing was changed`)
    }
    step(`修改 ${shown(file)}`, `Edit ${shown(file)}`)
    await backup.keep(file)
    await mkdir(dirname(file), { recursive: true })
    await writeFile(file, next)
    await backup.note(say(`${exists ? '修改' : '新建'}了 ${shown(file)}`, `${exists ? 'Edited' : 'Created'} ${shown(file)}`))
    return JSON.stringify({ done: true, file: shown(file), created: !exists })
  }

  async function setAside({ path }) {
    needWrite()
    const file = await target(path, 'write')
    if (!(await stat(file).then(s => s.isFile(), () => false))) throw new Refused(`${path} is not an existing file`)
    step(`移走 ${shown(file)}`, `Set aside ${shown(file)}`)
    await backup.moveAway(file)
    await backup.note(say(`把 ${shown(file)} 移进了备份`, `Moved ${shown(file)} into the backup`))
    return JSON.stringify({ done: true, file: shown(file) })
  }

  async function plugin({ action, package: name, version }) {
    needWrite()
    if (!['remove', 'reinstall', 'update'].includes(action)) throw new Refused('action must be remove, reinstall or update')
    if (typeof name !== 'string' || !/^(@[a-z0-9][\w.-]*\/)?[a-z0-9][\w.-]*$/i.test(name)) throw new Refused('package must be an npm package name')
    if (version !== undefined && !/^[\w.^~<>=*-]+$/.test(String(version))) throw new Refused('version must be a version or dist-tag')
    const manifest = JSON.parse(await readFile(join(profileDir, 'package.json'), 'utf8').catch(() => '{}'))
    const listed = manifest.dependencies?.[name]
    if (!listed) throw new Refused(`${name} is not a dependency of ${shown(profileDir)}/package.json`)
    let installed
    try {
      installed = JSON.parse(await readFile(join(profileDir, 'node_modules', ...name.split('/'), 'package.json'), 'utf8')).version
    } catch {}
    const spec = action === 'remove'
      ? name
      : `${name}@${version ?? (action === 'reinstall' ? installed ?? listed : 'latest')}`
    const pkg = JSON.parse(await readFile(join(dshRoot, 'package.json'), 'utf8'))
    const bin = typeof pkg.bin === 'string' ? pkg.bin : pkg.bin?.dsh
    if (!bin) throw new Refused('this dsh has no command-line entry')

    // Backed up and written down before the command runs, so a run cancelled
    // half way through the install can still be undone.
    const mark = backup.entries.length
    const reinstallBefore = backup.reinstall
    for (const file of ['package.json', 'pnpm-lock.yaml', 'cordis.yml', 'cordis.patch.yml']) {
      if (await stat(join(profileDir, file)).then(s => s.isFile(), () => false)) await backup.keep(join(profileDir, file))
    }
    backup.reinstall = true
    await backup.flush()
    step(
      action === 'remove' ? `移除插件 ${name}` : `重新安装插件 ${spec}`,
      action === 'remove' ? `Remove plugin ${name}` : `Reinstall plugin ${spec}`,
    )
    const args = [join(dshRoot, bin), 'plugin', '--profile', profile, action === 'remove' ? 'remove' : 'add', spec]
    const result = await new Promise(resolve => {
      const child = spawn(process.execPath, args, { cwd: profileDir, env: process.env, windowsHide: true })
      let output = ''
      let settled = false
      const keep = chunk => { output = (output + chunk).slice(-6000) }
      child.stdout.on('data', keep)
      child.stderr.on('data', keep)
      const timer = setTimeout(() => killTree(child.pid), PLUGIN_TIMEOUT)
      const done = result => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        resolve(result)
      }
      child.on('error', error => done({ code: -1, output: String(error.message) }))
      // 'close' waits for the pipes, which a grandchild can hold open after the
      // command itself has exited; 'exit' is the command ending.
      child.on('exit', code => {
        setTimeout(() => done({ code: code ?? -1, output }), EXIT_GRACE)
      })
      child.on('close', code => done({ code: code ?? -1, output }))
    })
    if (result.code !== 0) {
      const changed = !(await backup.unchangedSince(mark))
      if (changed) {
        await backup.note(say(
          `插件命令失败（退出码 ${result.code}），但已改动 profile 的插件文件`,
          `The plugin command failed (exit code ${result.code}) after changing the profile's plugin files`,
        ))
      } else {
        await backup.dropSince(mark, reinstallBefore)
      }
      return JSON.stringify({ done: false, exitCode: result.code, filesChanged: changed, output: redact(result.output).slice(-2500) })
    }
    await backup.note(action === 'remove'
      ? say(`移除了插件 ${name}`, `Removed plugin ${name}`)
      : say(`重新安装了插件 ${spec}`, `Reinstalled plugin ${spec}`))
    return JSON.stringify({ done: true, package: name, spec, before: installed ?? null, output: redact(result.output).slice(-1200) })
  }

  const read = [
    {
      name: 'list_dir',
      description: 'List one folder under DSH_HOME (~/.dsh) or the installed dsh package.',
      parameters: { type: 'object', properties: { path: { type: 'string', description: 'absolute path or ~/…' } }, required: ['path'] },
      run: listDir,
    },
    {
      name: 'read_file',
      description: `Read a text file under DSH_HOME or the installed dsh package, with line numbers ("N: text"), at most ${MAX_LINES} lines per call. Secrets show as ${REDACTED}; secrets files cannot be read.`,
      parameters: {
        type: 'object',
        properties: {
          path: { type: 'string', description: 'absolute path or ~/…' },
          start_line: { type: 'integer', minimum: 1 },
          max_lines: { type: 'integer', minimum: 1, maximum: MAX_LINES },
        },
        required: ['path'],
      },
      run: readFileTool,
    },
    {
      name: 'search_files',
      description: 'Find a piece of text (case-insensitive, not a regex) in the source, config and log files under one folder, e.g. an error message in the dsh package to find the code that throws it. Nested node_modules are skipped unless you search inside one.',
      parameters: {
        type: 'object',
        properties: { path: { type: 'string' }, text: { type: 'string' } },
        required: ['path', 'text'],
      },
      run: searchFiles,
    },
  ]
  const write = [
    {
      name: 'edit_file',
      description: `Change text in one file under DSH_HOME (not node_modules, not secrets files), after backing it up. Each edit: old = exact current text as read_file showed it, without the "N: " prefixes, unique in the file; new = its replacement. To create a missing file pass one edit with old "". YAML and JSON files must still parse afterwards. Lines that show ${REDACTED} or ~ cannot be edited. Up to ${MAX_EDITS} edits.`,
      parameters: {
        type: 'object',
        properties: {
          path: { type: 'string' },
          edits: {
            type: 'array',
            minItems: 1,
            maxItems: MAX_EDITS,
            items: { type: 'object', properties: { old: { type: 'string' }, new: { type: 'string' } }, required: ['old', 'new'] },
          },
        },
        required: ['path', 'edits'],
      },
      run: editFile,
    },
    {
      name: 'set_aside_file',
      description: 'Move one file under DSH_HOME into the backup, e.g. a stale lock or a corrupt state file. For a whole profile layer prefer editing it.',
      parameters: { type: 'object', properties: { path: { type: 'string' } }, required: ['path'] },
      run: setAside,
    },
    {
      name: 'plugin',
      description: `Remove, reinstall or update one third-party plugin of the ${profile} profile (a dependency in its package.json) with dsh's own \`dsh plugin --profile ${profile}\`. reinstall puts the installed version back (fixes missing or broken files); update installs version (default latest). Backs up the profile's package.json, lock file and config first. Needs the network; can take minutes.`,
      parameters: {
        type: 'object',
        properties: {
          action: { type: 'string', enum: ['remove', 'reinstall', 'update'] },
          package: { type: 'string' },
          version: { type: 'string' },
        },
        required: ['action', 'package'],
      },
      run: plugin,
    },
  ]
  const all = mode === 'repair' ? [...read, ...write] : read

  return {
    specs: all.map(({ name, description, parameters }) => ({ name, description, parameters })),
    async run(name, args) {
      const tool = all.find(entry => entry.name === name)
      if (!tool) return { text: `unknown tool ${name}`, error: true }
      try {
        return { text: await tool.run(args ?? {}), error: false }
      } catch (error) {
        const message = error instanceof Refused ? `refused: ${error.message}` : `failed: ${error?.message ?? error}`
        return { text: redact(message), error: true }
      }
    },
    changes: () => backup?.changes ?? [],
  }
}
