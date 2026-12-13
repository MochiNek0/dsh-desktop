//! Starting `dsh web` before the window exists.
//!
//! `dsh web` takes seconds to come up, and almost all of that is dsh's own:
//! loading its layer stack and plugins before it binds a port. Nothing here can
//! make that shorter. What can be shorter is how long it waits to begin. The
//! ordinary path starts it from [`crate::boot`], which runs once the setup hook
//! has built the window — about half a second of WebView2 coming up, plus the
//! tray and the phone gateway — and then walks the pre-start steps one by one.
//! Measured on a Windows machine: dsh was spawned at ~520 ms, with nothing
//! between those steps and the spawn that needed to wait for the window.
//!
//! So the setup hook calls [`begin`] first, before the window, and this decides
//! on a thread of its own whether the start can go ahead without one. It can
//! when every step the boot would run before the spawn either does nothing on
//! this launch or does something that needs no window:
//!
//! - **The gate** has nothing to ask: there is a dsh, behind a Node new enough.
//! - **The first-launch plugin panel** is not due. That path shows the panel
//!   *instead of* starting dsh.
//! - **Adopting the signal plugin** will not install anything; see
//!   [`crate::plugins::adopt_is_quiet`]. What it does do — refresh the staged
//!   copy, re-link a link whose target is gone — is files, and runs here.
//! - **The Desktop import** will not ask; see
//!   [`crate::desktop_import::would_offer_now`].
//! - **Safe mode** is off. Keeping plugins off the stack is a write on every
//!   start for as long as it lasts, and a launch in that state is already one
//!   in trouble; it gets the ordinary path, which says what it is doing.
//! - **The plugin audit** runs here, as it would have run there.
//!
//! When any of that does not hold this does nothing at all, and the boot walks
//! the steps itself exactly as it always has. When the spawn itself fails, the
//! same: the boot spawns again on the ordinary path and reports the failure on
//! the loading page, which is the one place that can say it.
//!
//! The dsh-link fixup (`dsh::link_shims`) is not a pre-start step in any
//! sense that matters — it puts entries on the user's PATH and nothing about
//! `dsh web` reads them — so it stays in the boot, after this.

use std::sync::mpsc::Receiver;
use std::sync::Mutex;
use std::thread::JoinHandle;

use tauri::AppHandle;

use crate::server::{self, Event, Server};

/// A `dsh web` started by [`begin`], for the boot to adopt.
pub struct Started {
    pub server: Server,
    pub events: Receiver<Event>,
    /// What [`crate::plugins::audit`] cleared on the way, for the status line
    /// the boot would have drawn from it.
    pub cleared: Vec<String>,
}

/// The decision, still being made or made. Taken once, by the boot.
static ATTEMPT: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Where the started `dsh web` waits for the boot, and whether the app has
/// already started shutting down.
///
/// The spawn and filing it here happen under this lock, and so does
/// [`abandon`]: so a quit that lands while the boot has not adopted the server
/// yet either stops the attempt before it spawns or finds the server here and
/// stops it. Without that it belongs to nobody — `shut_down` only stops what is
/// in the session — and on macOS, with no job object behind it, it outlives the
/// app until the next launch's sweep.
static SLOT: Mutex<Slot> = Mutex::new(Slot {
    closed: false,
    started: None,
});

struct Slot {
    closed: bool,
    started: Option<Started>,
}

fn slot() -> std::sync::MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Decide, off the main thread, whether `dsh web` can start now, and start it
/// if so. `visible` is whether this launch shows a window — a login-item start
/// does not, and skips the steps that only run for one.
///
/// Call once, from the setup hook, after [`crate::login_env::start`] (the spawn
/// waits for its read) and before anything slow.
pub fn begin(app: &AppHandle, visible: bool) {
    let app = app.clone();
    let attempt = std::thread::spawn(move || attempt(&app, visible));
    *ATTEMPT.lock().unwrap() = Some(attempt);
}

/// The `dsh web` [`begin`] started, waiting for the decision if it is still
/// being made. `None` when it did not start one — or [`begin`] was never
/// called, or this was already taken — and the boot takes the ordinary path.
pub fn take() -> Option<Started> {
    let attempt = ATTEMPT.lock().unwrap().take()?;
    if attempt.join().is_err() {
        eprintln!("dsh-desktop: the early start panicked; starting dsh the ordinary way");
    }
    slot().started.take()
}

/// The app is on its way out: stop a `dsh web` the boot has not adopted yet,
/// and keep an attempt still deciding from starting one. Called from
/// `shut_down`. Does not wait for the attempt.
pub fn abandon() {
    let mut slot = slot();
    slot.closed = true;
    if let Some(mut started) = slot.started.take() {
        started.server.stop();
    }
}

fn attempt(app: &AppHandle, visible: bool) {
    // In the order the boot asks them, cheapest first where that is free.
    if crate::dsh::needs_setup(app) {
        return;
    }
    if visible && !crate::plugins::guided(app) {
        return;
    }
    if visible && !crate::plugins::adopt_is_quiet(app) {
        return;
    }
    if crate::desktop_import::would_offer_now(app, visible) {
        return;
    }
    if crate::plugins::safe(app) {
        return;
    }

    // The boot runs this only for a launch with a window; so does this. Quiet
    // was checked above, so it installs nothing and reports nothing — the
    // closure is never called — and answers `false`.
    if visible {
        crate::plugins::adopt(app, &|_, _| {});
    }

    let cleared = crate::plugins::audit(app);

    // Held across the spawn; see [`SLOT`].
    let mut slot = slot();
    if slot.closed {
        return;
    }
    match server::start(app, None) {
        Ok((server, events)) => {
            slot.started = Some(Started {
                server,
                events,
                cleared,
            });
        }
        Err(error) => {
            eprintln!("dsh-desktop: could not start dsh early ({error}); the boot will try again");
        }
    }
}
