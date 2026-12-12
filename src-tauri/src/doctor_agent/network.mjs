// Route the request the way dsh routes its own: through dsh's proxy package,
// which reads HTTP(S)_PROXY / ALL_PROXY (http and https only) from the launch
// environment and installs undici's global dispatcher. Falls back to a direct
// connection when this dsh has no such package.
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { findPackageDir } from './pi.mjs'

// A proxy URL as it may be shown: scheme, host and port, never credentials.
function shown(proxy) {
  try {
    const url = new URL(String(proxy))
    return `${url.protocol}//${url.host}`
  } catch {
    return 'proxy'
  }
}

const DIRECT = { proxied: false, proxy: null, notes: [], async direct() {} }

/**
 * Install dsh's proxy policy for requests to `baseUrl`.
 * @returns whether that URL goes through a proxy, which one (for display),
 *   what the policy reported, and `direct()` to undo it for a retry.
 */
export async function routeLikeDsh(dshRoot, env, baseUrl) {
  let proxyModule
  try {
    const dir = await findPackageDir('@deepseek-ai/dsh-http-proxy', dshRoot)
    proxyModule = await import(pathToFileURL(join(dir, 'lib/index.js')).href)
  } catch {
    return DIRECT
  }
  const { installProxyFromEnvironment, proxyRouteFor } = proxyModule
  if (typeof installProxyFromEnvironment !== 'function' || typeof proxyRouteFor !== 'function') {
    return DIRECT
  }

  const notes = []
  // dsh hands the package its launch-environment snapshot, which answers
  // `get(name)` with `{ value }`; this is the same view of a plain object.
  const snapshot = {
    get(name) {
      const value = env?.[name]
      return value === undefined || value === null ? undefined : { value: String(value) }
    },
  }
  let dispose
  try {
    dispose = await installProxyFromEnvironment(snapshot, message => notes.push(String(message)))
  } catch (error) {
    notes.push(String(error?.message ?? error))
    return { ...DIRECT, notes }
  }
  let route = { proxied: false }
  try {
    if (baseUrl) route = proxyRouteFor(new URL(baseUrl))
  } catch {}
  return {
    proxied: route.proxied === true,
    proxy: route.proxied ? shown(route.proxy) : null,
    notes,
    async direct() {
      try {
        await dispose?.()
      } catch {}
    },
  }
}
