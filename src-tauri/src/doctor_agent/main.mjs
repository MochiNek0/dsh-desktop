// Entry point for the failure-only DSH Doctor agent. Modes:
// - models: list the models configured in dsh, for the card's picker;
// - diagnose: look around read-only and explain;
// - repair: the user pressed the repair button; change things, backed up.
import { diagnose } from './ask.mjs'
import { loadConfig } from './config.mjs'
import { setLang } from './i18n.mjs'
import { listModels, selectModel } from './model.mjs'
import { emit, fail, succeed } from './output.mjs'
import { loadPi } from './pi.mjs'

try {
  const chunks = []
  for await (const chunk of process.stdin) chunks.push(chunk)
  const input = JSON.parse(Buffer.concat(chunks).toString('utf8'))
  setLang(input.lang)
  const config = await loadConfig(input)
  const pi = await loadPi(input.dshRoot)
  if (input.mode === 'models') {
    succeed(listModels(config, pi))
  } else {
    const selection = await selectModel({ ...config, pi }, input.choice)
    succeed(await diagnose(input, selection, config.env, emit))
  }
} catch (error) {
  fail(error)
}
