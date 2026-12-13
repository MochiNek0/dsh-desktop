import { say, UserError } from './i18n.mjs'

// Materialize the configured provider routes and choose the model dsh uses.

function thinkingMap(entry) {
  if (entry.reasoningEfforts === undefined) return {}
  if (entry.reasoningEfforts === false) return { reasoning: false }
  if (entry.reasoningEfforts === null || Object.keys(entry.reasoningEfforts).length === 0) {
    throw new Error(say(`模型 ${entry.id} 的 reasoningEfforts 为空。`, `Model ${entry.id} has an empty reasoningEfforts.`))
  }
  const map = {}
  for (const [level, value] of Object.entries(entry.reasoningEfforts)) {
    if (value !== undefined) map[level] = value === null ? null : value
  }
  return { reasoning: true, thinkingLevelMap: map }
}

async function materializeRoute(providerId, route, catalog, models, materialized, pi) {
  const base = catalog.get(providerId)
  const baseModels = base?.getModels() ?? []
  const overrides = route.modelOverrides ?? {}
  const entries = route.models?.length
    ? route.models
    : baseModels.map(model => ({ id: model.id, ...(overrides[model.id] ?? {}) }))
  if (entries.length === 0) throw new Error(say('没有配置任何模型。', 'No models are configured.'))

  const apis = new Set(baseModels.map(model => model.api))
  const fallbackApi = apis.size === 1 ? [...apis][0] : undefined
  const routeModels = entries.map(entry => {
    const inherited = baseModels.find(model => model.id === entry.id)
    const api = route.api ?? entry.api ?? inherited?.api ?? fallbackApi
    if (!api) throw new Error(say(`模型 ${entry.id} 没有声明 API 协议。`, `Model ${entry.id} declares no API protocol.`))
    const compat = { ...(inherited?.compat ?? {}), ...(route.compat ?? {}), ...(entry.compat ?? {}) }
    return {
      ...(inherited ?? {}),
      id: entry.id,
      name: entry.name ?? inherited?.name ?? entry.id,
      api,
      provider: providerId,
      baseUrl: route.baseURL ?? inherited?.baseUrl ?? base?.baseUrl,
      cost: inherited?.cost ?? { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: entry.contextWindow ?? inherited?.contextWindow ?? 128000,
      maxTokens: entry.maxTokens ?? inherited?.maxTokens ?? 8192,
      input: entry.input?.length ? entry.input : inherited?.input ?? ['text'],
      reasoning: inherited?.reasoning ?? false,
      ...thinkingMap(entry),
      ...(Object.keys(compat).length ? { compat } : {}),
    }
  })

  if (!base && !route.baseURL) throw new Error(say('自定义 AI 提供方缺少 baseURL。', 'A custom AI provider has no baseURL.'))
  const routeApis = new Set(routeModels.map(model => model.api))
  const implementation = route.api
    ? pi.protocol(route.api)
    : !base && routeApis.size === 1
      ? pi.protocol([...routeApis][0])
      : undefined
  const keylessAuth = {
    name: route.displayName ?? providerId,
    resolve: async () => ({ auth: {}, source: route.displayName ?? providerId }),
  }
  const auth = route.apiKeyEnv
    ? { ...(base?.auth ?? {}), apiKey: pi.envApiKeyAuth(route.displayName ?? providerId, [route.apiKeyEnv]) }
    : base?.auth ?? { apiKey: keylessAuth }
  const resolvedImplementation = implementation ? await implementation : undefined
  const provider = {
    id: providerId,
    name: route.displayName ?? base?.name ?? providerId,
    ...(route.baseURL || base?.baseUrl ? { baseUrl: route.baseURL ?? base.baseUrl } : {}),
    auth,
    getModels: () => routeModels,
    stream(model, context, options) {
      return (resolvedImplementation ?? base).stream(model, context, options)
    },
    streamSimple(model, context, options) {
      return (resolvedImplementation ?? base).streamSimple(model, context, options)
    },
  }
  models.setProvider(provider)
  materialized.set(providerId, routeModels)
}

export async function selectModel({ providers, defaultModel, records, broken = [], resolveRef, credentials, authContext, pi }, choice) {
  const catalog = new Map(pi.builtinProviders().map(provider => [provider.id, provider]))
  const models = pi.builtinModels({
    credentials,
    authContext,
    identity: {
      userAgent: 'dsh-desktop-doctor',
      attribution: { name: 'DSH Desktop Doctor', url: 'https://github.com/MochiNek0/dsh-desktop' },
    },
  })
  if (typeof models?.completeSimple !== 'function' || typeof models?.setProvider !== 'function') {
    throw pi.incompatible()
  }
  // A DeepSeek key typed on the card, for when dsh's own settings cannot be
  // read: DeepSeek's own API and models, nothing from the profile.
  if (choice?.apiKey) {
    const deepseek = catalog.get('deepseek')
    const list = deepseek?.getModels() ?? []
    const model = list.find(entry => entry.id === choice.model)
      ?? list.find(entry => /flash/i.test(entry.id))
      ?? list[0]
    if (!model) {
      throw new UserError(say('这个 DSH 里的 pi-ai 不带 DeepSeek，无法用 API Key 直连。', 'The pi-ai in this DSH has no DeepSeek provider, so the API key cannot be used.'))
    }
    return { models, model, providerId: 'deepseek', route: undefined, apiKey: choice.apiKey }
  }

  const materialized = new Map()
  const providerErrors = []

  for (const [providerId, route] of Object.entries(providers)) {
    try {
      await materializeRoute(providerId, route, catalog, models, materialized, pi)
    } catch (error) {
      providerErrors.push(`${providerId}: ${error?.message ?? error}`)
    }
  }

  const availableModels = providerId => materialized.get(providerId) ?? catalog.get(providerId)?.getModels() ?? []
  // The card's model picker wins over dsh's own default, when it names one
  // that is still configured.
  const picked = choice?.provider && availableModels(choice.provider).some(entry => entry.id === choice.model)
  if (choice?.provider && !picked) {
    const why = providerErrors.find(line => line.startsWith(`${choice.provider}:`))
    throw new UserError(say(
      `选中的模型 ${choice.provider}/${choice.model} 现在用不了${why ? `：${why}` : '。'}请换一个模型。`,
      `The chosen model ${choice.provider}/${choice.model} cannot be used${why ? `: ${why}` : '.'} Pick another one.`,
    ))
  }
  let providerId = picked ? choice.provider : defaultModel.provider
  const modelId = picked ? choice.model : defaultModel.model
  if (!providerId || availableModels(providerId).length === 0) {
    providerId = Object.keys(providers).find(id => availableModels(id).length > 0)
  }
  if (!providerId) {
    const ambient = {
      deepseek: ['DEEPSEEK_API_KEY'],
      openai: ['OPENAI_API_KEY'],
      anthropic: ['ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN'],
      moonshotai: ['MOONSHOT_API_KEY'],
      zai: ['ZAI_API_KEY'],
    }
    for (const id of Object.keys(ambient)) {
      const stored = records[`llm-pi-ai/${id}`] !== undefined
      const fromEnv = (await Promise.all(ambient[id].map(resolveRef))).some(Boolean)
      if (catalog.has(id) && availableModels(id).length > 0 && (stored || fromEnv)) {
        providerId = id
        break
      }
    }
  }
  if (!providerId) {
    const detail = providerErrors.length ? `\n${providerErrors.join('\n')}` : ''
    if (broken.length) {
      // Not "configure a model": one may well be configured, in the part of a
      // file that is broken.
      const files = broken.map(file => `profiles/web/${file}`).join(', ')
      throw new UserError(say(
        `DSH 的配置文件 ${files} 不是有效的 YAML，其中的模型设置也读不出来，这很可能就是 dsh 启动失败的原因。可以在下方填入 DeepSeek API Key，让 AI 用 DeepSeek 来修；也可以手动修正这个文件。${detail}`,
        `DSH's configuration file ${files} is not valid YAML, and the model settings in it cannot be read either — which is likely why dsh fails to start. Enter a DeepSeek API key below to have DeepSeek fix it, or fix the file by hand.${detail}`,
      ), 'no-model')
    }
    throw new UserError(say(
      `没有找到 DSH 已配置的 AI。可以在下方填入 DeepSeek API Key 直接使用 DeepSeek，或在 DSH 的“设置 → 模型”中配置 provider 和模型。${detail}`,
      `No AI is configured in DSH. Enter a DeepSeek API key below to use DeepSeek directly, or set a provider and model under Settings → Models in DSH.${detail}`,
    ), 'no-model')
  }

  let model = availableModels(providerId).find(entry => entry.id === modelId)
  if (!model) model = availableModels(providerId)[0]
  if (!model) throw new UserError(say(`AI provider ${providerId} 没有可用模型。`, `AI provider ${providerId} has no usable model.`))

  const route = providers[providerId]
  let apiKey
  if (route?.apiKeyEnv) {
    apiKey = await resolveRef(route.apiKeyEnv)
    if (!apiKey) {
      throw new UserError(say(
        `找不到 AI 凭据引用 ${route.apiKeyEnv}。请在 DSH 的模型设置中重新保存 API Key。`,
        `The AI credential reference ${route.apiKeyEnv} was not found. Save the API key again in DSH's model settings.`,
      ))
    }
  }
  return { models, model, providerId, route, apiKey }
}

/**
 * The models the card's picker offers: those of every provider configured in
 * dsh, as dsh lists them, without loading any protocol or touching a key.
 */
export function listModels({ providers, defaultModel }, pi) {
  const catalog = new Map(pi.builtinProviders().map(provider => [provider.id, provider]))
  const list = []
  for (const [providerId, route] of Object.entries(providers ?? {})) {
    const base = catalog.get(providerId)
    const providerName = route?.displayName ?? base?.name ?? providerId
    const entries = route?.models?.length
      ? route.models
      : (base?.getModels() ?? []).slice(0, 40)
    for (const entry of entries) {
      if (!entry?.id) continue
      list.push({ id: `${providerId}/${entry.id}`, provider: providerId, providerName, model: entry.id, name: entry.name ?? entry.id })
    }
  }
  const current = defaultModel?.provider && defaultModel?.model ? `${defaultModel.provider}/${defaultModel.model}` : list[0]?.id ?? null
  return { models: list.slice(0, 200), current }
}
