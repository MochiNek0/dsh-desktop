//! Redaction for diagnostics that leave the machine for the configured AI.

use std::path::Path;

/// Field names whose value is a secret, matched case-insensitively.
/// The same list as the agent's own redactor in `doctor_agent/tools.mjs`.
const KEYS: [&str; 10] = [
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "cookie",
    "credential",
    "passwd",
    "password",
    "secret",
    "token",
];

/// [`redact`], after taking the user's name out of every path: the home
/// directory becomes `~`, and a `DSH_HOME` outside it becomes `<DSH_HOME>`.
pub fn redact_user_paths(value: &str) -> String {
    #[allow(deprecated)]
    let home = std::env::home_dir();
    let dsh_home = crate::plugins::dsh_home();
    let mut value = value.to_string();
    if home.as_ref().is_none_or(|home| !dsh_home.starts_with(home)) {
        value = replace_path(&value, &dsh_home, "<DSH_HOME>");
    }
    if let Some(home) = &home {
        value = replace_path(&value, home, "~");
    }
    redact(&value)
}

pub fn sanitize_endpoint(value: &str) -> String {
    redact(value.trim()).chars().take(500).collect()
}

/// Replace `path` wherever it appears as a whole path prefix. On Windows the
/// match ignores case and also catches the forward-slash spelling, both of
/// which Node and dsh print.
fn replace_path(value: &str, path: &Path, with: &str) -> String {
    let text = path.display().to_string();
    let mut needles = vec![text.clone()];
    if cfg!(windows) {
        needles.push(text.replace('\\', "/"));
    }
    let mut value = value.to_string();
    for needle in needles {
        let needle = needle.trim_end_matches(['/', '\\']);
        // A root or a relative "." is not a user's directory.
        if needle.len() < 3 {
            continue;
        }
        value = replace_bounded(&value, needle, with, cfg!(windows));
    }
    value
}

/// Replace `needle` where it is not the start of a longer name: the home of
/// `bob` is not a prefix of `C:\Users\bobby`.
fn replace_bounded(value: &str, needle: &str, with: &str, ignore_case: bool) -> String {
    let (haystack, needle) = if ignore_case {
        (value.to_ascii_lowercase(), needle.to_ascii_lowercase())
    } else {
        (value.to_string(), needle.to_string())
    };
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    for (found, _) in haystack.match_indices(&needle) {
        let end = found + needle.len();
        let continues = haystack[end..]
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || next == '_' || next == '-');
        if continues {
            continue;
        }
        output.push_str(&value[cursor..found]);
        output.push_str(with);
        cursor = end;
    }
    output.push_str(&value[cursor..]);
    output
}

/// Take the userinfo out of every URL on the line.
fn redact_url_credentials(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(scheme) = rest.find("://") {
        let start = scheme + 3;
        output.push_str(&rest[..start]);
        let tail = &rest[start..];
        let authority_len = tail
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(tail.len());
        match tail[..authority_len].rfind('@') {
            Some(at) => {
                output.push_str("<redacted>@");
                rest = &tail[at + 1..];
            }
            None => rest = tail,
        }
    }
    output.push_str(rest);
    output
}

pub fn redact(value: &str) -> String {
    value.split_inclusive('\n').map(redact_line).collect()
}

/// Every secret on the line is found first and replaced in one pass, so the
/// order of [`KEYS`] cannot make one match hide another.
fn redact_line(line: &str) -> String {
    let line = redact_url_credentials(line);
    let mut spans = assignment_spans(&line);
    spans.extend(bare_key_spans(&line));
    spans.sort_unstable();

    let mut output = String::with_capacity(line.len());
    let mut cursor = 0;
    for (start, end) in spans {
        if start < cursor {
            // Overlaps the one just replaced: widen it instead.
            cursor = cursor.max(end);
            continue;
        }
        output.push_str(&line[cursor..start]);
        output.push_str("<redacted>");
        cursor = end;
    }
    output.push_str(&line[cursor..]);
    output
}

/// The values of `key = value`, `key: value` and `key：value` for every key in
/// [`KEYS`], with an optional `Bearer ` left visible.
fn assignment_spans(line: &str) -> Vec<(usize, usize)> {
    let lowered = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    // The line break stays out of any value, quoted or not.
    let limit = line.trim_end_matches(['\r', '\n']).len();
    let mut spans = Vec::new();
    for key in KEYS {
        for (found, _) in lowered.match_indices(key) {
            let mut after = found + key.len();
            // The quote that closes a JSON or YAML key: `"apiKey": "…"`.
            if after < limit && matches!(bytes[after], b'"' | b'\'') {
                after += 1;
            }
            if after >= limit {
                continue;
            }
            let rest = &lowered[after..limit];
            let trimmed = rest.trim_start();
            let Some(separator) = trimmed
                .chars()
                .next()
                .filter(|c| matches!(c, ':' | '=' | '：'))
            else {
                continue;
            };
            let mut start = after + (rest.len() - trimmed.len()) + separator.len_utf8();
            while start < limit && bytes[start].is_ascii_whitespace() {
                start += 1;
            }
            if lowered[start..limit].starts_with("bearer ") {
                start += "bearer ".len();
            }
            if start >= limit {
                continue;
            }
            let end = match bytes[start] {
                quote @ (b'"' | b'\'') => line[start + 1..limit]
                    .find(quote as char)
                    .map(|index| start + 2 + index)
                    .unwrap_or(limit),
                _ => {
                    let mut end = start;
                    while end < limit
                        && !bytes[end].is_ascii_whitespace()
                        && !b",;]}".contains(&bytes[end])
                    {
                        end += 1;
                    }
                    end
                }
            };
            if end > start {
                spans.push((start, end));
            }
        }
    }
    spans
}

/// Keys printed without a field name — `Incorrect API key provided: sk-…` —
/// in the `sk-` shape OpenAI, DeepSeek and Anthropic all use.
fn bare_key_spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let part_of_key = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
    line.match_indices("sk-")
        .filter_map(|(found, _)| {
            if found > 0 && part_of_key(bytes[found - 1]) {
                return None;
            }
            let mut end = found + 3;
            while end < bytes.len() && part_of_key(bytes[end]) {
                end += 1;
            }
            (end - found - 3 >= 16).then_some((found, end))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials_and_proxy_userinfo() {
        assert_eq!(
            redact("api_key=sk-secret\nAuthorization: Bearer abc.def\nproxy=http://user:pass@host:8080"),
            "api_key=<redacted>\nAuthorization: Bearer <redacted>\nproxy=http://<redacted>@host:8080"
        );
    }

    #[test]
    fn redacts_json_and_yaml_style_keys() {
        assert_eq!(
            redact(r#"{"apiKey":"abc123","token": "t0k","password":hunter2}"#),
            r#"{"apiKey":<redacted>,"token": <redacted>,"password":<redacted>}"#
        );
        assert_eq!(redact("'secret': xyz"), "'secret': <redacted>");
        assert_eq!(redact("max_tokens: 4096"), "max_tokens: 4096");
    }

    #[test]
    fn leaves_ordinary_failure_text_alone() {
        assert_eq!(
            redact("dsh exited before serving\nport 3000 refused\nmax_tokens: 1400"),
            "dsh exited before serving\nport 3000 refused\nmax_tokens: 1400"
        );
    }

    #[test]
    fn redacts_multiple_and_quoted_values() {
        assert_eq!(
            redact("api_key=one token=two\npassword=\"two words\"\n错误 token=三"),
            "api_key=<redacted> token=<redacted>\npassword=<redacted>\n错误 token=<redacted>"
        );
    }

    #[test]
    fn an_earlier_key_is_not_hidden_by_a_later_one_in_the_list() {
        assert_eq!(
            redact("token=a api_key=b"),
            "token=<redacted> api_key=<redacted>"
        );
    }

    #[test]
    fn redacts_bare_keys_and_full_width_colons() {
        assert_eq!(
            redact("Incorrect API key provided: sk-abcdefghijklmnop1234.\n密钥 token：abc"),
            "Incorrect API key provided: <redacted>.\n密钥 token：<redacted>"
        );
        assert_eq!(redact("task-abcdefghijklmnopqrstu"), "task-abcdefghijklmnopqrstu");
    }

    #[test]
    fn an_unclosed_quote_keeps_its_line_break() {
        assert_eq!(redact("password=\"open\nnext"), "password=<redacted>\nnext");
    }

    #[test]
    fn redacts_userinfo_in_every_url() {
        assert_eq!(
            redact("a=http://u:p@one b=socks5://x@two"),
            "a=http://<redacted>@one b=socks5://<redacted>@two"
        );
    }

    #[test]
    fn does_not_treat_an_at_sign_in_a_path_as_userinfo() {
        assert_eq!(
            redact("https://example.test/a@b"),
            "https://example.test/a@b"
        );
    }

    #[test]
    fn replaces_a_home_only_as_a_whole_path() {
        assert_eq!(
            replace_bounded(
                r"at C:\Users\bob\.dsh\x and C:\Users\bobby\y",
                r"C:\Users\bob",
                "~",
                false
            ),
            r"at ~\.dsh\x and C:\Users\bobby\y"
        );
        assert_eq!(
            replace_bounded("c:/users/BOB/a", "C:/Users/bob", "~", true),
            "~/a"
        );
    }
}
