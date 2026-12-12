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

use serde_json::Value;

use super::checks::check;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
use super::command::output;
use super::redact::{redact, sanitize_endpoint};

pub fn checks() -> Vec<Value> {
    let mut checks = Vec::new();
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        let Some(value) = std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
        else {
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
    if let Ok(value) = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")) {
        if !value.trim().is_empty() {
            checks.push(
                check(
                    "info",
                    t!("代理例外", "Proxy exceptions"),
                    format!("NO_PROXY={}", redact(&value)),
                )
                .into_json(),
            );
        }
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
