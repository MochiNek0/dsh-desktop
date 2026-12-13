//! Proxy settings, as dsh itself reads them.
//!
//! dsh routes its outbound requests through `@deepseek-ai/dsh-http-proxy`,
//! which reads `HTTP(S)_PROXY` and `ALL_PROXY` — http and https proxies only —
//! and never the operating system's proxy settings. So an environment proxy is
//! what dsh's AI calls go through, a SOCKS one is silently skipped, and a
//! system proxy matters only to the extent a proxy app also captures traffic
//! (TUN or "enhanced" mode). The checks say exactly that and no more: a startup
//! failure is rarely about the network, and a warning here sends people
//! looking in the wrong place.
//!
//! The variables are read the way dsh and the agent get them, not off this
//! app's own environment: the login shell's (see `login_env`), and under them
//! `$DSH_HOME/.env`, which dsh's proxy package also reads. An app opened from
//! Finder has neither in its own environment.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

use super::checks::check;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
use super::command::output;
use super::redact::{redact, sanitize_endpoint};

/// Where a proxy variable came from, as the check names it.
fn lookup(name: &str, dotenv: &HashMap<String, String>) -> Option<(String, String)> {
    // A variable set in the environment wins over the file, even set empty,
    // the way the agent merges them.
    match crate::login_env::var(name) {
        Some(value) => Some((name.to_string(), value)),
        None => dotenv
            .get(name)
            .map(|value| (format!("{name} (.env)"), value.clone())),
    }
    .filter(|(_, value)| !value.trim().is_empty())
}

/// `$DSH_HOME/.env`, read as the agent reads it: `NAME=value` lines, an
/// optional `export`, one pair of surrounding quotes taken off.
fn read_dotenv(dsh_home: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(dsh_home.join(".env"))
        .map(|text| parse_dotenv(&text))
        .unwrap_or_default()
}

fn parse_dotenv(text: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let valid = name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            continue;
        }
        let value = value.trim();
        let quoted = value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')));
        let value = if quoted { &value[1..value.len() - 1] } else { value };
        values.insert(name.to_string(), value.to_string());
    }
    values
}

pub fn checks(dsh_home: &Path) -> Vec<Value> {
    let dotenv = read_dotenv(dsh_home);
    let mut checks = Vec::new();
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        let Some((name, value)) = lookup(name, &dotenv) else {
            continue;
        };
        let lowered = value.trim().to_ascii_lowercase();
        let supported = lowered.starts_with("http://") || lowered.starts_with("https://");
        let endpoint = sanitize_endpoint(&value);
        checks.push(
            if supported {
                check(
                    "info",
                    t!("环境代理", "Environment proxy"),
                    t!(
                        "{}={}。dsh 会通过它访问 AI。",
                        "{}={}. dsh reaches its AI through it.",
                        name,
                        endpoint
                    ),
                )
            } else {
                check(
                    "warn",
                    t!("环境代理", "Environment proxy"),
                    t!(
                        "{}={}。dsh 只支持 http/https 代理，这一项会被忽略并直连。",
                        "{}={}. dsh supports only http/https proxies, so it ignores this one and connects directly.",
                        name,
                        endpoint
                    ),
                )
            }
            .into_json(),
        );
    }
    if let Some((name, value)) = lookup("NO_PROXY", &dotenv).or_else(|| lookup("no_proxy", &dotenv)) {
        checks.push(
            check(
                "info",
                t!("代理例外", "Proxy exceptions"),
                format!("{name}={}", redact(&value)),
            )
            .into_json(),
        );
    }
    if system_proxy_on() {
        checks.push(
            check(
                "info",
                t!("系统代理", "System proxy"),
                t!(
                    "已开启。dsh 不读取系统代理；只有代理软件的 TUN/增强模式会影响它。",
                    "On. dsh does not read the system proxy; only a proxy app's TUN or enhanced mode affects it."
                ),
            )
            .into_json(),
        );
    }
    checks
}

#[cfg(windows)]
fn system_proxy_on() -> bool {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let enabled = registry_value(key, "ProxyEnable");
    let auto = registry_value(key, "AutoConfigURL");
    matches!(enabled.as_deref(), Some("1" | "0x1")) || auto.is_some_and(|url| !url.is_empty())
}

#[cfg(windows)]
fn registry_value(key: &str, name: &str) -> Option<String> {
    let output = output(std::path::Path::new("reg"), &["query", key, "/v", name])?;
    output
        .lines()
        .find(|line| line.contains(name))
        .and_then(|line| line.split_whitespace().next_back())
        .map(str::to_string)
}

#[cfg(target_os = "macos")]
fn system_proxy_on() -> bool {
    let Some(output) = output(std::path::Path::new("scutil"), &["--proxy"]) else {
        return false;
    };
    ["HTTPEnable", "HTTPSEnable", "SOCKSEnable", "ProxyAutoConfigEnable"]
        .iter()
        .any(|key| {
            output
                .lines()
                .find(|line| line.contains(key))
                .and_then(|line| line.split(':').next_back())
                .is_some_and(|value| value.trim() == "1")
        })
}

#[cfg(target_os = "linux")]
fn system_proxy_on() -> bool {
    output(
        std::path::Path::new("gsettings"),
        &["get", "org.gnome.system.proxy", "mode"],
    )
    .is_some_and(|mode| mode.contains("manual") || mode.contains("auto"))
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn system_proxy_on() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dotenv_the_way_the_agent_does() {
        let values = parse_dotenv(
            "# comment\nexport HTTPS_PROXY=\"http://127.0.0.1:7890\"\nNO_PROXY = 'localhost'\n1BAD=x\nnot a pair\n",
        );
        assert_eq!(values["HTTPS_PROXY"], "http://127.0.0.1:7890");
        assert_eq!(values["NO_PROXY"], "localhost");
        assert_eq!(values.len(), 2);
    }
}
