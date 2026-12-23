//! A small, failure-only repair assistant.
//!
//! There is no resident doctor process. The loading page records a failure,
//! shows a card, and only a click starts one short-lived Node process. That
//! process reads the user's existing dsh profile and calls the model dsh is
//! configured to use (or the one picked on the card), with a few tools.
//!
//! Two modes. A **diagnosis** may only look: read files under DSH_HOME and the
//! dsh install. It may propose repairs from a fixed list (see [`actions`]),
//! drawn as buttons. One of them, "let the AI fix it", starts a **repair**
//! run, which may also change files under DSH_HOME and reinstall or remove a
//! plugin — every change backed up first (see [`backup`]) and undoable from
//! the card. When a repair changed something, the card says what, and offers
//! a button to restart dsh and check it; the restart is the user's to start.
//!
//! A repair that restarts dsh is remembered until dsh either comes up
//! ([`recovered`]) or fails again, in which case the next card carries the
//! conversation on and tells the model what was already tried.
//!
//! The same card also answers failures dsh reports *while it is serving*
//! ([`report`]): a preset whose plugin never started, a turn that ended on a
//! rejected key or an unreachable proxy. Those are seen in dsh's own page by
//! [`runtime::script`], and the card is drawn over that page by `doctor.js`,
//! which is injected there too — first as a small notice, and as the whole
//! conversation once the user asks for a diagnosis. A repair of one is checked
//! by doing again what failed, not by dsh coming up, so its attempt outlives
//! [`recovered`] for a while; see [`RUNTIME_ATTEMPT`].

mod actions;
mod backup;
mod checks;
mod command;
mod context;
mod process;
mod prompt;
mod proxy;
mod redact;
pub mod runtime;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::dsh;
use actions::{Offer, Repair};

/// How many messages the card keeps on screen.
const MAX_MESSAGES: usize = 30;
/// How many of them, at most, go to the model as the conversation.
const MODEL_MESSAGES: usize = 16;
/// How many progress steps one answer keeps.
const MAX_STEPS: usize = 40;
/// The picker's id for "DeepSeek, with the key typed on the card".
const KEY_CHOICE: &str = "deepseek-key";
/// How long a repair of a runtime failure is remembered after the restart that
/// was meant to check it. dsh coming up says nothing about whether the preset
/// now loads; the user doing again what failed does, and if it fails again
/// within this long, the card carries the conversation on.
const RUNTIME_ATTEMPT: Duration = Duration::from_secs(30 * 60);

#[derive(Default)]
pub struct Doctor {
    inner: Mutex<State>,
}

#[derive(Default)]
struct State {
    failure: Option<Failure>,
    messages: Vec<Message>,
    checks: Vec<Value>,
    checking: bool,
    /// Why no diagnosis can run on this machine, once the checks know.
    blocked: Option<String>,
    busy: bool,
    /// Whether the run in flight is a repair rather than a diagnosis.
    repairing: bool,
    /// What the run in flight has done so far.
    steps: Vec<String>,
    /// What the repairs since this failure changed, not yet checked by a
    /// restart. Whichever way dsh is restarted next — the answer's button or
    /// the page's own — it becomes the [`Attempt`] the model is told about.
    pending: Option<Vec<String>>,
    /// Kills the running request's Node process when set; see [`cancel`].
    cancel: Option<Arc<AtomicBool>>,
    model: Option<String>,
    network: Option<Value>,
    /// The models configured in dsh, for the picker, and dsh's own default.
    models: Vec<Value>,
    default_model: Option<String>,
    /// The picker's choice. Survives [`clear`]: it is the user's, not the failure's.
    choice: Option<String>,
    /// A DeepSeek API key typed on the card, for when the model settings dsh
    /// keeps cannot be read — most often because the file they live in is the
    /// one that broke. Held in memory for this run of the app only: never
    /// written anywhere, and gone when the app quits. Survives [`clear`].
    key: Option<String>,
    /// The last request found no model to use; the card offers the key.
    needs_key: bool,
    /// The backups of the repairs that changed something, newest last, until
    /// undone or dsh comes up. Each undo puts back the newest one, so repairs
    /// that touched the same file come apart in order. Survives [`clear`].
    undo: Vec<PathBuf>,
    /// An undo is running. It cannot be cancelled: it is itself the way back,
    /// and stopping it half way would leave the profile half restored.
    undoing: bool,
    /// A repair that was still running when dsh was restarted. It is left to
    /// finish rather than killed between two edits; see [`clear`].
    detached: Option<Detached>,
    /// A repair the user pressed that restarted dsh, with the conversation that
    /// led to it. Survives [`clear`]; ended by [`recovered`] or the next failure.
    attempt: Option<Attempt>,
    /// Bumped by every failure, request and clear: a request whose answer
    /// arrives under another number is stale.
    generation: u64,
    /// Bumped only by a new failure or a clear, so that a question asked while
    /// the checks are still running does not throw the checks away.
    episode: u64,
    /// Runtime failures the user closed without asking about, by
    /// [`runtime::Report::key`], so the same one does not come straight back.
    /// Forgotten when dsh restarts; see [`clear`].
    dismissed: Vec<String>,
}

struct Failure {
    title: String,
    detail: String,
    /// Whether the loading page offers to set plugins aside for this failure.
    rescue: bool,
    /// Whether the wildcard-host fix applies to it.
    fix: bool,
    /// What was tried before this failure, if anything, as the model sees it.
    previous: Option<Value>,
    /// Set for a failure dsh reported while serving; see [`report`].
    runtime: Option<Runtime>,
}

struct Runtime {
    key: String,
    category: runtime::Category,
    /// What the model is told about it beyond the detail.
    facts: Value,
}

struct Detached {
    /// The generation the repair was started under.
    generation: u64,
    /// The conversation that led to it, which the restart took off the card.
    messages: Vec<Message>,
    /// Whether it was repairing a runtime failure.
    runtime: bool,
}

struct Attempt {
    /// What the card's note calls it.
    label: String,
    /// What the model is told was tried.
    previous: Value,
    messages: Vec<Message>,
    /// Tried on a runtime failure: checked by the next report rather than by
    /// dsh coming up. See [`RUNTIME_ATTEMPT`].
    runtime: bool,
    at: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    /// A failed request. Shown on the card, never sent back to the model as if
    /// it had said it.
    Error,
    /// Something the app says on the card — a repair was tried — that the model
    /// learns from the diagnostics instead.
    Note,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Error => "error",
            Role::Note => "note",
        }
    }
}

#[derive(Clone)]
struct Message {
    role: Role,
    content: String,
    /// Repairs proposed with an answer. Only the latest answer's are drawn.
    actions: Vec<Repair>,
    /// What the agent looked at and did on the way to this answer.
    steps: Vec<String>,
    /// What a repair run changed.
    changes: Vec<String>,
}

impl Message {
    fn new(role: Role, content: String) -> Self {
        Self {
            role,
            content,
            actions: Vec::new(),
            steps: Vec::new(),
            changes: Vec::new(),
        }
    }
}

/// The script that draws `view` on the loading page.
pub fn call(view: &str) -> String {
    format!("window.__dshDoctor && window.__dshDoctor({view})")
}

/// The card's own script and styles, injected into every document the window
/// loads so it can be drawn over dsh's page; see [`report`].
///
/// The loading page loads the same `doctor.js` itself, at the end of its body,
/// and that copy takes the hook over; this one only ever draws a runtime
/// failure. The styles ride along as a string, read into the shadow root the
/// card is built in, so nothing of them touches dsh's page.
pub fn overlay_script() -> String {
    let css = format!(
        "{}\n{}",
        include_str!("../../dist/doctor-overlay.css"),
        include_str!("../../dist/doctor.css"),
    );
    format!(
        "window.__DSH_DOCTOR_CSS__ = {css};\n\
         window.__dshDoctorPaint = (function () {{\n{watcher}\n  return paint;\n}})();\n\
         {js}",
        css = serde_json::to_string(&css).expect("a string serializes"),
        watcher = crate::controls::theme_watcher(OVERLAY_DARK),
        js = include_str!("../../dist/doctor.js"),
    )
}

/// The class `doctor-overlay.css` keys its dark tokens on.
pub(crate) const OVERLAY_DARK: &str = "dsh-dr-dark";

/// Draw the runtime card again on a page that was just loaded: dsh's page was
/// reloaded under it, and the new document has never seen it.
pub fn refresh(app: &AppHandle) {
    let doctor = app.state::<Doctor>();
    let state = doctor.inner.lock().unwrap();
    if !is_runtime(&state) {
        return;
    }
    let view = render(&state);
    drop(state);
    push(app, &view);
}

/// Remember a launch failure and draw its card.
///
/// `rescue` and `fix` are the loading page's own offers for this failure, and
/// bound what the doctor may propose. `deliver` gets each script to evaluate;
/// the caller routes it through the loading page's queue, so a failure that
/// happened before the page finished loading still gets its card. The card
/// arrives at once with the environment checks pending, and again once they
/// and the model list are in: they start processes, and this can be called on
/// the main thread.
pub fn record_failure(
    app: &AppHandle,
    title: &str,
    detail: &str,
    rescue: bool,
    fix: bool,
    deliver: impl Fn(String) + Send + 'static,
) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    let attempt = state.attempt.take();
    let failure = Failure {
        title: title.to_string(),
        detail: detail.to_string(),
        rescue,
        fix,
        previous: None,
        runtime: None,
    };
    open(app, state, failure, attempt, deliver);
}

/// A failure dsh's page reported while dsh was serving; see [`runtime`].
///
/// Drawn over dsh's page as a notice the user can open or close. Ignored when
/// it is not one worth a diagnosis, when the user already closed the same one
/// since dsh last started, and when a card is already up with a conversation on
/// it or a run going: a second failure is very often the first one's echo, and
/// the conversation the user is in is not taken away from them for it.
pub fn report(app: &AppHandle, report: runtime::Report) {
    let Some(category) = runtime::classify(&report) else {
        return;
    };
    let key = report.key();
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    if state.dismissed.contains(&key) {
        return;
    }
    if let Some(failure) = &state.failure {
        // A startup card is the loading page's, and the page that reported
        // this cannot be showing at the same time; a late report loses.
        let Some(current) = &failure.runtime else {
            return;
        };
        if current.key == key || occupied(&state) || !state.messages.is_empty() {
            return;
        }
    }
    // A repair of a runtime failure that did not help: the conversation goes on.
    let attempt = state
        .attempt
        .take()
        .filter(|attempt| attempt.runtime && attempt.at.elapsed() < RUNTIME_ATTEMPT);
    let detail = redact::redact_user_paths(&runtime::detail(&report, &runtime::recent_output()));
    let failure = Failure {
        title: category.title(),
        detail,
        rescue: crate::plugins::rescuable(app),
        fix: false,
        previous: None,
        runtime: Some(Runtime {
            key,
            category,
            facts: report.to_json(category),
        }),
    };
    let handle = app.clone();
    open(app, state, failure, attempt, move |js| crate::controls::eval(&handle, &js));
}

/// The runtime notice's close button: put it away without asking about it.
/// A conversation or a run keeps it up; only the notice itself is closed here.
pub fn dismiss(app: &AppHandle) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    let Some(key) = state
        .failure
        .as_ref()
        .and_then(|failure| failure.runtime.as_ref())
        .map(|runtime| runtime.key.clone())
    else {
        return;
    };
    if occupied(&state) {
        return;
    }
    state.dismissed.push(key);
    state.generation = state.generation.wrapping_add(1);
    state.episode = state.episode.wrapping_add(1);
    stop_request(&mut state);
    state.failure = None;
    state.messages.clear();
    state.checks.clear();
    state.checking = false;
    state.blocked = None;
    state.pending = None;
    state.needs_key = false;
    drop(state);
    push(app, r#"{"active":false}"#);
}

/// Put `failure` on the card, carrying `attempt`'s conversation on if there is
/// one, and start the environment checks and the model list behind it.
fn open(
    app: &AppHandle,
    mut state: std::sync::MutexGuard<'_, State>,
    mut failure: Failure,
    attempt: Option<Attempt>,
    deliver: impl Fn(String) + Send + 'static,
) {
    state.generation = state.generation.wrapping_add(1);
    state.episode = state.episode.wrapping_add(1);
    let episode = state.episode;

    state.messages.clear();
    let runtime = failure.runtime.is_some();
    failure.previous = attempt.map(|attempt| {
        state.messages = attempt.messages;
        for message in &mut state.messages {
            message.actions.clear();
        }
        let note = if runtime {
            t!(
                "已尝试「{}」，问题还在。新的报错在上方。",
                "Tried \"{}\", and the problem is still there. The new error is above.",
                attempt.label
            )
        } else {
            t!(
                "已尝试「{}」，dsh 仍然没有启动。新的错误在上方。",
                "Tried \"{}\", and dsh still did not start. The new error is above.",
                attempt.label
            )
        };
        push_message(&mut state, Message::new(Role::Note, note));
        attempt.previous
    });

    state.failure = Some(failure);
    state.checks.clear();
    state.checking = true;
    state.blocked = None;
    state.pending = None;
    state.needs_key = false;
    stop_request(&mut state);
    state.model = None;
    state.network = None;
    let first = render(&state);
    drop(state);
    deliver(call(&first));

    let app = app.clone();
    std::thread::spawn(move || {
        let collected = checks::collect(&app);
        let blocked = collected.blocked.is_some();
        {
            let doctor = app.state::<Doctor>();
            let mut state = doctor.inner.lock().unwrap();
            if state.episode != episode || state.failure.is_none() {
                return;
            }
            state.checks = collected.checks;
            state.blocked = collected.blocked;
            state.checking = false;
            let next = render(&state);
            drop(state);
            deliver(call(&next));
        }
        if blocked {
            return;
        }
        let listed = list_models(&app);
        let doctor = app.state::<Doctor>();
        let mut state = doctor.inner.lock().unwrap();
        if state.episode != episode || state.failure.is_none() {
            return;
        }
        let Some((models, default_model)) = listed else {
            return;
        };
        if state.choice.as_ref().is_some_and(|choice| {
            choice != KEY_CHOICE && !models.iter().any(|model| model["id"] == choice.as_str())
        }) {
            state.choice = None;
        }
        state.models = models;
        state.default_model = default_model;
        let next = render(&state);
        drop(state);
        deliver(call(&next));
    });
}

/// Invalidate an outstanding request when dsh is being started or stopped.
///
/// A diagnosis in flight is stopped. A repair in flight is not: killing it
/// between two edits, or in the middle of a plugin install, would leave the
/// profile half changed. It is detached instead and finishes on its own; what
/// it changed then reaches the next card (see [`finish_detached`]).
pub fn clear(app: &AppHandle) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    let running = state.generation;
    state.generation = state.generation.wrapping_add(1);
    state.episode = state.episode.wrapping_add(1);
    // A repair's changes, restarted from the page's own button rather than
    // the answer's: still what was tried, should dsh fail again.
    if let Some(changes) = state.pending.take() {
        if state.attempt.is_none() {
            let runtime = is_runtime(&state);
            state.attempt = Some(auto_fix_attempt(
                changes,
                &Repair::Restart,
                state.messages.clone(),
                runtime,
            ));
        }
    }
    // A new dsh: what the user closed may be fixed now, and if it is not, it
    // is worth saying again.
    state.dismissed.clear();
    if state.busy && state.repairing {
        // Dropped without being set: the run keeps its own handle, so only its
        // time limit still applies.
        state.cancel = None;
        state.busy = false;
        state.repairing = false;
        state.steps.clear();
        let messages = std::mem::take(&mut state.messages);
        state.detached = Some(Detached {
            generation: running,
            messages,
            runtime: is_runtime(&state),
        });
    } else {
        stop_request(&mut state);
    }
    state.failure = None;
    state.messages.clear();
    state.checks.clear();
    state.checking = false;
    state.blocked = None;
    state.model = None;
    state.network = None;
}

/// What the model is told, after a restart, about a repair that changed things.
fn auto_fix_attempt(
    changes: Vec<String>,
    then: &Repair,
    messages: Vec<Message>,
    runtime: bool,
) -> Attempt {
    Attempt {
        label: t!("AI 修复", "the AI's repair").to_string(),
        previous: json!({
            "id": "auto-fix",
            "changes": changes,
            "thenPressed": then.id(),
        }),
        messages,
        runtime,
        at: Instant::now(),
    }
}

/// Whether the failure on the card is one dsh reported while serving.
fn is_runtime(state: &State) -> bool {
    state
        .failure
        .as_ref()
        .is_some_and(|failure| failure.runtime.is_some())
}

/// End the request in flight, if any: its Node process is killed, and its
/// answer, should one still arrive, is stale under the new generation.
fn stop_request(state: &mut State) {
    if let Some(flag) = state.cancel.take() {
        flag.store(true, Ordering::SeqCst);
    }
    state.busy = false;
    state.repairing = false;
    state.steps.clear();
}

/// The app is quitting: take down any agent still running, and the `dsh plugin`
/// or pnpm a repair may have it running. See `process::stop_all`.
pub fn stop_all() {
    process::stop_all();
}

/// The card's cancel button: stop waiting for an answer that is taking too long.
pub fn cancel(app: &AppHandle) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    // An undo keeps `busy` clear, so it is never cancelled here.
    if !state.busy || state.failure.is_none() {
        return;
    }
    state.generation = state.generation.wrapping_add(1);
    let repairing = state.repairing;
    stop_request(&mut state);
    // The question stays on screen; the note keeps it from going to the model
    // unanswered, the way an error does.
    let mut message = Message::new(Role::Error, t!("已取消。", "Cancelled.").to_string());
    // A repair cut short may already have changed something.
    if repairing {
        if let Some(dir) = state.undo.last() {
            message.changes = backup::changes(dir);
        }
    }
    push_message(&mut state, message);
    let next = render(&state);
    drop(state);
    push(app, &next);
}

/// dsh came up: whatever was tried worked, or was not needed.
///
/// Except for a repair of a runtime failure, which dsh coming up does not
/// check: that is kept, with its backups, for the next [`report`].
pub fn recovered(app: &AppHandle) {
    clear(app);
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    if state
        .attempt
        .as_ref()
        .is_some_and(|attempt| attempt.runtime && attempt.at.elapsed() < RUNTIME_ATTEMPT)
    {
        return;
    }
    if let Some(attempt) = state.attempt.take() {
        eprintln!("dsh-desktop: dsh came up after the doctor's \"{}\"", attempt.label);
    }
    for dir in state.undo.drain(..) {
        eprintln!("dsh-desktop: the doctor's changes are backed up in {}", dir.display());
    }
}

/// Start one diagnosis. The webview has no IPC by design, so the prompt arrives
/// through the same fixed navigation verb as the other loading-page buttons.
pub fn ask(app: &AppHandle, prompt: String) {
    let prompt: String = prompt.chars().take(4000).collect();
    let prompt = if prompt.trim().is_empty() {
        let doctor = app.state::<Doctor>();
        let runtime = is_runtime(&doctor.inner.lock().unwrap());
        prompt::default_prompt(runtime)
    } else {
        prompt
    };
    start(app, prompt, false);
}

/// The model picker: a configured model's id, or empty for dsh's own default.
pub fn choose(app: &AppHandle, id: &str) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    if occupied(&state) {
        return;
    }
    if id.is_empty() {
        state.choice = None;
    } else if id == KEY_CHOICE {
        if state.key.is_none() {
            return;
        }
        state.choice = Some(KEY_CHOICE.to_string());
    } else if state.models.iter().any(|model| model["id"] == id) {
        state.choice = Some(id.to_string());
    } else {
        return;
    }
    let next = render(&state);
    drop(state);
    push(app, &next);
}

/// The card's key field: a DeepSeek API key to use instead of dsh's settings,
/// or empty to forget it. Only while a failure card is up — the verb is a URL
/// any page in the window could navigate to. When the card was asking for it,
/// the diagnosis that found no model runs again at once.
pub fn set_key(app: &AppHandle, key: &str) {
    let key = key.trim();
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    if state.failure.is_none() || occupied(&state) {
        return;
    }
    let retry = if key.is_empty() {
        state.key = None;
        if state.choice.as_deref() == Some(KEY_CHOICE) {
            state.choice = None;
        }
        false
    } else {
        if key.len() > 300 || !key.chars().all(|c| c.is_ascii_graphic()) {
            return;
        }
        state.key = Some(key.to_string());
        state.choice = Some(KEY_CHOICE.to_string());
        std::mem::take(&mut state.needs_key)
    };
    let next = render(&state);
    drop(state);
    push(app, &next);
    if retry {
        ask(app, String::new());
    }
}

fn start(app: &AppHandle, prompt: String, repair: bool) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    if state.failure.is_none() || occupied(&state) || state.blocked.is_some() {
        return;
    }
    state.generation = state.generation.wrapping_add(1);
    let generation = state.generation;
    push_message(&mut state, Message::new(Role::User, prompt));
    state.busy = true;
    state.repairing = repair;
    state.steps.clear();
    let backup_dir = repair.then(|| backup::folder(&crate::plugins::dsh_home()));
    if let Some(dir) = &backup_dir {
        // Known before the run ends, so a cancelled repair can still be undone.
        state.undo.push(dir.clone());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    state.cancel = Some(cancel.clone());
    let first = render(&state);
    drop(state);
    push(app, &first);

    let app = app.clone();
    std::thread::spawn(move || {
        let progress = |text: String| {
            let doctor = app.state::<Doctor>();
            let mut state = doctor.inner.lock().unwrap();
            if state.generation != generation {
                return;
            }
            state.steps.push(text);
            let excess = state.steps.len().saturating_sub(MAX_STEPS);
            state.steps.drain(..excess);
            let next = render(&state);
            drop(state);
            push(&app, &next);
        };
        let result = run(&app, repair, backup_dir.as_ref(), &cancel, &progress);
        // What was changed is read off the backup, not the answer: a run that
        // failed half way may still have changed something.
        let changes = backup_dir.as_deref().map(backup::changes).unwrap_or_default();

        let doctor = app.state::<Doctor>();
        let mut state = doctor.inner.lock().unwrap();
        if let (Some(dir), true) = (&backup_dir, changes.is_empty()) {
            // Nothing to undo; the backups of earlier repairs stay on offer.
            state.undo.retain(|kept| kept != dir);
        }
        if state
            .detached
            .as_ref()
            .is_some_and(|detached| detached.generation == generation)
        {
            let detached = state.detached.take().expect("checked above");
            finish_detached(&app, state, detached, result, changes);
            return;
        }
        if state.generation != generation || state.failure.is_none() {
            return;
        }
        state.busy = false;
        state.repairing = false;
        state.cancel = None;
        let steps = std::mem::take(&mut state.steps);
        match result {
            Ok((answer, offer)) => {
                let (text, repairs) = actions::split(&answer.text, &offer);
                state.model = Some(answer.model);
                state.network = answer.network;
                let actions = if changes.is_empty() {
                    repairs
                } else {
                    // The change is checked by starting dsh again, which is
                    // left to the user: one button, the restart the model
                    // also asked for, such as setting a plugin aside, if any.
                    let how = repairs
                        .iter()
                        .find(|repair| repair.restarts())
                        .cloned()
                        .unwrap_or(Repair::Restart);
                    state.pending.get_or_insert_with(Vec::new).extend(changes.iter().cloned());
                    vec![how]
                };
                push_message(
                    &mut state,
                    Message {
                        role: Role::Assistant,
                        content: text,
                        actions,
                        steps,
                        changes: changes.clone(),
                    },
                );
            }
            Err(error) => {
                let error = match error.strip_prefix(process::NO_MODEL) {
                    Some(rest) => {
                        state.needs_key = true;
                        rest.to_string()
                    }
                    None => error,
                };
                let mut message = Message::new(Role::Error, redact::redact_user_paths(&error));
                message.steps = steps;
                message.changes = changes;
                push_message(&mut state, message);
            }
        }
        let next = render(&state);
        drop(state);
        push(&app, &next);
    });
}

/// A repair button on the card. Checked again here, against this failure's
/// offer, because the verb is a URL any page could navigate to.
pub fn act(app: &AppHandle, id: &str, plugin: Option<&str>) {
    let Some(repair) = Repair::parse(id, plugin) else {
        return;
    };
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    let Some(failure) = &state.failure else {
        return;
    };
    if occupied(&state) || !offer(app, failure, true).allows(&repair) {
        return;
    }
    if repair == Repair::AutoFix {
        drop(state);
        return start(app, prompt::repair_prompt(), true);
    }
    if repair.restarts() {
        let runtime = is_runtime(&state);
        let messages = std::mem::take(&mut state.messages);
        state.attempt = Some(match state.pending.take() {
            Some(changes) => auto_fix_attempt(changes, &repair, messages, runtime),
            None => Attempt {
                label: repair.label(),
                previous: repair.to_json(),
                messages,
                runtime,
                at: Instant::now(),
            },
        });
    }
    drop(state);
    repair.perform(app);
}

/// The card's undo link: put back everything the newest repair changed.
pub fn undo(app: &AppHandle) {
    let doctor = app.state::<Doctor>();
    let mut state = doctor.inner.lock().unwrap();
    if occupied(&state) || state.failure.is_none() {
        return;
    }
    let Some(dir) = state.undo.pop() else {
        return;
    };
    let episode = state.episode;
    state.undoing = true;
    state.steps = vec![t!("正在撤销修改", "Undoing the changes").to_string()];
    let first = render(&state);
    drop(state);
    push(app, &first);

    let app = app.clone();
    std::thread::spawn(move || {
        let result = backup::undo(&dir, &crate::plugins::dsh_home()).and_then(|undone| {
            if undone.reinstall {
                reinstall_plugins(&app)?;
            }
            Ok(undone)
        });
        let doctor = app.state::<Doctor>();
        let mut state = doctor.inner.lock().unwrap();
        state.undoing = false;
        if !state.busy {
            state.steps.clear();
        }
        if result.is_ok() && state.undo.is_empty() {
            state.pending = None;
        }
        let message = match result {
            Ok(undone) if state.undo.is_empty() => Message::new(
                Role::Note,
                t!(
                    "已撤销 AI 的修改（恢复了 {} 个文件）。可以点「重启 dsh」再试一次。",
                    "The AI's changes are undone ({} files restored). Press \"Restart dsh\" to try again.",
                    undone.files
                ),
            ),
            Ok(undone) => Message::new(
                Role::Note,
                t!(
                    "已撤销 AI 最近一次的修改（恢复了 {} 个文件）。还可以再撤销更早的一次修复，或点「重启 dsh」再试一次。",
                    "The AI's latest changes are undone ({} files restored). Undo again for the earlier repair, or press \"Restart dsh\" to try again.",
                    undone.files
                ),
            ),
            Err(error) => {
                // Not undone: keep the backup on offer, whatever happened to
                // the card in the meantime.
                state.undo.push(dir);
                Message::new(Role::Error, redact::redact_user_paths(&error))
            }
        };
        if state.failure.is_none() {
            return;
        }
        if state.episode == episode {
            push_message(&mut state, message);
        }
        let next = render(&state);
        drop(state);
        push(&app, &next);
    });
}

/// After an undo restored the profile's package list: install from it again,
/// with dsh's own plugin command.
fn reinstall_plugins(app: &AppHandle) -> Result<(), String> {
    let (node, dsh) = tools(app)?;
    let package = dsh.package_dir();
    let manifest: Value = std::fs::read_to_string(package.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let bin = manifest["bin"]
        .as_str()
        .or_else(|| manifest["bin"]["dsh"].as_str())
        .unwrap_or("lib/bin.js");
    let mut command = std::process::Command::new(&node);
    dsh::apply_path(app, &mut command);
    command
        .arg(package.join(bin))
        .args(["plugin", "--profile", crate::plugins::PROFILE, "install"])
        .current_dir(crate::plugins::profile_dir(app))
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::server::CREATE_NO_WINDOW);
    }
    dsh::printed(command, Duration::from_secs(300)).map(|_| ()).ok_or(
        t!(
            "文件已恢复，但重新安装插件失败。可以在插件面板里重新安装。",
            "The files are restored, but reinstalling the plugins failed. Reinstall them from the plugin panel."
        )
        .to_string(),
    )
}

fn offer(app: &AppHandle, failure: &Failure, auto_fix: bool) -> Offer {
    Offer {
        plugins: if failure.rescue {
            crate::plugins::inventory(app)
                .into_iter()
                .map(|(name, _, _)| name)
                .collect()
        } else {
            Vec::new()
        },
        fix: failure.fix,
        auto_fix,
    }
}

/// Whether something is running that a new request, undo or button would race.
fn occupied(state: &State) -> bool {
    state.busy || state.undoing || state.detached.is_some()
}

/// A repair detached by a restart (see [`clear`]) has ended. What it changed
/// goes where the user will see it: on the card if dsh has already failed
/// again, or else on to the next failure as an attempt.
fn finish_detached(
    app: &AppHandle,
    mut state: std::sync::MutexGuard<'_, State>,
    detached: Detached,
    result: Result<(process::Answer, Offer), String>,
    changes: Vec<String>,
) {
    if !changes.is_empty() {
        let previous = json!({
            "id": "auto-fix",
            "changes": changes,
            "thenPressed": Repair::Restart.id(),
        });
        let mut message = match result {
            Ok((answer, offer)) => {
                Message::new(Role::Assistant, actions::split(&answer.text, &offer).0)
            }
            Err(error) => Message::new(Role::Error, redact::redact_user_paths(&error)),
        };
        message.changes = changes;
        if let Some(failure) = state.failure.as_mut() {
            // dsh already failed again, maybe before these changes were done.
            if failure.previous.is_none() {
                failure.previous = Some(previous);
            }
            let mut note = Message::new(
                Role::Note,
                t!(
                    "重启 dsh 之前开始的 AI 修复刚刚完成，改动如下。可以撤销，或点「重启 dsh」验证。",
                    "The AI repair that was running when dsh restarted has just finished, with the changes below. Undo them, or press \"Restart dsh\" to check them."
                )
                .to_string(),
            );
            note.changes = message.changes;
            push_message(&mut state, note);
        } else if state.attempt.is_none() {
            let mut messages = detached.messages;
            messages.push(message);
            state.attempt = Some(Attempt {
                label: t!("AI 修复", "the AI's repair").to_string(),
                previous,
                messages,
                runtime: detached.runtime,
                at: Instant::now(),
            });
        }
    }
    if state.failure.is_none() {
        return;
    }
    let next = render(&state);
    drop(state);
    push(app, &next);
}

fn push_message(state: &mut State, message: Message) {
    state.messages.push(message);
    let excess = state.messages.len().saturating_sub(MAX_MESSAGES);
    state.messages.drain(..excess);
}

/// The conversation as the model should see it.
///
/// A failed request leaves no answer, so the question that got none is dropped
/// with its error — the question after it is what the user is asking now, and
/// two user turns in a row is a shape some APIs refuse. The app's own notes
/// stay on the card. The window is then cut to start on a user turn, which
/// Anthropic's API requires.
fn model_history(messages: &[Message]) -> Vec<Value> {
    let mut history: Vec<&Message> = Vec::new();
    for message in messages {
        match message.role {
            Role::Error => {
                if history.last().is_some_and(|last| last.role == Role::User) {
                    history.pop();
                }
            }
            Role::Note => {}
            Role::User | Role::Assistant => history.push(message),
        }
    }
    let window = &history[history.len().saturating_sub(MODEL_MESSAGES)..];
    let first = window
        .iter()
        .position(|message| message.role == Role::User)
        .unwrap_or(window.len());
    window[first..]
        .iter()
        .map(|message| json!({ "role": message.role.as_str(), "content": message.content }))
        .collect()
}

fn tools(app: &AppHandle) -> Result<(PathBuf, dsh::Install), String> {
    let node = dsh::active_node(app).ok_or(t!(
        "找不到可用的 Node 运行环境，无法调用 DSH 配置的 AI。",
        "No usable Node was found, so the AI configured in DSH cannot be called."
    ))?;
    let dsh = dsh::current(app).ok_or(t!(
        "找不到已安装的 DSH，无法读取它的 AI 配置。",
        "No installed DSH was found, so its AI configuration cannot be read."
    ))?;
    Ok((node, dsh))
}

/// The configured models and dsh's default one, or `None` when they cannot be
/// read; the card then simply uses dsh's default.
fn list_models(app: &AppHandle) -> Option<(Vec<Value>, Option<String>)> {
    let (node, dsh) = tools(app).ok()?;
    let listed = process::models(&node, &dsh, &prompt::models_input(app, &dsh), &|command| {
        dsh::apply_path(app, command)
    })
        .map_err(|error| eprintln!("dsh-desktop: could not list the doctor's models: {error}"))
        .ok()?;
    let models = listed["models"].as_array().cloned().unwrap_or_default();
    let default_model = listed["current"].as_str().map(str::to_string);
    Some((models, default_model))
}

fn run(
    app: &AppHandle,
    repair: bool,
    backup_dir: Option<&PathBuf>,
    cancel: &AtomicBool,
    progress: &dyn Fn(String),
) -> Result<(process::Answer, Offer), String> {
    let (title, detail, history, offer, previous, choice, runtime) = {
        let doctor = app.state::<Doctor>();
        let state = doctor.inner.lock().unwrap();
        let failure = state.failure.as_ref().ok_or(t!(
            "这次失败的上下文已清除。",
            "The failure is no longer current."
        ))?;
        let choice = match state.choice.as_deref() {
            Some(KEY_CHOICE) => state
                .key
                .as_ref()
                .map(|key| json!({ "provider": "deepseek", "apiKey": key })),
            Some(id) => state
                .models
                .iter()
                .find(|model| model["id"] == id)
                .map(|model| json!({ "provider": model["provider"], "model": model["model"] })),
            None => None,
        };
        (
            failure.title.clone(),
            failure.detail.clone(),
            model_history(&state.messages),
            // A repair run's own answer does not offer another repair run.
            offer(app, failure, !repair),
            failure.previous.clone(),
            choice,
            failure.runtime.as_ref().map(|runtime| runtime.facts.clone()),
        )
    };
    let (node, dsh) = tools(app)?;
    let node_version = command::output(&node, &["--version"]).unwrap_or_else(|| "unknown".into());
    let node_ok = dsh::meets_floor(&node);
    let input = prompt::input(
        app,
        &dsh,
        prompt::Request {
            repair,
            choice,
            backup_dir: backup_dir.map(|dir| dir.display().to_string()),
            context: context::collect(app, &node_version, node_ok),
            node_version,
            title,
            detail,
            history,
            actions: offer.describe(),
            previous,
            runtime,
        },
    );
    let kind = if repair {
        process::Kind::Repair
    } else {
        process::Kind::Diagnose
    };
    let answer = process::ask(
        &node,
        &dsh,
        &input,
        kind,
        &|command| dsh::apply_path(app, command),
        cancel,
        progress,
    )?;
    Ok((answer, offer))
}

fn render(state: &State) -> String {
    serde_json::to_string(&view(state)).expect("doctor view is serializable")
}

fn view(state: &State) -> Value {
    let Some(failure) = &state.failure else {
        return json!({ "active": false });
    };
    let latest_answer = state
        .messages
        .iter()
        .rposition(|message| message.role == Role::Assistant);
    json!({
        "active": true,
        "failure": { "title": failure.title, "detail": failure.detail },
        "runtime": failure.runtime.as_ref().map(|runtime| runtime.category.as_str()),
        "checks": state.checks,
        "checking": state.checking,
        "blocked": state.blocked,
        "messages": state.messages.iter().enumerate().map(|(index, message)| json!({
            "role": message.role.as_str(),
            "content": message.content,
            "actions": if Some(index) == latest_answer {
                message.actions.iter().map(Repair::to_json).collect::<Vec<_>>()
            } else {
                Vec::new()
            },
            "steps": message.steps,
            "changes": message.changes,
        })).collect::<Vec<_>>(),
        "busy": occupied(state),
        "cancellable": state.busy,
        "repairing": state.repairing || state.detached.is_some(),
        "steps": if state.detached.is_some() && !state.busy && !state.undoing {
            vec![t!(
                "上一次 AI 修复仍在进行，完成后才能继续",
                "The previous AI repair is still running; wait for it to finish"
            )
            .to_string()]
        } else {
            state.steps.clone()
        },
        "canUndo": !state.undo.is_empty() && !occupied(state),
        "models": state.models.iter().map(|model| json!({
            "id": model["id"],
            "name": model["name"],
            "group": model["providerName"],
        })).collect::<Vec<_>>(),
        "choice": state.choice,
        "keyChoice": KEY_CHOICE,
        "hasKey": state.key.is_some(),
        "needsKey": state.needs_key && state.key.is_none(),
        "defaultModel": state.default_model,
        "model": state.model,
        "network": state.network,
    })
}

fn push(app: &AppHandle, view: &str) {
    crate::controls::eval(app, &call(view));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: Role, content: &str) -> Message {
        Message::new(role, content.into())
    }

    fn roles(history: &[Value]) -> Vec<&str> {
        history
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect()
    }

    fn failure() -> Failure {
        Failure {
            title: "t".into(),
            detail: "d".into(),
            rescue: false,
            fix: false,
            previous: None,
            runtime: None,
        }
    }

    #[test]
    fn view_is_an_object_not_a_quoted_json_string() {
        assert_eq!(
            call(r#"{"active":true,"messages":[]}"#),
            r#"window.__dshDoctor && window.__dshDoctor({"active":true,"messages":[]})"#
        );
    }

    #[test]
    fn a_failed_question_and_its_error_stay_off_the_model() {
        let history = model_history(&[
            message(Role::User, "first"),
            message(Role::Error, "no network"),
            message(Role::User, "again"),
        ]);
        assert_eq!(roles(&history), ["user"]);
        assert_eq!(history[0]["content"], "again");
    }

    #[test]
    fn the_apps_own_notes_stay_off_the_model() {
        let history = model_history(&[
            message(Role::User, "why"),
            message(Role::Assistant, "plugin a"),
            message(Role::Note, "tried it"),
            message(Role::User, "now what"),
        ]);
        assert_eq!(roles(&history), ["user", "assistant", "user"]);
    }

    #[test]
    fn a_cut_window_still_opens_on_a_user_turn() {
        let mut messages = Vec::new();
        for turn in 0..20 {
            messages.push(message(Role::User, &format!("q{turn}")));
            messages.push(message(Role::Assistant, &format!("a{turn}")));
        }
        messages.push(message(Role::User, "last"));
        let history = model_history(&messages);
        assert_eq!(history[0]["role"], "user");
        assert!(history.len() <= MODEL_MESSAGES);
        assert_eq!(history.last().unwrap()["content"], "last");
    }

    #[test]
    fn only_the_latest_answer_carries_buttons() {
        let mut old = message(Role::Assistant, "old");
        old.actions = vec![Repair::OpenLogs];
        let mut new = message(Role::Assistant, "new");
        new.actions = vec![Repair::Restart];
        let state = State {
            failure: Some(failure()),
            messages: vec![old, new],
            ..State::default()
        };
        let view = view(&state);
        assert_eq!(view["messages"][0]["actions"], json!([]));
        assert_eq!(view["messages"][1]["actions"][0]["id"], "restart");
    }

    #[test]
    fn a_repair_waits_for_the_user_to_restart() {
        let mut answer = message(Role::Assistant, "fixed");
        answer.actions = vec![Repair::Restart];
        answer.changes = vec!["edited a".into()];
        let state = State {
            failure: Some(failure()),
            messages: vec![answer],
            pending: Some(vec!["edited a".into()]),
            undo: vec![PathBuf::from("backup")],
            ..State::default()
        };
        let view = view(&state);
        assert_eq!(view["messages"][0]["actions"][0]["id"], "restart");
        assert_eq!(view["messages"][0]["changes"][0], "edited a");
        assert_eq!(view["canUndo"], true);
    }

    #[test]
    fn the_changes_become_the_attempt_however_dsh_is_restarted() {
        let attempt = auto_fix_attempt(
            vec!["edited a".into()],
            &Repair::Restart,
            vec![message(Role::User, "why")],
            false,
        );
        assert_eq!(attempt.previous["id"], "auto-fix");
        assert_eq!(attempt.previous["changes"][0], "edited a");
        assert_eq!(attempt.previous["thenPressed"], "restart");
        assert_eq!(attempt.messages.len(), 1);
    }

    #[test]
    fn an_undo_in_flight_cannot_be_cancelled_or_raced() {
        let state = State {
            failure: Some(failure()),
            undoing: true,
            undo: vec![PathBuf::from("older")],
            ..State::default()
        };
        assert!(occupied(&state));
        let view = view(&state);
        assert_eq!(view["busy"], true);
        assert_eq!(view["cancellable"], false);
        assert_eq!(view["canUndo"], false);
    }

    #[test]
    fn a_runtime_failure_says_so_to_the_card() {
        let mut runtime = failure();
        runtime.runtime = Some(Runtime {
            key: "rpc|agent-preset/invalid|session/create".into(),
            category: runtime::Category::Plugins,
            facts: json!({}),
        });
        let state = State {
            failure: Some(runtime),
            ..State::default()
        };
        assert!(is_runtime(&state));
        assert_eq!(view(&state)["runtime"], "plugins");

        let startup = State {
            failure: Some(failure()),
            ..State::default()
        };
        assert!(!is_runtime(&startup));
        assert_eq!(view(&startup)["runtime"], Value::Null);
    }

    #[test]
    fn a_runtime_prompt_points_at_the_runtime_causes() {
        let runtime = prompt::system(false, true);
        assert!(runtime.contains("never started"));
        assert!(runtime.contains("does again what failed"));
        assert!(!runtime.contains("SITUATION") && !runtime.contains("LOOK") && !runtime.contains("VERIFY"));
        let startup = prompt::system(false, false);
        assert!(startup.contains("fail to start"));
        assert!(!startup.contains("never started"));
    }

    #[test]
    fn a_detached_repair_holds_off_the_next_one() {
        let state = State {
            failure: Some(failure()),
            detached: Some(Detached {
                generation: 1,
                messages: Vec::new(),
                runtime: false,
            }),
            ..State::default()
        };
        assert!(occupied(&state));
        let view = view(&state);
        assert_eq!(view["cancellable"], false);
        assert_eq!(view["steps"].as_array().unwrap().len(), 1);
    }
}
