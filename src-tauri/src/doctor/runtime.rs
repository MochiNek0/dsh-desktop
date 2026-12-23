//! Failures dsh reports while it is serving, as opposed to failing to start.
//!
//! The loading page only ever sees a dsh that would not come up. Everything
//! after that happens inside dsh's own page: a session that cannot be created
//! because a preset row's plugin never started, a turn that ends on a rejected
//! API key or an unreachable proxy, a terminal whose native module will not
//! load. dsh shows those as a toast or a line in the conversation, and this app
//! never heard of them.
//!
//! [`script`] listens for them in dsh's page. It reads what is already on the
//! wire — the `server-response` of a unary call, an `error` frame or a failed
//! turn on the stream socket — and reports only the codes [`classify`] knows a
//! look at this machine can help with. A bad argument, a busy session or a
//! cancelled call is the user's or the page's business and stays there. What
//! the script reports is checked again here: the verb is a URL any page in the
//! window could navigate to.

use serde_json::{json, Value};

/// How long a reported message may be, in characters.
const MESSAGE_LIMIT: usize = 2000;
/// How many of the running dsh's last lines go along with a report.
const OUTPUT_LINES: usize = 80;
/// And at most this many characters of them, from the end.
const OUTPUT_LIMIT: usize = 8000;

/// Where in dsh's page the failure was seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// A unary call's `server-response` with `ok: false`.
    Rpc,
    /// A unary call the server answered with an HTTP error.
    Http,
    /// An `error` frame on the stream socket.
    Stream,
    /// A turn that ended with `{ kind: 'error' }`.
    Turn,
    /// dsh's boot card, left with a plugin that never activated; see
    /// [`crate::plugins::stall_watch`].
    Stall,
}

impl Source {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "rpc" => Some(Self::Rpc),
            "http" => Some(Self::Http),
            "stream" => Some(Self::Stream),
            "turn" => Some(Self::Turn),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Rpc => "rpc",
            Self::Http => "http",
            Self::Stream => "stream",
            Self::Turn => "turn",
            Self::Stall => "stall",
        }
    }
}

/// What kind of trouble a code is, which decides the card's title and what the
/// model is pointed at first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    /// A preset row, or a service a plugin should provide, that is not there.
    Plugins,
    /// The model, its provider, the key or the account behind it.
    Model,
    /// A request that never got through: network, proxy, DNS, TLS.
    Network,
    /// The session store: a lock held, a migration, a projection.
    Storage,
    /// The terminal's native module.
    Terminal,
    /// dsh failed in a way it did not classify.
    Internal,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plugins => "plugins",
            Self::Model => "model",
            Self::Network => "network",
            Self::Storage => "storage",
            Self::Terminal => "terminal",
            Self::Internal => "internal",
        }
    }

    pub fn title(self) -> String {
        match self {
            Self::Plugins => t!("有插件没能加载", "A plugin did not load"),
            Self::Model => t!("模型或账号配置有问题", "The model or account is not usable"),
            Self::Network => t!("连不上需要的网络服务", "A network service could not be reached"),
            Self::Storage => t!("会话数据读写出错", "Session data could not be read or written"),
            Self::Terminal => t!("终端组件不可用", "The terminal is unavailable"),
            Self::Internal => t!("dsh 内部出错", "dsh ran into an internal error"),
        }
        .to_string()
    }
}

/// The structured codes of unary calls and stream frames that are worth a
/// diagnosis, each with what it is about. Codes are dsh's own `RemoteError`
/// codes; one that is not here is not reported.
const REMOTE_CODES: &[(&str, Category)] = &[
    // `agent-preset/invalid` is the one that started this: a preset whose rows
    // name a plugin that "never started" or failed to activate. Creating a
    // session with that preset fails until the plugin is fixed.
    ("agent-preset/invalid", Category::Plugins),
    ("agent-preset/not-found", Category::Plugins),
    ("subagent/catalog-diagnostic", Category::Plugins),
    ("plugin-manager/detail-unavailable", Category::Plugins),
    // A service or method no plugin provides: the plugin that should have
    // did not come up.
    ("gateway/service-unavailable", Category::Plugins),
    ("gateway/method-unavailable", Category::Plugins),
    ("gateway/definition-unavailable", Category::Plugins),
    ("gateway/context-unavailable", Category::Plugins),
    ("gateway/invocation-unavailable", Category::Plugins),
    ("gateway/lookup-unavailable", Category::Plugins),
    ("gateway/provider-mismatch", Category::Plugins),
    ("gateway/binding-invalid", Category::Plugins),
    ("session/model-unavailable", Category::Model),
    ("subagent/model-unavailable", Category::Model),
    ("subagent/model-selection-unavailable", Category::Model),
    ("models/provider-credentials-unavailable", Category::Model),
    ("models/provider-models-unavailable", Category::Model),
    ("llm/model-discovery-rejected", Category::Model),
    ("plugin-market/fetch-failed", Category::Network),
    ("plugin-market/invalid-index", Category::Network),
    ("plugin-market/invalid-index-url", Category::Network),
    ("plugin-market/settings-unavailable", Category::Network),
    ("session/migration-required", Category::Storage),
    ("session/projections-unavailable", Category::Storage),
    ("session/writer-held", Category::Storage),
    ("session/workspace-attach-failed", Category::Storage),
    ("terminal/unavailable", Category::Terminal),
    ("gateway/internal", Category::Internal),
    ("gateway/context-failed", Category::Internal),
    ("gateway/lookup-failed", Category::Internal),
    ("gateway/result-invalid", Category::Internal),
];

/// The failed turns worth a diagnosis, by `LlmFailure.code`. Rate limits,
/// the provider's own 5xx, a context window that is full and a cancelled turn
/// are none of this machine's doing, and are left to dsh's own message.
const TURN_CODES: &[(&str, Category)] = &[
    ("INVALID_CREDENTIAL", Category::Model),
    ("QUOTA", Category::Model),
    ("ACCOUNT_QUOTA", Category::Model),
    ("NO_ADAPTER", Category::Model),
    ("NO_DISCOVERY", Category::Model),
    ("TRANSPORT", Category::Network),
    ("TIMEOUT", Category::Network),
    ("TOOL_ACTIVATION_FAILED", Category::Plugins),
    ("UNKNOWN", Category::Internal),
];

/// One failure as the page reported it.
#[derive(Clone, Debug)]
pub struct Report {
    pub source: Source,
    /// The `RemoteError` or `LlmFailure` code, or the HTTP status for [`Source::Http`].
    pub code: String,
    pub message: String,
    /// The endpoint that failed, where there is one.
    pub place: String,
}

impl Report {
    /// Read off the verb's query, trimmed and cut to size.
    pub fn new(source: Source, code: &str, message: &str, place: &str) -> Self {
        Self {
            source,
            code: code.trim().chars().take(80).collect(),
            message: message.trim().chars().take(MESSAGE_LIMIT).collect(),
            place: place.trim().chars().take(200).collect(),
        }
    }

    /// The same failure seen twice is one card: a code and where it happened.
    /// The message is left out, since it may carry an id that differs per call.
    pub fn key(&self) -> String {
        format!("{}|{}|{}", self.source.as_str(), self.code, self.place)
    }

    pub fn to_json(&self, category: Category) -> Value {
        json!({
            "source": self.source.as_str(),
            "code": self.code,
            "endpoint": self.place,
            "category": category.as_str(),
        })
    }
}

/// What a report is about, or `None` for one that is not worth a diagnosis.
pub fn classify(report: &Report) -> Option<Category> {
    let code = report.code.as_str();
    let find = |table: &[(&str, Category)]| {
        table
            .iter()
            .find(|(known, _)| *known == code)
            .map(|(_, category)| *category)
    };
    match report.source {
        Source::Rpc | Source::Stream => find(REMOTE_CODES),
        Source::Turn => find(TURN_CODES),
        // A server error on a call: dsh threw before it could say anything
        // structured. A 4xx is a request this page made wrong.
        Source::Http => code
            .parse::<u16>()
            .ok()
            .filter(|status| (500..600).contains(status))
            .map(|_| Category::Internal),
        Source::Stall => Some(Category::Plugins),
    }
}

/// The card's detail: what failed, in dsh's words, and what dsh printed just
/// before. The output is what holds the reason a preset row "never started":
/// the import error is logged by the loader, not carried in the failure.
pub fn detail(report: &Report, output: &[String]) -> String {
    let what = match report.source {
        Source::Turn => t!("对话中模型调用失败", "A model call in a conversation failed").to_string(),
        Source::Stall => t!(
            "dsh 页面停在了「插件加载失败」的卡片上",
            "dsh's page is stuck on the card that says its plugins did not load"
        )
        .to_string(),
        _ if report.place.is_empty() => t!("dsh 的一个请求失败了", "A request to dsh failed").to_string(),
        _ => t!("dsh 的请求 {} 失败了", "The request {} to dsh failed", report.place),
    };
    let mut text = format!("{what}\n\n");
    if report.code.is_empty() {
        text.push_str(&report.message);
    } else if report.source == Source::Http {
        text.push_str(&format!("HTTP {}", report.code));
        if !report.message.is_empty() {
            text.push_str(&format!(": {}", report.message));
        }
    } else {
        text.push_str(&format!("{}: {}", report.code, report.message));
    }
    let output = output.join("\n");
    if !output.trim().is_empty() {
        text.push_str(&t!(
            "\n\ndsh 最近的输出：\n\n{}",
            "\n\ndsh's latest output:\n\n{}",
            tail(&output, OUTPUT_LIMIT)
        ));
    }
    text
}

/// The running dsh's last lines, for [`detail`].
pub fn recent_output() -> Vec<String> {
    crate::server::recent_output(OUTPUT_LINES)
}

fn tail(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_string();
    }
    let end: String = text.chars().skip(count - limit).collect();
    format!("…\n{end}")
}

/// The listener injected into every document the window loads.
///
/// It wraps `fetch` and `WebSocket` before dsh's page has run a line, which is
/// what an initialization script is for: dsh's connection reads
/// `globalThis.fetch` at each call and builds its sockets with `new WebSocket`,
/// so both go through here without dsh knowing. Nothing is changed on the way:
/// a response is read off a clone, a frame by a second listener.
///
/// The codes come from the tables above, so the page and Rust agree on what is
/// worth a report; Rust checks them again in [`classify`] all the same. Each
/// failure is reported once per page and minute, which keeps a call the page
/// retries in a loop from becoming a stream of navigations.
pub fn script() -> String {
    let remote: Vec<&str> = REMOTE_CODES.iter().map(|(code, _)| *code).collect();
    let turn: Vec<&str> = TURN_CODES.iter().map(|(code, _)| *code).collect();
    format!(
        r#"(function () {{
  // The top document only: dsh's page is, and an iframe cannot answer
  // through the navigation channel anyway.
  if (window.top !== window.self) return;
  if (window.__dshDoctorWatch) return;
  window.__dshDoctorWatch = true;

  var REMOTE = {remote};
  var TURN = {turn};
  // A failed turn older than this, met in a frame, is history being shown
  // again rather than something that just happened.
  var FRESH_MS = 120000;
  var seen = {{}};

  function report(source, code, message, place) {{
    var key = source + '|' + code + '|' + (place || '');
    var now = Date.now();
    if (seen[key] && now - seen[key] < 60000) return;
    seen[key] = now;
    var verb = 'dsh-window://doctor-report?source=' + encodeURIComponent(source) +
      '&code=' + encodeURIComponent(String(code).slice(0, 80)) +
      '&message=' + encodeURIComponent(String(message || '').slice(0, 2000)) +
      '&place=' + encodeURIComponent(String(place || '').slice(0, 200));
    // Out of the current task, so whatever the page was doing with the
    // failure -- its own toast -- is drawn first.
    setTimeout(function () {{
      try {{ window.location.href = verb; }} catch (e) {{}}
    }}, 0);
  }}

  function remoteFailure(error, source, place) {{
    if (!error || typeof error.code !== 'string') return;
    if (REMOTE.indexOf(error.code) < 0) return;
    report(source, error.code, error.message, place);
  }}

  // ------------------------------------------------------- unary calls --

  var fetch0 = window.fetch;
  if (typeof fetch0 === 'function') {{
    window.fetch = function (input, init) {{
      var promise = fetch0.apply(this, arguments);
      try {{
        var raw = typeof input === 'string' || input instanceof URL ? String(input) : input && input.url;
        var method = (init && init.method) || (input && input.method) || 'GET';
        var url = raw ? new URL(raw, window.location.href) : null;
        if (url && url.origin === window.location.origin && url.pathname.indexOf('/api/') === 0 &&
            String(method).toUpperCase() === 'POST') {{
          var place = url.pathname.slice(5);
          promise.then(function (response) {{ inspect(response, place); }}, function () {{}});
        }}
      }} catch (e) {{}}
      return promise;
    }};
  }}

  function inspect(response, place) {{
    if (response.status >= 500) {{
      report('http', String(response.status), response.statusText, place);
      return;
    }}
    var type = (response.headers.get('content-type') || '').toLowerCase();
    if (type.indexOf('application/json') < 0) return;
    // A session's snapshot can be large and almost every answer is a success:
    // only one that says `"ok":false` is parsed a second time.
    response.clone().text().then(function (text) {{
      if (!/"ok"\s*:\s*false/.test(text)) return;
      var body = JSON.parse(text);
      if (!body || body.type !== 'server-response' || !body.result || body.result.ok !== false) return;
      remoteFailure(body.result.error, 'rpc', place);
    }}).catch(function () {{}});
  }}

  // ----------------------------------------------------- the stream socket --

  var Socket = window.WebSocket;
  if (typeof Socket === 'function' && typeof Proxy === 'function') {{
    window.WebSocket = new Proxy(Socket, {{
      construct: function (target, args, newTarget) {{
        var socket = Reflect.construct(target, args, newTarget);
        try {{
          if (/\/api\/remote\.mux/.test(String(args[0]))) socket.addEventListener('message', frame);
        }} catch (e) {{}}
        return socket;
      }}
    }});
  }}

  function frame(event) {{
    var data = event.data;
    // Every token of every answer comes through here: only a frame that says
    // "error" somewhere is parsed at all.
    if (typeof data !== 'string' || data.length > 4000000 || data.indexOf('"error"') < 0) return;
    var message;
    try {{ message = JSON.parse(data); }} catch (e) {{ return; }}
    if (message && message.type === 'error') remoteFailure(message.error, 'stream', '');
    if (data.indexOf('"kind":"error"') >= 0) walk(message, 0, 0);
  }}

  // A failed turn is `{{ kind: 'error', error: {{ code, message }} }}` somewhere
  // inside whatever carries it; the nearest `time` above it says when.
  function walk(node, depth, time) {{
    if (!node || typeof node !== 'object' || depth > 12) return;
    if (typeof node.time === 'number' && node.time > 1e12) time = node.time;
    if (node.kind === 'error' && node.error && typeof node.error.code === 'string') {{
      if (TURN.indexOf(node.error.code) >= 0 && !(time && Date.now() - time > FRESH_MS)) {{
        report('turn', node.error.code, node.error.message, '');
      }}
      return;
    }}
    var keys = Object.keys(node);
    for (var i = 0; i < keys.length && i < 200; i++) walk(node[keys[i]], depth + 1, time);
  }}
}})();"#,
        remote = serde_json::to_string(&remote).expect("codes serialize"),
        turn = serde_json::to_string(&turn).expect("codes serialize"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(source: Source, code: &str) -> Report {
        Report::new(source, code, "m", "session/create")
    }

    #[test]
    fn the_preset_failure_is_a_plugin_one() {
        assert_eq!(
            classify(&report(Source::Rpc, "agent-preset/invalid")),
            Some(Category::Plugins)
        );
    }

    #[test]
    fn the_users_own_mistakes_are_not_reported() {
        for code in ["gateway/bad-request", "session/agent-busy", "gateway/cancelled", "session/not-found"] {
            assert_eq!(classify(&report(Source::Rpc, code)), None, "{code}");
        }
        assert_eq!(classify(&report(Source::Turn, "RATE_LIMIT")), None);
        assert_eq!(classify(&report(Source::Turn, "CONTEXT_WINDOW_EXCEEDED")), None);
    }

    #[test]
    fn turn_and_remote_codes_do_not_cross() {
        assert_eq!(classify(&report(Source::Turn, "agent-preset/invalid")), None);
        assert_eq!(classify(&report(Source::Rpc, "TRANSPORT")), None);
        assert_eq!(classify(&report(Source::Turn, "TRANSPORT")), Some(Category::Network));
    }

    #[test]
    fn only_a_server_error_counts_over_http() {
        assert_eq!(classify(&report(Source::Http, "502")), Some(Category::Internal));
        assert_eq!(classify(&report(Source::Http, "404")), None);
        assert_eq!(classify(&report(Source::Http, "nope")), None);
    }

    #[test]
    fn the_key_ignores_the_message() {
        let a = Report::new(Source::Rpc, "agent-preset/invalid", "one", "session/create");
        let b = Report::new(Source::Rpc, "agent-preset/invalid", "two", "session/create");
        assert_eq!(a.key(), b.key());
    }

    #[test]
    fn the_detail_carries_the_code_and_the_output() {
        let text = detail(
            &report(Source::Rpc, "agent-preset/invalid"),
            &["loader: cannot find module".to_string()],
        );
        assert!(text.contains("agent-preset/invalid: m"));
        assert!(text.contains("session/create"));
        assert!(text.contains("loader: cannot find module"));
    }

    #[test]
    fn the_script_carries_both_tables() {
        let script = script();
        assert!(script.contains("\"agent-preset/invalid\""));
        assert!(script.contains("\"INVALID_CREDENTIAL\""));
        assert!(script.contains("doctor-report"));
    }
}
