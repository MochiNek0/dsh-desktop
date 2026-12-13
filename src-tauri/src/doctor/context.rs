//! What the model is shown beyond the failure itself: the plugins on the
//! profile, its configuration, the end of the bootstrap log and the Node in
//! use. Gathered only when a diagnosis is asked for, and redacted before it
//! leaves the machine.

use std::path::Path;

use serde_json::{json, Value};
use tauri::AppHandle;

use super::redact::redact_user_paths;

/// How much of the profile configuration goes along, in characters, from the top.
const CONFIG_LIMIT: usize = 8000;
/// How much of the bootstrap log goes along, in characters, from the end.
const LOG_LIMIT: usize = 4000;

pub fn collect(app: &AppHandle, node_version: &str, node_ok: Option<bool>) -> Value {
    let plugins: Vec<Value> = crate::plugins::inventory(app)
        .into_iter()
        .map(|(name, range, version)| json!({ "name": name, "range": range, "installed": version }))
        .collect();
    let profile = crate::plugins::profile_dir(app);
    json!({
        "node": {
            "version": node_version,
            "minimum": crate::dsh::NODE_MINIMUM,
            "meetsMinimum": node_ok,
        },
        "plugins": plugins,
        "safeMode": {
            "on": crate::plugins::safe(app),
            "setAside": crate::plugins::set_aside(app),
        },
        "profileConfig": excerpt(&profile.join("cordis.patch.yml"), CONFIG_LIMIT, false),
        "bootstrapLogTail": crate::dsh::log_path(app)
            .and_then(|path| excerpt(&path, LOG_LIMIT, true)),
    })
}

/// A redacted piece of a text file: its head, or with `tail` its end. `None`
/// for a file that is not there.
fn excerpt(path: &Path, limit: usize, tail: bool) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(redact_user_paths(&cut(&String::from_utf8_lossy(&bytes), limit, tail)))
}

fn cut(text: &str, limit: usize, tail: bool) -> String {
    let count = text.chars().count();
    if count <= limit {
        text.to_string()
    } else if tail {
        let end: String = text.chars().skip(count - limit).collect();
        format!("…\n{end}")
    } else {
        let head: String = text.chars().take(limit).collect();
        format!("{head}\n…")
    }
}

#[cfg(test)]
mod tests {
    use super::cut;

    #[test]
    fn cuts_the_head_or_the_tail_and_says_so() {
        assert_eq!(cut("abcdef", 10, true), "abcdef");
        assert_eq!(cut("abcdef", 3, false), "abc\n…");
        assert_eq!(cut("abcdef", 3, true), "…\ndef");
        assert_eq!(cut("错误信息", 2, true), "…\n信息");
    }
}
