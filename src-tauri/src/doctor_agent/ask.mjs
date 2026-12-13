// The agent loop: the model looks around with read-only tools (and, after the
// user pressed "repair", changes things with backed-up ones) until it has an
// answer. Requests are routed the way dsh routes its own, with a direct retry
// when the proxy is what failed. Tool output is untrusted data.
import { say, UserError } from './i18n.mjs'
import { routeLikeDsh } from './network.mjs'
import { createTools } from './tools.mjs'

// What a request that never reached the service looks like, as opposed to one
// the service answered with an error.
const UNREACHABLE = /fetch failed|ECONN|ENOTFOUND|EAI_AGAIN|ETIMEDOUT|EHOSTUNREACH|ENETUNREACH|UND_ERR|socket|network|connect|TLS|certificate|proxy|tunnel/i

/** One model call; a slow one is cut here rather than by Rust's overall limit. */
const CALL_BUDGET = 90000
/** Model turns per run. A diagnosis reads a few files; a repair also changes and re-reads them. */
const STEPS = { diagnose: 12, repair: 20 }
const MAX_RESULT = 12000

async function attempt(models, model, context, options, budget) {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), budget)
  let result
  try {
    result = await models.completeSimple(model, context, { ...options, signal: controller.signal })
  } catch (error) {
    result = { stopReason: 'error', errorMessage: String(error?.message ?? error) }
  } finally {
    clearTimeout(timer)
  }
  // Cut by our own budget: the service may well have been reached and simply
  // be slow, which is not the network's fault and not worth a second try.
  if (controller.signal.aborted) return { ...result, stopReason: 'aborted', timedOut: true }
  return result
}

function unreachable(result) {
  return !result.timedOut
    && (result.stopReason === 'aborted'
      || (result.stopReason === 'error' && UNREACHABLE.test(result.errorMessage ?? '')))
}

function textOf(result) {
  return (result.content ?? [])
    .filter(block => block.type === 'text')
    .map(block => block.text)
    .join('')
    .trim()
}

export async function diagnose(input, { models, model, providerId, route, apiKey }, env, emit) {
  const mode = input.mode === 'repair' ? 'repair' : 'diagnose'
  const network = await routeLikeDsh(input.dshRoot, env, model.baseUrl)
  if (network.notes.length) {
    input.diagnostics = { ...(input.diagnostics ?? {}), proxyNotes: network.notes }
  }
  const tools = createTools({
    dshHome: input.dshHome,
    dshRoot: input.dshRoot,
    profileDir: input.profileDir,
    profile: input.profile ?? 'web',
    backupDir: mode === 'repair' ? input.backupDir : undefined,
    mode,
    emit,
  })

  // The diagnostics ride on the system prompt rather than on the first message,
  // so they survive however the conversation is cut.
  const diagnosticText = JSON.stringify(input.diagnostics ?? {}, null, 2)
  const systemPrompt = `${input.system}\n\n<diagnostics>\n${diagnosticText}\n</diagnostics>`
  const turns = (input.history ?? []).filter(message => message.role === 'user' || message.role === 'assistant')
  const firstUser = turns.findIndex(message => message.role === 'user')
  if (firstUser < 0) throw new UserError(say('没有要发送给 AI 的问题。', 'There is no question to send to the AI.'))
  // The card keeps only the text of earlier answers. pi-ai wants a whole
  // assistant message — it reads usage.totalTokens off each one to size the
  // context, and threw on the missing field once a follow-up or a repair
  // carried an earlier answer. Zero usage is read as unknown, and the context
  // is then estimated from the text instead.
  const noUsage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } }
  const messages = turns.slice(firstUser).map(message => {
    const content = [{ type: 'text', text: String(message.content).slice(0, 12000) }]
    if (message.role === 'user') return { role: 'user', content, timestamp: Date.now() }
    return {
      role: 'assistant',
      content,
      api: model.api,
      provider: model.provider,
      model: model.id,
      usage: noUsage,
      stopReason: 'stop',
      timestamp: Date.now(),
    }
  })
  const options = {
    apiKey,
    maxTokens: Math.min(4096, model.maxTokens ?? 4096),
    headers: route?.headers,
  }

  // The route is settled on the first call and kept for the rest of the run.
  let via = network.proxied ? 'proxy' : 'direct'
  let proxyFailed = false
  async function call(context) {
    let result = await attempt(models, model, context, options, CALL_BUDGET)
    if (via === 'proxy' && unreachable(result)) {
      proxyFailed = true
      await network.direct()
      via = 'direct'
      result = await attempt(models, model, context, options, CALL_BUDGET)
    }
    if (result.timedOut) {
      throw new UserError(say(
        `AI 服务（${model.id}）在 ${CALL_BUDGET / 1000} 秒内没有回答完一轮${via === 'proxy' ? `（经代理 ${network.proxy}）` : ''}。网络未必有问题：可能是模型太慢或服务繁忙。可以换一个更快的模型，或稍后重试。`,
        `The AI service (${model.id}) did not finish a reply within ${CALL_BUDGET / 1000}s${via === 'proxy' ? ` (through the proxy ${network.proxy})` : ''}. The network is not necessarily at fault: the model may be slow or the service busy. Pick a faster model, or try again later.`,
      ))
    }
    if (unreachable(result)) {
      throw new UserError(proxyFailed
        ? say(
            `通过代理 ${network.proxy} 和直连都无法连接 AI 服务（${model.baseUrl ?? providerId}）。请检查代理软件是否在运行，以及网络、DNS 和防火墙。`,
            `The AI service (${model.baseUrl ?? providerId}) could not be reached through the proxy ${network.proxy} or directly. Check that the proxy app is running, and the network, DNS and firewall.`,
          )
        : say(
            `无法连接 AI 服务（${model.baseUrl ?? providerId}）。请检查网络、DNS 和防火墙；如果需要代理才能访问，请为 dsh 设置 HTTPS_PROXY。`,
            `The AI service (${model.baseUrl ?? providerId}) could not be reached. Check the network, DNS and firewall; if it needs a proxy, set HTTPS_PROXY for dsh.`,
          ))
    }
    if (result.stopReason === 'error') {
      throw new Error(result.errorMessage ?? say('AI 服务返回错误。', 'The AI service returned an error.'))
    }
    return result
  }

  const budget = STEPS[mode]
  let text = ''
  emit({ event: 'step', text: say('正在分析错误', 'Analysing the error') })
  for (let turn = 0; turn < budget; turn++) {
    const result = await call({ systemPrompt, messages, tools: tools.specs })
    const calls = (result.content ?? []).filter(block => block.type === 'toolCall')
    text = textOf(result)
    if (!calls.length) break
    messages.push({ ...result, role: 'assistant' })
    const last = turn === budget - 1
    for (const toolCall of calls) {
      const output = await tools.run(toolCall.name, toolCall.arguments)
      let body = output.text.length > MAX_RESULT ? `${output.text.slice(0, MAX_RESULT)}\n… cut` : output.text
      // On the last turn the model is told to stop looking and answer.
      if (last) body += '\n\n[Step budget used up: reply now with your conclusion, without calling more tools.]'
      messages.push({
        role: 'toolResult',
        toolCallId: toolCall.id,
        toolName: toolCall.name,
        content: [{ type: 'text', text: body }],
        isError: output.error,
        timestamp: Date.now(),
      })
    }
    if (last) {
      const closing = await call({ systemPrompt, messages, tools: tools.specs })
      text = textOf(closing)
    }
  }

  const changes = tools.changes()
  if (!text) {
    text = changes.length
      ? say('已完成修改，下面会重启 dsh 来验证。', 'The changes are made; dsh restarts next to check them.')
      : say('AI 没有得出结论。可以补充说明后再试一次。', 'The AI reached no conclusion. Add some detail and try again.')
  }
  return {
    text,
    changes,
    model: `${providerId}/${model.id}`,
    network: { route: via, proxy: network.proxy, proxyFailed },
  }
}
