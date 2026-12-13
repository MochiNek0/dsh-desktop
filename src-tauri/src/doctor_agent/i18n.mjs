// The card's language, as Rust sends it. Every message a user may read goes
// through `say`, so an English UI never shows a Chinese error.
let lang = 'zh'

export function setLang(value) {
  lang = value === 'en' ? 'en' : 'zh'
}

export function say(chinese, english) {
  return lang === 'en' ? english : chinese
}

// An error whose message is already written for the user, and is passed on
// as it is instead of being replaced by a generic one.
export class UserError extends Error {
  /** `code` tells the app what the card can offer, e.g. `no-model`. */
  constructor(message, code) {
    super(message)
    this.user = true
    if (code) this.code = code
  }
}
