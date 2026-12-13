// The stdout protocol: one JSON object per line. Progress lines carry an
// `event`; the last line is the result, with `ok`.
import { say } from './i18n.mjs'

export function emit(event) {
  process.stdout.write(`${JSON.stringify(event)}\n`)
}

export function succeed(result) {
  process.stdout.write(`${JSON.stringify({ ok: true, ...result })}\n`)
}

function redact(message) {
  return message
    .replace(/(https?:\/\/)[^\s/@]+@/gi, '$1<redacted>@')
    .replace(/((?:api[_-]?key|token|secret|password|authorization)\s*[:=：]\s*)([^\s,;]+)/gi, '$1<redacted>')
    .replace(/(Bearer\s+)[^\s,;]+/gi, '$1<redacted>')
    .replace(/(^|[^A-Za-z0-9_-])sk-[A-Za-z0-9_-]{16,}/g, '$1<redacted>')
}

export function fail(error) {
  const message = redact(String(error?.message ?? error))
  let safe
  if (error?.user === true) {
    // Written for the user already: which proxy failed, which setting is missing.
    safe = message
  } else if (/fetch failed|ECONN|ENOTFOUND|EAI_AGAIN|network|socket|connection/i.test(message)) {
    safe = say('无法连接 AI 服务。请检查网络、DNS 和防火墙。', 'Could not reach the AI service. Check the network, DNS and firewall.')
  } else if (/401|403|unauthorized|credential|api key/i.test(message)) {
    safe = say('AI 服务拒绝了凭据（401/403）。请在 DSH 的模型设置中检查 API Key。', 'The AI service rejected the credentials (401/403). Check the API key in DSH\'s model settings.')
  } else if (/timeout|timed out|aborted/i.test(message)) {
    safe = say('AI 诊断超时。请检查网络或稍后重试。', 'The AI diagnosis timed out. Check the network or try again later.')
  } else {
    safe = message
  }
  const code = error?.user === true && typeof error.code === 'string' ? error.code : undefined
  process.stdout.write(`${JSON.stringify({ ok: false, error: safe.slice(0, 1200), ...(code ? { code } : {}) })}\n`)
}
