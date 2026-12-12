// Load dsh's installed pi-ai package without adding it to this app's bundle.
import { access, readFile } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { say, UserError } from './i18n.mjs'

export async function findPackageDir(name, start) {
  let directory = start
  while (true) {
    const candidate = join(directory, 'node_modules', ...name.split('/'))
    try {
      await access(join(candidate, 'package.json'))
      return candidate
    } catch {
      const parent = dirname(directory)
      if (parent === directory) {
        throw new UserError(say(`找不到 DSH 依赖 ${name}。`, `DSH's dependency ${name} was not found.`))
      }
      directory = parent
    }
  }
}

export async function loadPi(dshRoot) {
  const piRoot = await findPackageDir('@earendil-works/pi-ai', dshRoot)
  let version = 'unknown'
  try {
    version = JSON.parse(await readFile(join(piRoot, 'package.json'), 'utf8')).version ?? version
  } catch {}
  const incompatible = () => new UserError(say(
    `这个 DSH 自带的 pi-ai ${version} 与 Doctor 不兼容，请更新 DSH Desktop。`,
    `The pi-ai ${version} in this DSH is not compatible with Doctor; update DSH Desktop.`,
  ))

  let index
  let all
  try {
    index = await import(pathToFileURL(join(piRoot, 'dist/index.js')).href)
    all = await import(pathToFileURL(join(piRoot, 'dist/providers/all.js')).href)
  } catch {
    throw incompatible()
  }
  const { envApiKeyAuth } = index
  const { builtinModels, builtinProviders } = all
  if (![envApiKeyAuth, builtinModels, builtinProviders].every(value => typeof value === 'function')) {
    throw incompatible()
  }

  const protocols = new Map()
  // Every API pi-ai ships lives in dist/api/<api>.lazy.js and exports one
  // factory, so any protocol a route names can be loaded without a table here
  // that falls behind pi-ai's.
  async function protocol(api) {
    if (protocols.has(api)) return protocols.get(api)
    const unsupported = () => new UserError(say(`不支持的 AI 协议：${api}`, `Unsupported AI protocol: ${api}`))
    if (!/^[a-z0-9-]+$/.test(String(api))) throw unsupported()
    let loaded
    try {
      loaded = await import(pathToFileURL(join(piRoot, 'dist/api', `${api}.lazy.js`)).href)
    } catch {
      throw unsupported()
    }
    const factory = Object.values(loaded).find(value => typeof value === 'function')
    if (!factory) throw unsupported()
    const implementation = factory()
    protocols.set(api, implementation)
    return implementation
  }

  return { builtinModels, builtinProviders, envApiKeyAuth, protocol, incompatible }
}
