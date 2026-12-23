//! Run the short-lived Node agent: one JSON object per stdout line, progress
//! lines with an `event` and a last line with the result.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// How long each kind of run may take in all. Each model call has its own
/// shorter limit inside the agent, which can say which route failed.
#[derive(Clone, Copy)]
pub enum Kind {
    Models,
    Diagnose,
    Repair,
}

impl Kind {
    fn timeout(self) -> Duration {
        Duration::from_secs(match self {
            Kind::Models => 30,
            Kind::Diagnose => 300,
            // Reinstalling a plugin alone can take minutes.
            Kind::Repair => 900,
        })
    }
}
/// How much of Node's stderr a failure carries, in characters.
const STDERR_TAIL: usize = 800;
/// What a cancelled run answers; the caller has already moved on and drops it.
pub const CANCELLED: &str = "cancelled";
/// Put before the error of a run that found no model to use, so the card can
/// offer to take a DeepSeek key instead. Stripped by the caller.
pub const NO_MODEL: &str = "\u{0}no-model\u{0}";
const ASSETS: [(&str, &str); 9] = [
    ("main.mjs", include_str!("../doctor_agent/main.mjs")),
    ("i18n.mjs", include_str!("../doctor_agent/i18n.mjs")),
    ("config.mjs", include_str!("../doctor_agent/config.mjs")),
    ("pi.mjs", include_str!("../doctor_agent/pi.mjs")),
    ("model.mjs", include_str!("../doctor_agent/model.mjs")),
    ("network.mjs", include_str!("../doctor_agent/network.mjs")),
    ("ask.mjs", include_str!("../doctor_agent/ask.mjs")),
    ("tools.mjs", include_str!("../doctor_agent/tools.mjs")),
    ("output.mjs", include_str!("../doctor_agent/output.mjs")),
];

/// What one successful diagnosis brings back.
pub struct Answer {
    pub text: String,
    pub model: String,
    /// How the request got out: through dsh's proxy, directly, or directly
    /// after the proxy failed. Shown on the card, since it is itself a finding.
    pub network: Option<Value>,
}

/// How to shape the agent's command before it starts. The caller hands in
/// `dsh::apply_path`, so the agent sees the user's login environment (model
/// keys and a proxy set only in their shell) and the PATH dsh itself runs with.
pub type Prepare<'a> = &'a dyn Fn(&mut Command);

/// A diagnosis or repair. `progress` gets each step as the agent takes it.
pub fn ask(
    node: &Path,
    dsh: &crate::dsh::Install,
    input: &Value,
    kind: Kind,
    prepare: Prepare,
    cancel: &AtomicBool,
    progress: &dyn Fn(String),
) -> Result<Answer, String> {
    let result = run(node, dsh, input, kind, prepare, cancel, &|event| {
        if event.get("event").and_then(Value::as_str) == Some("step") {
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                progress(text.to_string());
            }
        }
    })?;
    parse(result)
}

/// The models configured in dsh, for the card's picker.
pub fn models(
    node: &Path,
    dsh: &crate::dsh::Install,
    input: &Value,
    prepare: Prepare,
) -> Result<Value, String> {
    let cancel = AtomicBool::new(false);
    run(node, dsh, input, Kind::Models, prepare, &cancel, &|_| {})
}

fn run(
    node: &Path,
    dsh: &crate::dsh::Install,
    input: &Value,
    kind: Kind,
    prepare: Prepare,
    cancel: &AtomicBool,
    on_event: &dyn Fn(Value),
) -> Result<Value, String> {
    // One directory per run: a cancelled run still cleaning up must not take
    // the next run's scripts with it.
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "dsh-desktop-doctor-{}-{run}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).map_err(|error| {
        t!(
            "无法创建 Doctor 临时目录：{}",
            "Could not create Doctor's temporary directory: {}",
            error
        )
    })?;
    let result = (|| {
        for (name, source) in ASSETS {
            std::fs::write(directory.join(name), source).map_err(|error| {
                t!(
                    "无法写入 Doctor 脚本：{}",
                    "Could not write Doctor's script: {}",
                    error
                )
            })?;
        }
        let mut command = Command::new(node);
        // First, so the switch in `run_node` has the last word over the login
        // environment.
        prepare(&mut command);
        command
            .arg(directory.join("main.mjs"))
            .current_dir(dsh.package_dir());
        run_node(command, &input.to_string(), kind, cancel, on_event)
    })();
    let _ = std::fs::remove_dir_all(&directory);
    result
}

fn run_node(
    mut command: Command,
    input: &str,
    kind: Kind,
    cancel: &AtomicBool,
    on_event: &dyn Fn(Value),
) -> Result<Value, String> {
    // The proxy variables are inherited, because the agent routes the way dsh
    // does — through dsh's own proxy package, which reads them. Only Node's
    // own reading of them is switched off: under that flag Node exits before
    // running anything on a SOCKS value, which dsh merely skips.
    command
        .env_remove("NODE_USE_ENV_PROXY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(crate::server::CREATE_NO_WINDOW);
    // A group of its own, so a cancel or a timeout takes the plugin install it
    // may be running — `dsh plugin` and the pnpm or npm under it — and not
    // only the agent. On Windows `kill_tree` walks the tree instead.
    #[cfg(unix)]
    crate::server::group_leader(&mut command);

    // Tethered, held in a job and listed in `LIVE`: a repair is running `dsh
    // plugin` and pnpm against the profile, and quitting the app must not leave
    // that writing with no app left to undo it. See [`stop_all`].
    let mut child = crate::server::tethered(command).map_err(|error| {
        t!(
            "无法启动 Doctor 的 Node 进程：{}",
            "Could not start Doctor's Node process: {}",
            error
        )
    })?;
    #[cfg(windows)]
    let _job = crate::server::Job::hold(&child);
    let _live = Live::add(child.id());
    // Both pipes are drained while the child runs: a pipe read only after the
    // child exits can fill up and block it, which then looks like a timeout.
    let (events, received) = mpsc::channel();
    let stdout = lines(child.stdout.take(), events);
    let stderr = drain(child.stderr.take());
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(error) = stdin.write_all(input.as_bytes()) {
            stop(&mut child);
            return Err(t!(
                "无法向 Doctor 发送诊断：{}",
                "Could not hand the diagnostics to Doctor: {}",
                error
            ));
        }
    }
    let started = Instant::now();
    let mut last = None;
    let take = |last: &mut Option<Value>| {
        for event in received.try_iter() {
            if event.get("ok").is_some() {
                *last = Some(event);
            } else {
                on_event(event);
            }
        }
    };
    let status = loop {
        take(&mut last);
        // Reaped and taken off the list under one lock, so `stop_all` never
        // signals a pid that has already been handed back to the system.
        let waited = {
            let mut live = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let waited = child.try_wait();
            if matches!(waited, Ok(Some(_))) {
                live.retain(|&pid| pid != child.id());
            }
            waited
        };
        if let Some(status) = waited
            .map_err(|error| t!("无法等待 Doctor：{}", "Could not wait for Doctor: {}", error))?
        {
            break status;
        }
        if cancel.load(Ordering::SeqCst) {
            stop(&mut child);
            return Err(CANCELLED.into());
        }
        if started.elapsed() > kind.timeout() {
            stop(&mut child);
            return Err(t!(
                "AI 诊断超时。请检查网络后重试。",
                "The AI diagnosis timed out. Check the network and try again."
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let printed = stdout.join().unwrap_or_default();
    take(&mut last);
    let stderr = stderr.join().unwrap_or_default();
    if !status.success() {
        return Err(with_stderr(
            t!(
                "Doctor 进程异常退出（退出码 {}）。",
                "Doctor's process exited abnormally (exit code {}).",
                status.code().unwrap_or(-1)
            ),
            &stderr,
        ));
    }
    let Some(result) = last else {
        let error = t!(
            "Doctor 返回了无法解析的结果。",
            "Doctor returned a result that could not be read."
        )
        .to_string();
        return Err(if printed { error } else { with_stderr(error, &stderr) });
    };
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or(t!("AI 诊断失败。", "The AI diagnosis failed."));
        if result.get("code").and_then(Value::as_str) == Some("no-model") {
            return Err(format!("{NO_MODEL}{error}"));
        }
        return Err(error.to_string());
    }
    Ok(result)
}

/// The agents running now, by pid. Each was made a process-group leader by
/// `group_leader` on Unix, so its pid is also its whole tree's group.
static LIVE: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// Kill an agent this run is giving up on. Off [`LIVE`] first, under its lock,
/// so [`stop_all`] cannot reach the pid between `kill_tree` reaping it and the
/// [`Live`] guard letting go.
fn stop(child: &mut std::process::Child) {
    LIVE.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|&pid| pid != child.id());
    crate::server::kill_tree(child);
}

/// A pid's place in [`LIVE`], given up when the run ends however it ends.
struct Live(u32);

impl Live {
    fn add(pid: u32) -> Self {
        LIVE.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(pid);
        Self(pid)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|&pid| pid != self.0);
    }
}

/// Kill every agent still running, with whatever it started: the app is going
/// away, and the thread watching each one goes with it.
///
/// The lock is held throughout, and every path that reaps an agent takes it
/// first (see `run_node`), so no pid here can have been reused yet.
pub fn stop_all() {
    let live = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    for &pid in live.iter() {
        crate::server::kill_tree_by_pid(pid);
    }
}

/// Read stdout line by line on a thread of its own, sending each JSON line on.
/// Answers whether anything at all was printed.
fn lines(pipe: Option<impl Read + Send + 'static>, events: mpsc::Sender<Value>) -> JoinHandle<bool> {
    std::thread::spawn(move || {
        let Some(pipe) = pipe else { return false };
        let mut printed = false;
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            printed |= !line.trim().is_empty();
            if let Ok(value) = serde_json::from_str::<Value>(&line) {
                if value.is_object() && events.send(value).is_err() {
                    break;
                }
            }
        }
        printed
    })
}

/// Read a pipe to its end on a thread of its own.
fn drain(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// The last of what Node printed to stderr, redacted, under `message`: an exit
/// code alone tells the user nothing about a missing module or an old Node.
fn with_stderr(message: String, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() {
        return message;
    }
    let count = text.chars().count();
    let tail: String = text
        .chars()
        .skip(count.saturating_sub(STDERR_TAIL))
        .collect();
    format!("{message}\n\n{}", super::redact::redact_user_paths(&tail))
}

fn parse(answer: Value) -> Result<Answer, String> {
    let text = answer
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(t!(
            "AI 没有返回诊断内容。",
            "The AI returned no diagnosis."
        )
        .into());
    }
    let model = answer
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("configured model")
        .to_string();
    let network = answer.get("network").filter(|value| value.is_object()).cloned();
    Ok(Answer {
        text,
        model,
        network,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_agents_one_answer() {
        let answer = parse(serde_json::json!({
            "ok": true, "text": " diagnosis ", "model": "p/m",
            "network": {"route": "direct"}, "changes": ["edited a"]
        }))
        .unwrap();
        assert_eq!(answer.text, "diagnosis");
        assert_eq!(answer.model, "p/m");
        assert_eq!(answer.network.unwrap()["route"], "direct");
    }

    #[test]
    fn progress_lines_and_the_result_line_are_told_apart() {
        let (events, received) = mpsc::channel();
        let printed = lines(
            Some(std::io::Cursor::new(
                b"{\"event\":\"step\",\"text\":\"read a\"}\nnoise\n{\"ok\":false,\"error\":\"no network\"}\n".to_vec(),
            )),
            events,
        )
        .join()
        .unwrap();
        assert!(printed);
        let all: Vec<Value> = received.try_iter().collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["text"], "read a");
        assert_eq!(all[1]["error"], "no network");
    }

    #[test]
    fn a_crash_carries_the_end_of_stderr() {
        let stderr = format!("{}\nError: Cannot find module 'yaml'", "x".repeat(2000));
        let message = with_stderr("exit 1".into(), stderr.as_bytes());
        assert!(message.starts_with("exit 1\n\n"));
        assert!(message.ends_with("Cannot find module 'yaml'"));
        assert!(message.chars().count() < 900);
        assert_eq!(with_stderr("exit 1".into(), b"  \n"), "exit 1");
    }
}
