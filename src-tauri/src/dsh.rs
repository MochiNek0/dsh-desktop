//! The dsh this app runs: finding it, and getting one onto the machine when
//! there is none.
//!
//! Nothing about dsh ships inside the app and nothing here unpacks it. dsh is a
//! global npm install — `npm install -g @deepseek-ai/dsh` — so the copy the app
//! starts is the same copy the user's terminal gets, and updating it is one npm
//! command rather than a download into a staging directory and a rename on the
//! next launch.
//!
//! Both the installing and the updating live in a script beside the app —
//! `resources/install-deps.ps1` on Windows and `resources/install-deps.sh` on
//! macOS and Linux. This module decides *whether* to run one and reports what it
//! prints onto the loading page. Keeping one implementation per platform matters
//! more than keeping it in Rust: the script has to detect Node, fetch and verify
//! a Node archive, and measure a list of registry mirrors before walking it, and
//! a second copy of all that would drift.
//!
//! Nothing installs itself any more. It used to: a launch with no dsh ran the
//! script's `install` mode, and the Windows installer ran the same mode at
//! install time, and that mode picked the Node — the first one on PATH, or one
//! it downloaded when nothing on PATH cleared the floor. On a machine that
//! already had Node, just not the one the script would pick, that left a second
//! Node beside the first; on a machine whose only Node was too old it made that
//! choice while nobody was looking. Both callers are gone. [`gate`] now hands a
//! machine with no dsh — or with a dsh behind a Node below [`NODE_MINIMUM`] — to
//! [`crate::setup::present`], which lists every Node it can find and lets the
//! user say which one, and the modes that script offers (`switch`,
//! `install-dsh`, `install-node`) each act on an answer rather than a guess.
//!
//! Nothing here writes the user's PATH, either. A desktop app editing the
//! environment of every terminal on the machine is a change the user did not ask
//! for and cannot see, and on Windows it does not even work: the user PATH is
//! searched after the machine PATH, so an entry written there loses to the
//! symlink nvm-for-windows keeps on the machine PATH — the app would announce a
//! switch the terminal never made. So the script writes down what it installed
//! instead of publishing it.
//!
//! Which leaves two places a dsh can be, and [`search_path`] is where the order
//! between them is decided: **the user's PATH first whenever it has a dsh the
//! app can run, and `bootstrap.json` when it does not.** Deferring to the PATH is
//! what
//! keeps this app and the user's terminal on the same install of the same
//! package instead of one each. The marker still matters — a Node this app
//! unpacked under its own data directory is on nobody's PATH, and there it is
//! the *only* record of where that Node and its dsh are, so a marker that cannot
//! be read is an app that reports no dsh at all. See [`marker`], and
//! [`terminal`] for what the user gets instead of a PATH entry.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use semver::Version;
use tauri::{AppHandle, Manager};

use crate::settings::{Channel, RegistrySource};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The package the whole thing is about.
pub(crate) const PACKAGE: &str = "@deepseek-ai/dsh";

/// The names npm's shims go by, most specific first: the `.cmd` wrapper npm
/// writes on Windows, then the bare name it uses everywhere else.
///
/// Named once and shared, because a typo in one copy is a tool the app decides
/// is missing — and the copies are far apart: [`current`] resolves the dsh this
/// launch runs, while `plugins.rs` asks [`tool`] about the same two names to
/// tell a broken shim from an absent one. Listing both on every platform is
/// deliberate: [`look_up`] joins each onto directories that only hold one of
/// them, so the wrong name simply never matches.
pub const DSH: &[&str] = &["dsh.cmd", "dsh"];
/// pnpm's, which dsh forwards every plugin install to; see `plugins.rs`.
pub const PNPM: &[&str] = &["pnpm.cmd", "pnpm"];
/// Node's, which is what [`npm`] runs npm's own entry point with.
const NODE: &[&str] = &["node.exe", "node"];

/// The oldest Node a dsh may be run with.
///
/// dsh declares no `engines` field itself, but its direct dependency
/// commander@15 declares `>=22.12.0`, so anything under that will not run dsh at
/// all — and its native modules (koffi, node-pty) are built against one Node's
/// ABI on top of that.
///
/// Has to match `$NodeMinimum` in `install-deps.ps1` and `NODE_MINIMUM` in
/// `install-deps.sh`; [`tests::the_floor_matches_the_scripts`] is what keeps the
/// three from drifting. The scripts decide which Nodes the chooser offers; this
/// copy decides whether a machine that already has a dsh is asked at all.
pub(crate) const NODE_MINIMUM: &str = "22.19.0";

/// What a dsh install costs over the wire. Quoted to the user before they agree
/// to it, because it is a lot. Measured, not estimated: 587 packages, 185 MB of
/// tarballs, four minutes on a 2 MB/s link.
fn download_size() -> &'static str {
    t!("约 185 MB", "about 185 MB")
}

/// How long the startup check waits for npm before the app stops waiting on it.
///
/// This one runs before dsh does, so it is time the user spends looking at the
/// loading page. Offline, or behind a proxy that never answers, `npm view`
/// would sit there for far longer than anyone will forgive — and the answer was
/// never load-bearing: there is a working dsh on disk either way.
///
/// Measured at 10s against registry.npmjs.org on a connection that was
/// otherwise fine — most of it npm starting up — so this leaves half again as
/// much headroom. What it costs is bounded by the failure it is there for:
/// offline fails in well under a second, because the name does not resolve.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a dsh gets to answer `--version`. Nothing about it touches the
/// network — this is a local process starting — so the only thing this bounds
/// is a dsh that is broken enough to hang, and it still sits between the user
/// and their window.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an answer from the registry is treated as still true.
///
/// The check no longer holds up the boot (see [`check_in_background`]), but it
/// is still an npm process and a trip to the registry on every launch for no
/// news. Once every few hours is enough to put a new release in front of
/// someone the same day they could have had it.
///
/// Only a check that got an answer counts, so a failure retries on the next
/// launch rather than being remembered for six hours.
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How often a running child is looked in on. Nothing waits on the answer
/// except a progress bar and, at the end, the boot.
const POLL: Duration = Duration::from_millis(200);

/// The bootstrap script running right now, if one is. Kept reachable so that
/// quitting the app takes it down rather than leaving npm writing to disk with
/// no owner — see [`stop`].
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// A child of ours, and what makes sure it does not outlive us.
struct Running {
    child: Child,
    /// Held for as long as it runs; see [`crate::server::Job`]. This is the
    /// backstop for a crash or a force-kill, where [`stop`] never runs.
    #[cfg(windows)]
    _job: Option<crate::server::Job>,
}

/// What `install-deps.ps1` wrote down about what it installed. Absent on a
/// machine where it has never run, or has never had anything to do.
///
/// This is how the app finds a Node that is on the user's PATH but not on this
/// process's — see the module docs.
#[derive(Default)]
struct Bootstrap {
    /// The Node the script settled on, ours or the machine's.
    node: Option<PathBuf>,
    /// npm's entry point beside it.
    npm: Option<PathBuf>,
    /// Where `npm install -g` puts things, which is also where `dsh.cmd` and
    /// the `node_modules` holding dsh live.
    prefix: Option<PathBuf>,
}

fn bootstrap(app: &AppHandle) -> Bootstrap {
    let Some(path) = app_dir(app).map(|dir| dir.join("bootstrap.json")) else {
        return Bootstrap::default();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Bootstrap::default();
    };
    marker(&text)
}

/// What [`bootstrap`] makes of the marker's contents. Split from the read so
/// that the parse — which is what this app got wrong, silently, for every
/// machine the script installed a Node on — can be tested without an app.
fn marker(text: &str) -> Bootstrap {
    // The BOM is not decoration. `install-deps.ps1` wrote this file with
    // `Out-File -Encoding utf8`, and under Windows PowerShell 5.1 — which is
    // what `powershell.exe` is, and what both the NSIS hook and [`interpreter`]
    // run the script with — that emits a UTF-8 BOM. `serde_json` does not skip
    // one: it answers `expected value at line 1 column 1`, and every field below
    // came back empty.
    //
    // That was invisible for as long as npm's default prefix was on the user's
    // PATH, because [`search_path`] falls back to it. On a machine where the
    // script installed its own Node it is not: the marker is the only record of
    // where that Node and its dsh are, so the app reported no dsh at all while
    // `dsh.cmd` sat in the prefix answering `--version` perfectly well.
    //
    // The script no longer writes a BOM, and its `install` mode rewrites the
    // marker on every app upgrade, so this is not what carries the fix. It is
    // for the machine that is already broken and has not upgraded yet — and for
    // the next thing that writes this file without being asked what encoding it
    // meant.
    let Ok(state) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
    else {
        return Bootstrap::default();
    };

    let read = |key: &str| {
        state
            .get(key)
            .and_then(|value| value.as_str())
            .map(PathBuf::from)
    };

    Bootstrap {
        node: read("nodeExe"),
        npm: read("npmCli"),
        prefix: read("prefix"),
    }
}

/// Where npm puts a global package's shims for a given prefix: the prefix itself
/// on Windows, and `<prefix>/bin` everywhere else.
///
/// One definition, because two places depend on agreeing with it — the directory
/// [`search_path`] searches, and the directory a `--prefix` install has to land
/// its shims in for that search to find them. They were the same expression
/// written twice, which is how they come apart.
pub fn shim_dir(prefix: &Path) -> PathBuf {
    if cfg!(windows) {
        prefix.to_path_buf()
    } else {
        prefix.join("bin")
    }
}

/// Every directory a command of ours might be in, in the order this launch is
/// willing to take one from: the directories the marker records, and the PATH
/// this process inherited — whichever of the two the user's own shell agrees
/// with going first.
///
/// **The PATH wins whenever it has a dsh the app can run** — see
/// [`usable_dsh_on_path`] for what that second half rules out. That is the whole
/// of the rule, and it is what keeps the app and the terminal running the same
/// binary rather than two installs of the same package. dsh is a global npm
/// package: a user with a version manager can easily have one in each of two
/// Nodes, and the marker used to decide between them on its own — the app ran
/// the Node some earlier launch had recorded, the terminal ran whatever
/// `nvm use` last pointed at, and nothing said so. Deferring to the PATH means
/// there is only ever one answer to "which dsh is this", and it is the one the
/// user can see for themselves by typing `dsh`.
///
/// The marker is then what it should always have been: a fallback for the dsh
/// no shell can reach. A Node this app unpacked under its own data directory is
/// on nobody's PATH — deliberately, since putting it there would shadow the
/// user's own `node` — and neither is a Node the chooser adopted that is not the
/// one the version manager currently points at. Both are found here, and only
/// when the PATH has nothing to say.
///
/// npm puts a global package's shims in the prefix itself on Windows and in
/// `<prefix>/bin` everywhere else, so what the marker records is npm's prefix
/// and the directory to search for is derived from it.
fn search_path(app: &AppHandle) -> Vec<PathBuf> {
    let state = bootstrap(app);
    let shims = state.prefix.as_deref().map(shim_dir);
    let node_dir = state
        .node
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);

    // The app's own prefix, which is where [`tool_prefix`] puts a tool when
    // neither the recorded nor the installed prefix can be written to. Listed
    // unconditionally and without creating it: a tool installed there has to be
    // findable afterwards, and on the machines that never need it this is one
    // directory that does not exist and matches nothing.
    //
    // Last of the three, so a pnpm beside dsh still wins over a stale copy here.
    let own = app_dir(app).map(|dir| shim_dir(&dir.join("npm")));

    // The user's terminal PATH rather than launchd's on a Finder launch; see
    // `login_env`.
    // Minus an AppImage's `usr/bin`, which `AppRun` puts first: it carries its
    // own `xdg-open`, and nothing a child runs should be the bundle's.
    let inherited: Vec<PathBuf> = std::env::split_paths(&crate::login_env::path())
        .filter(|entry| !in_an_appimage(entry))
        .collect();
    let marked: Vec<PathBuf> = [shims, node_dir, own].into_iter().flatten().collect();

    // One block or the other first, never interleaved, so the Node found here is
    // the one paired with the dsh found here. On Windows npm's `dsh.cmd` runs the
    // `node.exe` beside it and the pairing takes care of itself; everywhere else
    // the shim is a script with a `#!/usr/bin/env node` shebang, and a search
    // that took dsh from one block and Node from the other would load native
    // modules built for a different ABI than the Node loading them.
    if usable_dsh_on_path() {
        inherited.into_iter().chain(marked).collect()
    } else {
        marked.into_iter().chain(inherited).collect()
    }
}

/// Whether the dsh on the user's PATH — their login shell's, see
/// [`crate::login_env`] — is one the app can actually run: the condition
/// [`search_path`] orders itself by.
///
/// Also what the runtime panel greys its switch buttons off: while this is true
/// the marker a switch writes is the loser of that ordering on every launch, so
/// adopting another Node from the panel would buy a restart and the same list
/// back. See `setup::payload`.
///
/// Both halves are needed, and the second is not a nicety. A PATH whose dsh sits
/// behind a Node below [`NODE_MINIMUM`] is exactly what an install predating the
/// floor looks like, and deferring to it would be a loop with no way out: the
/// launch resolves that dsh, [`node_is_new_enough`] rejects the Node under it,
/// the chooser opens, the user picks a Node that works — and the next lookup
/// walks straight past the marker they just wrote back to the same unusable dsh.
/// Falling back to the marker is what lets their answer stick.
///
/// Answered once. The PATH does not change under a running process, and a
/// version manager that repoints a symlink mid-session is not worth a
/// `node --version` on every child spawn — [`apply_path`] is a caller.
pub fn usable_dsh_on_path() -> bool {
    static ANSWER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

    *ANSWER.get_or_init(|| {
        let inherited: Vec<PathBuf> = std::env::split_paths(&crate::login_env::path()).collect();

        if !dsh_on(&inherited) {
            return false;
        }
        // No Node beside it is not a dsh to defer to. Nothing is lost by saying
        // so: the marker goes first, and these directories are still on the end
        // of the list for [`look_up`] to reach.
        let Some(node) = first_on(&inherited, NODE) else {
            return false;
        };
        // An unanswerable Node is not grounds to overrule the user's own PATH,
        // the same way it is not grounds to open the chooser.
        meets_floor(&node).unwrap_or(true)
    })
}

/// Whether any of `dirs` holds a dsh.
///
/// Asked against a plain list rather than through [`look_up`], because
/// [`search_path`] is what calls it and the two would otherwise recurse.
fn dsh_on(dirs: &[PathBuf]) -> bool {
    first_on(dirs, DSH).is_some()
}

/// The first of `names` present in `dirs`, as an absolute path. What [`look_up`]
/// is once the list of directories has been settled.
fn first_on(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    dirs.iter().find_map(|dir| {
        names
            .iter()
            .map(|name| dir.join(name))
            .find(|candidate| present(candidate))
    })
}

/// The first of `names` that exists in [`search_path`], as an absolute path.
///
/// Resolved here rather than left to `Command::new`, which searches the PATH
/// this process started with — the one that predates anything the installer did.
pub fn look_up(app: &AppHandle, names: &[&str]) -> Option<PathBuf> {
    first_on(&search_path(app), names)
}

/// The Node this launch would run dsh with, for the runtime panel to mark.
///
/// The same lookup [`node_is_new_enough`] makes, exposed because the panel lists
/// every Node on the machine and one of them is the one in use — and which one
/// that is cannot be read off the marker any more, now that the PATH can outrank
/// it. See [`search_path`].
pub fn active_node(app: &AppHandle) -> Option<PathBuf> {
    look_up(app, NODE)
}

/// Whether npm left an entry at `path` — the question [`look_up`] is actually
/// asking, which is not the same as `is_file`.
///
/// On Windows a global shim is a plain `.cmd` file and the two agree. Everywhere
/// else it is a symlink into `<prefix>/lib/node_modules`, and `is_file` follows
/// it: a shim whose target is gone — a Node switched by nvm/fnm/asdf/volta, a
/// half-removed global package, a distro Node upgraded underneath — reads as
/// *absent*, so this said "no pnpm" and "no dsh" on a machine that has both
/// names sitting right there in the prefix.
///
/// Answering that with the file gone is worse than answering it wrongly: the
/// caller reinstalls over a broken link, or reports that there is no dsh at all
/// while `dsh` works in the user's terminal. `symlink_metadata` does not follow
/// the link, so a dangling shim is found, handed back, and allowed to fail as
/// what it is — see [`executable`], which is where a broken one gets caught with
/// something specific to say.
fn present(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        // A directory named `pnpm` is not the pnpm we are looking for.
        Ok(metadata) => !metadata.is_dir(),
        Err(_) => false,
    }
}

/// Whether `path` resolves to something that can actually be run.
///
/// [`present`] deliberately accepts a dangling symlink, so somebody has to be
/// the one that notices. This is it: `metadata` follows the link, so this is
/// false exactly when the shim points at nothing — and on Unix it also checks
/// the executable bit, because a global bin that lost it fails to spawn with an
/// error no more helpful than the dangling case.
fn executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if metadata.is_dir() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return metadata.permissions().mode() & 0o111 != 0;
    }
    #[cfg(not(unix))]
    true
}

/// What [`look_up`] found, as the three states a caller actually has to tell
/// apart.
///
/// A pair of `Option`-returning calls — one for "is it there", one for "is it
/// broken" — makes the interesting state the *absence* of one answer and the
/// presence of another, which every caller has to reassemble correctly and no
/// single call can answer. It also walks the search path twice, so the two
/// answers can describe different files if the directory changes in between.
/// One enum from one walk removes both problems.
pub enum Tool {
    /// There and runnable.
    ///
    /// No path: every caller so far only needs to know that it is usable,
    /// because what actually runs it is dsh through [`apply_path`] rather than
    /// this app spawning it directly. Carrying one nobody reads is a promise
    /// that the value has been checked for the caller's purpose, which it has
    /// not.
    Ready,
    /// There but not runnable, with the reason spelled out for the user. The
    /// state that used to be invisible: the name is in the prefix, so nothing
    /// reinstalls it, and every attempt to run it fails far from the cause.
    Broken(String),
    /// Not on the search path at all.
    Missing,
}

/// Resolve one tool by its platform names, in one walk of the search path.
pub fn tool(app: &AppHandle, names: &[&str]) -> Tool {
    let Some(path) = look_up(app, names) else {
        return Tool::Missing;
    };
    if executable(&path) {
        return Tool::Ready;
    }

    let shown = path.display();
    Tool::Broken(match std::fs::read_link(&path) {
        // The common one: npm's symlink outliving what it pointed at.
        //
        // `read_link` hands back the target exactly as stored, and npm writes a
        // relative one (`../lib/node_modules/pnpm/bin/pnpm.cjs`). Testing that
        // as-is would resolve it against this process's working directory —
        // wherever the app happens to have been started — and call a perfectly
        // good shim dangling. So it is resolved against the link's own directory,
        // which is what the kernel does.
        Ok(target) if !resolve(&path, &target).exists() => t!(
            "{} 指向的目标已经不存在（{}）。这通常是切换过 Node 版本（nvm / fnm / asdf / volta）或全局包被删掉一半留下的断链。",
            "{} points at something that no longer exists ({}). That is usually a dangling link left by switching Node versions (nvm/fnm/asdf/volta) or a half-removed global package.",
            shown,
            target.display()
        ),
        Ok(target) => t!(
            "{} 指向 {}，但它不可执行。",
            "{} points at {}, which is not executable.",
            shown,
            target.display()
        ),
        Err(_) => t!(
            "{} 存在，但不可执行。",
            "{} exists but is not executable.",
            shown
        ),
    })
}

/// A symlink's target as an absolute path: relative to the directory the link
/// sits in, which is how the kernel reads it. An already-absolute target is
/// returned unchanged.
fn resolve(link: &Path, target: &Path) -> PathBuf {
    if target.is_absolute() {
        return target.to_path_buf();
    }
    link.parent().unwrap_or(Path::new(".")).join(target)
}

/// The dsh command this launch will run.
pub struct Install {
    /// What to execute. On Windows this is npm's `dsh.cmd` shim, which std
    /// routes through cmd.exe with the correct argument quoting.
    pub bin: PathBuf,
    pub version: Version,
    /// The npm global prefix this dsh sits in, when the tree around it is one
    /// `npm install -g` built; see [`prefix_of`]. Whether an update can actually
    /// be written there is [`updatable`]'s question.
    prefix: Option<PathBuf>,
}

impl Install {
    /// The installed `@deepseek-ai/dsh` package, for a script that needs one
    /// of the libraries it carries. See `desktop_import`.
    pub fn package_dir(&self) -> PathBuf {
        root_of(&self.bin).join("node_modules").join(PACKAGE)
    }
}

/// Find it, the same way for every caller, so that the version being checked is
/// the version that will run.
///
/// 1. `DSH_BIN` — an explicit choice, so it wins outright.
/// 2. `dsh` on the user's own PATH — the one they get by typing `dsh`.
/// 3. `dsh` in the npm prefix the bootstrap script recorded.
///
/// See [`search_path`] for why the middle one is not last: the app deferring to
/// the terminal is what stops the two running different installs of the same
/// package without saying so.
///
/// `None` means the machine has no dsh at all, which [`gate`] answers by putting
/// the chooser up — including the case where the name is in the prefix but the
/// shim behind it is broken, which is treated as no dsh rather than handed back
/// as one whose every command fails. [`tool`] is what turns that into something
/// to say.
pub fn current(app: &AppHandle) -> Option<Install> {
    let bin = match std::env::var_os("DSH_BIN") {
        Some(bin) => PathBuf::from(bin),
        None => {
            let found = look_up(app, DSH)?;
            // A dangling shim is not a dsh. Saying so here means `gate`
            // reinstalls instead of handing back an install whose every command
            // fails, and `version_of` below is not asked to run a broken link.
            if !executable(&found) {
                eprintln!(
                    "dsh-desktop: {} is not runnable; treating this machine as having no dsh",
                    found.display()
                );
                return None;
            }
            found
        }
    };

    let version = manifest_version(&root_of(&bin)).or_else(|| version_of(bin.as_os_str()))?;
    let prefix = prefix_of(&bin);

    Some(Install {
        bin,
        version,
        prefix,
    })
}

/// Why there is still no dsh to start after a script that said it put one
/// there, or `None` when [`current`] finds one.
///
/// The script's exit code only covers what happened while it ran. On Windows
/// an antivirus (Defender, 360, Huorong) can quarantine `node.exe`, the shim or
/// files out of the package moments after npm wrote them, and the boot then
/// went on to spawn a dsh that was no longer there. Listing what is gone, from
/// what the marker says was installed, is what points at the cause.
pub fn vanished(app: &AppHandle) -> Option<String> {
    if current(app).is_some() {
        return None;
    }

    let state = bootstrap(app);
    let mut expected: Vec<PathBuf> = state.node.into_iter().collect();
    if let Some(prefix) = state.prefix.as_deref() {
        let shim = if cfg!(windows) { "dsh.cmd" } else { "dsh" };
        expected.push(shim_dir(prefix).join(shim));
        expected.push(package_root(prefix).join(PACKAGE).join("package.json"));
    }
    let gone: Vec<String> = expected
        .iter()
        .filter(|path| !path.exists())
        .map(|path| format!("  {}", path.display()))
        .collect();

    let dir = app_dir(app).map_or_else(String::new, |dir| dir.display().to_string());
    Some(if gone.is_empty() {
        t!(
            "安装脚本报告成功，但装好的 dsh 无法运行。如果装了杀毒软件（Windows 安全中心、360、火绒等），它可能拦下了其中的文件：请把 {} 加进杀毒软件的排除项或信任区，再重新安装。",
            "The install reported success, but the dsh it installed cannot run. If an antivirus is installed (Windows Security, 360, Huorong…), it may have blocked some of its files: add {} to its exclusions or trusted list, then install again.",
            dir
        )
    } else {
        t!(
            "安装脚本报告成功，但这些文件随后不见了：\n{}\n\n多半是杀毒软件（Windows 安全中心、360、火绒等）把它们隔离了。请把 {} 加进杀毒软件的排除项或信任区，再重新安装。",
            "The install reported success, but these files have since disappeared:\n{}\n\nThat is almost always an antivirus (Windows Security, 360, Huorong…) quarantining them. Add {} to its exclusions or trusted list, then install again.",
            gone.join("\n"),
            dir
        )
    })
}

/// The npm global prefix holding `bin`, if the tree around it is the one a
/// global install builds.
///
/// On Windows the shim sits in the prefix with the package under the
/// `node_modules` beside it; everywhere else the shim is in `<prefix>/bin` and
/// the package under `<prefix>/lib/node_modules`. Something laid out a third way
/// is a version manager's shim, a pnpm link, or a `DSH_BIN` pointing into a
/// checkout, and `npm install -g --prefix` aimed at it would build a *second*
/// dsh in a directory nothing on PATH looks at rather than replacing the one
/// that is there.
fn prefix_of(bin: &Path) -> Option<PathBuf> {
    let dir = bin.parent()?;
    let manifest = Path::new("node_modules").join(PACKAGE).join("package.json");

    if dir.join(&manifest).is_file() {
        return Some(dir.to_path_buf());
    }

    let prefix = dir.parent()?;
    prefix
        .join("lib")
        .join(&manifest)
        .is_file()
        .then(|| prefix.to_path_buf())
}

/// The prefix to install an update into: the one this dsh is in, once npm has
/// somewhere it can actually write. A `sudo npm i -g` into `/usr/local`, or a
/// distribution's `/usr`, answers `None` — asking for a password is no more on
/// the table here than it is in the install script.
///
/// Probed rather than read off a permission bit: Windows has ACLs rather than a
/// mode, and on Unix the answer depends on the user's groups, so the only
/// reliable form of the question is the one npm is about to ask anyway. It is
/// not part of [`current`] because that one only wants to know where dsh is, and
/// writing to answer it would be a side effect on every launch.
fn updatable(installed: &Install) -> Option<&Path> {
    let prefix = installed.prefix.as_deref()?;
    writable(&package_root(prefix)).then_some(prefix)
}

/// Whether a file can be created in `dir` — the only reliable form of the
/// question, for the reasons in [`updatable`]. Shared with
/// [`unwritable_prefix`] so the update path and the plugin path cannot come to
/// different conclusions about the same directory.
fn writable(dir: &Path) -> bool {
    // The pid keeps two copies of the app out of each other's way. There is only
    // ever meant to be one — see the single-instance plugin — but a file left
    // behind by a crash would otherwise be a permanent "no".
    let probe = dir.join(format!(".dsh-write-probe-{}", std::process::id()));
    let allowed = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    allowed
}

/// The npm global prefix a `-g` install would land in, when this process cannot
/// write to it — `None` when it can, or when there is no prefix to check.
///
/// This is the Linux failure the plugin panel used to report as a bare npm exit
/// code: a distribution's Node keeps its global prefix under `/usr`, so
/// `npm install -g pnpm` fails with `EACCES` for reasons that have nothing to do
/// with the network or the registry. Windows never sees it, because npm's prefix
/// there is a per-user directory under `%APPDATA%`.
///
/// The probe is aimed at the deepest directory that already exists, since npm
/// creates the rest: probing a missing `lib/node_modules` would report every
/// fresh prefix as unwritable.
pub fn unwritable_prefix(app: &AppHandle) -> Option<PathBuf> {
    let prefix = bootstrap(app)
        .prefix
        .or_else(|| current(app).and_then(|install| install.prefix))?;

    // A prefix that is not there at all is not reported as unwritable:
    // "missing" is a different problem, and the advice below — move npm's
    // prefix — would not address it.
    if !prefix.is_dir() {
        return None;
    }

    // The deepest level that exists, which is the one npm would write into and
    // so the one worth naming. `usable_prefix` asks the same question of the
    // same directory; this reports *which* directory rather than yes or no, so
    // they stay in agreement by construction.
    let existing = deepest_existing(&prefix)?;
    (!writable(&existing)).then_some(existing)
}

/// The deepest directory under `prefix` that already exists, walking up from the
/// `node_modules` a `-g` install lands in. `None` when `prefix` itself is gone.
///
/// npm creates the levels below, so probing a missing `lib/node_modules` would
/// reject a perfectly good fresh prefix. The walk stops at `prefix` because
/// stepping above it reaches directories npm would never touch — accepting one
/// of those is how a nonexistent prefix passes for a usable one.
fn deepest_existing(prefix: &Path) -> Option<PathBuf> {
    package_root(prefix)
        .ancestors()
        .take_while(|dir| dir.starts_with(prefix))
        .find(|dir| dir.is_dir())
        .map(Path::to_path_buf)
}

/// Where a `-g` install of a tool this app needs should go, and whether that had
/// to be chosen rather than left to npm.
///
/// `install-deps.sh` already solves this for dsh itself — see `find_prefix`
/// there: it takes npm's configured global prefix when the user can write to it,
/// and otherwise falls back to a prefix of the app's own under the application
/// data directory, because installing as the user who will run it is the point
/// and asking for a password is not on the table.
///
/// Nothing was applying that reasoning to pnpm. `npm install -g pnpm` let npm
/// pick, so on a Mac with the nodejs.org pkg or a Linux box with a distribution
/// Node the install went at `/usr/local` or `/usr` and failed with `EACCES` —
/// while the dsh beside it had been carefully placed somewhere writable. Worse,
/// npm could succeed into a prefix that is not the one [`search_path`] looks in,
/// leaving a pnpm that exists and cannot be found.
///
/// So the prefix is chosen here, explicitly, and handed to npm as `--prefix`:
///
/// 1. The prefix the bootstrap script recorded, when it is writable. That is
///    where dsh is, so pnpm lands beside it and [`search_path`] finds it.
/// 2. The prefix the running dsh sits in, when that is writable — covers a dsh
///    the user installed themselves, with no marker to read.
/// 3. The app's own prefix under the data directory. Always writable, because
///    the app owns it.
///
/// `None` only when there is no application data directory to fall back to,
/// which is a machine this app cannot run on anyway.
pub fn tool_prefix(app: &AppHandle) -> Option<PathBuf> {
    let recorded = bootstrap(app).prefix;
    let installed = current(app).and_then(|install| install.prefix);

    if let Some(usable) = first_writable_prefix([recorded, installed]) {
        return Some(usable);
    }

    // Ours, and made if it is not there. This is the same directory the shell
    // script falls back to, so a machine that took that path keeps one prefix
    // rather than growing a second.
    let own = app_dir(app)?.join("npm");
    if let Err(error) = std::fs::create_dir_all(&own) {
        eprintln!(
            "dsh-desktop: could not create a prefix at {}: {error}",
            own.display()
        );
        return None;
    }
    Some(own)
}

/// The first candidate a `-g` install could actually write into. Split out from
/// [`tool_prefix`] so the choice can be tested without an `AppHandle`.
fn first_writable_prefix<C>(candidates: C) -> Option<PathBuf>
where
    C: IntoIterator<Item = Option<PathBuf>>,
{
    candidates
        .into_iter()
        .flatten()
        .find(|candidate| usable_prefix(candidate))
}

/// Whether a `-g` install aimed at `prefix` would land somewhere this process
/// can write.
///
/// The prefix itself has to exist. Walking up to *any* writable ancestor — which
/// is what an unguarded `ancestors()` does — accepts a prefix that is not there
/// at all because its parent happens to be writable, and npm would then create a
/// tree nothing else in this app looks at. Only the levels npm itself creates
/// (`lib/node_modules`, or `node_modules` on Windows) may be missing, so the
/// probe walks up from the package root and stops at the prefix.
fn usable_prefix(prefix: &Path) -> bool {
    deepest_existing(prefix).is_some_and(|dir| writable(&dir))
}

/// The `node_modules` an update lands in: under `lib` on the layout npm uses
/// everywhere but Windows, and directly under the prefix on that one. Answered
/// by looking rather than by `cfg`, because it is the layout [`prefix_of`]
/// matched that decides.
fn package_root(prefix: &Path) -> PathBuf {
    let lib = prefix.join("lib").join("node_modules");
    if lib.join(PACKAGE).is_dir() {
        lib
    } else {
        prefix.join("node_modules")
    }
}

/// The directory holding the `node_modules` a global install put dsh in.
///
/// On Windows npm puts the shim in the prefix and the package under the
/// `node_modules` beside it, so the shim's own directory is it. Everywhere else
/// the shim is a symlink in `<prefix>/bin` and the package is under
/// `<prefix>/lib/node_modules`, which is one level up and across.
///
/// Falling back to the shim's directory covers a `DSH_BIN` pointing at a tree
/// laid out some third way; the callers all treat a root with nothing under it
/// as nothing to do.
fn root_of(bin: &Path) -> PathBuf {
    let dir = bin.parent().unwrap_or(Path::new(".")).to_path_buf();

    #[cfg(not(windows))]
    if let Some(lib) = dir.parent().map(|prefix| prefix.join("lib")) {
        if lib.join("node_modules/@deepseek-ai/dsh").is_dir() {
            return lib;
        }
    }

    dir
}

/// The `version` field of the installed package's manifest — a file read rather
/// than a `dsh --version`, which costs a Node startup.
fn manifest_version(root: &Path) -> Option<Version> {
    package_version(&root.join("node_modules/@deepseek-ai/dsh"))
}

/// [`manifest_version`], given the package's own directory.
fn package_version(package: &Path) -> Option<Version> {
    let manifest = std::fs::read_to_string(package.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    Version::parse(manifest.get("version")?.as_str()?).ok()
}

/// Ask a dsh what version it is. The fallback for a `DSH_BIN` pointing at
/// something whose tree is laid out differently — a version manager's shim, a
/// checkout — where the manifest is not where npm would have put it.
fn version_of(bin: &OsStr) -> Option<Version> {
    let mut command = Command::new(bin);
    command.arg("--version").stdin(Stdio::null());
    unbundle(&mut command);

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    Version::parse(&printed(command, VERSION_TIMEOUT)?).ok()
}

/// Whether the Node this launch would run dsh with is new enough to be worth
/// starting, which is the question the marker cannot answer on its own.
///
/// A machine that installed dsh before this app asked anything has a marker
/// pointing at whatever Node the old `install` mode picked — the first one on
/// PATH, floor or no floor. [`current`] finds that dsh and reports it as
/// perfectly good, because all it asks is whether dsh answers `--version`, and
/// the app then boots a dsh whose native modules will not load. So the Node is
/// asked too, and a machine below the floor goes to the chooser instead.
///
/// `true` whenever the question cannot be answered: no Node found, one that will
/// not answer, a version that will not parse. Those are not grounds to put a
/// chooser in front of someone whose dsh may well be fine — the floor is here to
/// catch a Node that is *known* to be too old.
fn node_is_new_enough(app: &AppHandle) -> bool {
    // An explicit `DSH_BIN` is somebody running a checkout with a Node they
    // chose. [`current`] takes their word for the dsh; this takes it for the
    // Node.
    if std::env::var_os("DSH_BIN").is_some() {
        return true;
    }

    // Through [`look_up`], not the marker, so that the Node asked here is the
    // one [`current`] would run the dsh it found with. Preferring the marker
    // meant a launch that took its dsh from the user's PATH could be cleared by
    // a Node sitting somewhere else entirely.
    let Some(node) = look_up(app, NODE) else {
        return true;
    };

    match meets_floor(&node) {
        Some(false) => {
            eprintln!(
                "dsh-desktop: {} is below the Node {NODE_MINIMUM} dsh needs; asking",
                node.display()
            );
            false
        }
        // Answered yes, or did not answer at all. See the doc comment: the floor
        // is here to catch a Node that is *known* to be too old.
        _ => true,
    }
}

/// Whether `node` is at or above [`NODE_MINIMUM`]. `None` when it cannot be
/// asked — the binary will not run, will not answer in time, or prints something
/// that is not a version — which every caller reads as "not grounds to act".
pub(crate) fn meets_floor(node: &Path) -> Option<bool> {
    let mut command = Command::new(node);
    command.arg("--version").stdin(Stdio::null());
    unbundle(&mut command);

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let version = node_version(&printed(command, VERSION_TIMEOUT)?)?;
    let floor = Version::parse(NODE_MINIMUM).expect("a parseable floor");
    Some(version >= floor)
}

/// What `node --version` prints, as a version: `v24.19.0`, and the `-nightly…`
/// suffix a prerelease carries, which the scripts strip the same way.
fn node_version(printed: &str) -> Option<Version> {
    let text = printed.trim().trim_start_matches('v');
    let text = text.split('-').next()?;
    Version::parse(text).ok()
}

/// Whether this machine has to be asked about before anything can be started:
/// no dsh at all, or a dsh behind a Node below [`NODE_MINIMUM`].
///
/// [`gate`] is this plus the chooser. The autostart path in `main` asks it
/// directly, because it does not run the gate and must not reach a different
/// conclusion than it would have.
pub fn needs_setup(app: &AppHandle) -> bool {
    // First, because it settles whether there is a dsh to find, and the search
    // path decides its order once and keeps it.
    restore_interrupted(app);
    current(app).is_none() || !node_is_new_enough(app)
}

/// Put back the dsh an interrupted npm left set aside, if that is why there is
/// none.
///
/// npm replaces a global package by renaming the old one and its shims to
/// `.dsh-<hash>` and the like, unpacking the new one, and linking the shims
/// last. Killed in between — a quit during an update, a power cut — it never
/// renames them back, and the whole of a working dsh sits there under names
/// nothing looks for. Undoing the rename costs no download, so it is done
/// without asking. The update that was cut short is simply offered again.
///
/// Once per launch, and only when no dsh is found anywhere: a dsh elsewhere on
/// the PATH is the one to run, not this.
fn restore_interrupted(app: &AppHandle) {
    static ONCE: std::sync::Once = std::sync::Once::new();

    // `call_once` also holds a second caller until the first is done: the early
    // start and the boot both ask, from threads of their own.
    ONCE.call_once(|| {
        if std::env::var_os("DSH_BIN").is_some() {
            return;
        }
        // Not [`search_path`]: that fixes its order on the first call, by
        // whether the PATH has a dsh, which is what this may be about to change.
        let dirs: Vec<PathBuf> = bootstrap(app)
            .prefix
            .as_deref()
            .map(shim_dir)
            .into_iter()
            .chain(std::env::split_paths(&crate::login_env::path()))
            .collect();
        if dsh_on(&dirs) {
            return;
        }
        let Some(aside) = dirs.iter().find_map(|dir| set_aside(dir)) else {
            return;
        };
        // An npm still at work looks exactly the same on disk, and moving files
        // under it would break an install that was going to succeed.
        if npm_is_installing() {
            eprintln!("dsh-desktop: npm is still installing; leaving the dsh it set aside alone");
            return;
        }
        match aside.restore() {
            Ok(()) => eprintln!(
                "dsh-desktop: an install of dsh was interrupted; put back {}",
                aside.version
            ),
            Err(error) => {
                eprintln!("dsh-desktop: could not put back the dsh npm set aside: {error}")
            }
        }
    });
}

/// A whole dsh under the names npm retired it to; see [`restore_interrupted`].
struct SetAside {
    version: Version,
    /// The package: where it is, and where it belongs.
    package: (PathBuf, PathBuf),
    /// The shims, the same way, the one that gets run last.
    shims: Vec<(PathBuf, PathBuf)>,
}

/// The one entry of `dir` that npm would have renamed `name` to: a dot, the
/// name, and up to eight letters or digits of hash. `None` for two of them,
/// which leaves no telling which is the newer.
fn retired(dir: &Path, name: &str) -> Option<PathBuf> {
    let prefix = format!(".{name}-");
    let mut found = std::fs::read_dir(dir).ok()?.flatten().filter(|entry| {
        entry
            .file_name()
            .to_str()
            .and_then(|entry| entry.strip_prefix(&prefix))
            .is_some_and(|hash| {
                (1..=8).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_alphanumeric())
            })
    });
    let only = found.next()?;
    found.next().is_none().then(|| only.path())
}

/// What an interrupted npm set aside of the dsh whose shims belong in `dir`,
/// when all of it is there to put back.
fn set_aside(dir: &Path) -> Option<SetAside> {
    let (names, modules): (&[&str], PathBuf) = if cfg!(windows) {
        (&["dsh", "dsh.ps1", "dsh.cmd"], dir.join("node_modules"))
    } else {
        (&["dsh"], dir.parent()?.join("lib").join("node_modules"))
    };
    let runs = names.last()?;
    let shims: Vec<(PathBuf, PathBuf)> = names
        .iter()
        .filter_map(|name| Some((retired(dir, name)?, dir.join(name))))
        .collect();
    if !shims.iter().any(|(_, to)| to.ends_with(runs)) {
        return None;
    }

    let home = modules.join(PACKAGE);
    let from = retired(home.parent()?, "dsh")?;
    let version = package_version(&from)?;

    // Whatever is in its place has to be recognisably the *other* version. npm
    // falls back to moving file by file when Windows refuses the rename, and
    // killed in that, each side holds half of the same dsh: the version is then
    // the same on both, or gone from one.
    if std::fs::symlink_metadata(&home).is_ok_and(|found| !found.is_dir())
        || (home.exists() && package_version(&home).is_none_or(|new| new == version))
    {
        return None;
    }

    Some(SetAside {
        version,
        package: (from, home),
        shims,
    })
}

impl SetAside {
    fn restore(&self) -> std::io::Result<()> {
        let (from, home) = &self.package;
        // Not a name [`retired`] or npm would take for one of npm's own.
        let partial = home.with_file_name(".dsh-interrupted");
        let replaced = home.exists();
        if replaced {
            if partial.exists() {
                std::fs::remove_dir_all(&partial)?;
            }
            std::fs::rename(home, &partial)?;
        }
        if let Err(error) = std::fs::rename(from, home) {
            if replaced {
                let _ = std::fs::rename(&partial, home);
            }
            return Err(error);
        }
        for (from, to) in &self.shims {
            std::fs::rename(from, to)?;
        }

        // Tens of thousands of files, and nothing waits for them to go.
        if replaced {
            std::thread::spawn(move || {
                if let Err(error) = std::fs::remove_dir_all(&partial) {
                    eprintln!(
                        "dsh-desktop: could not remove {}: {error}",
                        partial.display()
                    );
                }
            });
        }
        Ok(())
    }
}

/// Whether some npm on this machine is installing globally right now. `true`
/// when the processes cannot be listed: this guards a rename that would break
/// one, so not knowing is a reason to stay away.
fn npm_is_installing() -> bool {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process -Filter \"Name='node.exe'\" -ErrorAction Stop | \
             ForEach-Object { $_.CommandLine }; 'listed'",
        ]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", "ps -axww -o args= && echo listed"]);
        command
    };
    command.stdin(Stdio::null());
    unbundle(&mut command);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    match printed(command, VERSION_TIMEOUT) {
        Some(listed) if listed.trim_end().ends_with("listed") => {
            listed.lines().any(installs_globally)
        }
        _ => true,
    }
}

/// Whether a command line is an npm that may be replacing a global package.
///
/// Two shapes: the arguments as typed, which is what Windows shows, and the
/// title npm gives itself elsewhere, which is `npm install <packages>` with
/// every flag left out — so there a plain `npm install` counts too.
fn installs_globally(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    if !line.contains("npm") {
        return false;
    }
    let titled = words.first() == Some(&"npm")
        && words.get(1).is_some_and(|verb| {
            ["install", "i", "add", "update", "up", "upgrade", "uninstall"].contains(verb)
        });
    titled
        || words.iter().any(|word| {
            ["-g", "--global", "--location=global"].contains(&word.trim_matches('"'))
                || word.trim_matches('"').starts_with(PACKAGE)
        })
}

/// What the loading page is told while the checks and the install they can lead
/// to are running: a line of status text, and a percentage — negative to put
/// the progress bar away.
pub type Report<'a> = dyn Fn(&str, f64) + 'a;

/// Settle which dsh this launch runs, before one is started.
///
/// Returns `true` to go ahead and boot, which is every outcome except a user who
/// quit — at the chooser, or while an install it started was still running.
///
/// Nothing to run, or a dsh behind a Node too old to run it, goes to the
/// chooser: rather than install one unasked — which on a machine that already
/// had a Node, just not the one this app would have picked, could put a second
/// beside it — [`setup::present`] lists every Node on the machine and lets the
/// user choose. The second half matters as much as the first: without it the
/// chooser only ever reaches machines with no dsh at all, and never the ones an
/// older version of this app installed a dsh onto beside a Node nobody checked.
///
/// The update check is not here any more; see [`check_in_background`]. It is an
/// `npm view` — about ten seconds of npm starting up, and up to
/// [`CHECK_TIMEOUT`] of network — and it used to be that long on the loading
/// page before dsh was even allowed to start, every time the six hours were up.
/// A working dsh is on disk either way, so it runs first and the question comes
/// after.
///
/// The chooser blocks, so this must run off the main thread.
pub fn gate(app: &AppHandle, report: &Report) -> bool {
    !needs_setup(app) || crate::setup::present(app, report)
}

/// Look for a newer dsh while the one on disk is already serving the window.
///
/// Answers with the prefix to install into once the user has agreed, for the
/// caller to hand to [`update`] with dsh stopped — the same hand-off as
/// [`requested`], and for the same reason: replacing the tree under a live
/// server is worse than stopping it first.
///
/// Silent unless there is something to say. A check that fails or times out
/// says nothing and is not recorded, so the next launch tries again; a version
/// the user skipped is not offered again; and the registry is asked at most once
/// per [`CHECK_INTERVAL`].
///
/// Blocking — npm, then possibly a dialog — so run it off the main thread, and
/// not while holding the boot's busy guard: nothing about a check that is only
/// waiting on the network should turn away a menu click.
pub fn check_in_background(app: &AppHandle) -> Option<(PathBuf, Version)> {
    if checked_recently(app) {
        return None;
    }

    let installed = current(app)?;

    let Some(latest) = latest(app) else {
        eprintln!(
            "dsh-desktop: could not ask for the latest dsh; staying on the installed {}",
            installed.version
        );
        return None;
    };
    mark_checked(app);

    if latest <= installed.version || skipped(app).is_some_and(|skipped| skipped == latest) {
        return None;
    }

    // Nothing here can aim an install at that tree, so telling the user is the
    // whole of it — and recording it as skipped is what keeps that to once per
    // release rather than every time the six hours are up.
    let Some(prefix) = updatable(&installed).map(Path::to_path_buf) else {
        tell(app, &installed.version, &latest);
        skip(app, &latest);
        return None;
    };

    // Only a real "no" is written down. With dsh serving, this question shares
    // the one dialog slot with the app updater and the menu's own "update dsh",
    // and one of those replacing it — or the page under it navigating away
    // until the answer times out — is a question nobody answered. Recording
    // that as skipped would mean this version is never offered again.
    match ask(app, &installed.version, &latest) {
        Some(true) => {}
        Some(false) => {
            skip(app, &latest);
            return None;
        }
        None => return None,
    }

    Some((prefix, installed.version))
}

/// What the window shows while this is waiting on npm, and `""` when the wait is
/// over. See [`crate::controls::busy`] — the caller owns the window, this only
/// knows when there is something to wait for.
pub type Saying<'a> = dyn Fn(&str) + 'a;

/// A dsh update the user asked for from the menu, rather than one a launch
/// happened to find. Answers with the prefix to install into once they have
/// agreed to it, for the caller to hand to [`update`] with dsh stopped.
///
/// Every outcome is reported, including "nothing to do": a menu item that does
/// nothing visible looks broken. A version turned down earlier is offered again
/// — the whole point of this is being asked.
pub fn requested(app: &AppHandle, saying: &Saying) -> Option<(PathBuf, Version)> {
    // `latest` is a `npm view`, which is the network and up to CHECK_TIMEOUT of
    // it. Everything after it is instant, so the line comes down here rather
    // than in front of each of the dialogs below.
    saying(t!("正在检查 dsh 更新…", "Checking for a dsh update…"));
    let found = current(app).map(|installed| {
        let latest = latest(app);
        (installed, latest)
    });
    saying("");

    let Some((installed, latest)) = found else {
        // Nothing installs itself any more — a restart only brings the chooser
        // back — so the way out is the chooser, one click from here.
        let answering = app.clone();
        crate::dialog::ask(
            app,
            crate::dialog::Ask {
                title: t!("找不到 dsh", "No dsh found").to_string(),
                body: t!(
                    "这台机器上还没有能用的 dsh。在「运行环境」里可以一键装好。",
                    "There is no working dsh on this machine. The runtime panel can set one up in one click."
                )
                .to_string(),
                choices: vec![
                    crate::dialog::Choice::new("cancel", t!("取消", "Cancel")),
                    crate::dialog::Choice::primary(
                        "runtime",
                        t!("打开运行环境", "Open the runtime panel"),
                    ),
                ],
                answered: Box::new(move |_, id| {
                    if id == "runtime" {
                        crate::open_runtime(&answering);
                    }
                }),
            },
        );
        return None;
    };

    let Some(latest) = latest else {
        note(
            app,
            t!("检查 dsh 更新失败", "Could not check for a dsh update"),
            t!(
                "无法查询 dsh 的最新版本，通常是网络或代理的问题。",
                "The latest dsh version could not be looked up, which is usually the network or a proxy."
            ),
        );
        return None;
    };
    mark_checked(app);

    if latest <= installed.version {
        note(
            app,
            t!("dsh 已是最新版本", "dsh is up to date"),
            &t!(
                "当前的 dsh {} 已经是最新的。",
                "The installed dsh {} is the latest there is.",
                installed.version
            ),
        );
        return None;
    }

    let Some(prefix) = updatable(&installed).map(Path::to_path_buf) else {
        tell(app, &installed.version, &latest);
        return None;
    };

    if !confirm(app, &installed.version, &latest) {
        return None;
    }

    Some((prefix, installed.version))
}

/// How an [`update`] ended.
///
/// The three outcomes were one `bool` — `false` for "the app is quitting" and
/// `true` for everything else, success and failure alike. That was enough for
/// [`gate`], which only ever asks whether to carry on booting, and wrong for
/// `open_channel` in `main.rs`, which has a preference to write down and must
/// not write it down for an install that did not happen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Updated {
    /// npm replaced the tree. The dsh in `prefix` is now the channel's.
    Done,
    /// Nothing was replaced. When npm ran, it failed and the user has been
    /// told; the dsh on disk is the one that was already there, which is still
    /// a working dsh, so the caller goes on to run it.
    Failed,
    /// Cut short because the app is quitting and took npm down with it. Nothing
    /// to report, and by now nowhere left to report it.
    Quit,
}

/// Replace the dsh in `prefix` with whatever the channel in use points at,
/// reporting progress onto the loading page.
///
/// Which release that is, this does not decide: [`run`] puts `-Channel` on the
/// command and the script resolves the tag behind it. Usually the newest there
/// is, and on a channel switch deliberately not — switching back to the release
/// candidates from an alpha that is ahead of them installs an older dsh, which
/// is the whole of what going back means.
///
/// The prefix is passed to the script rather than left to the npm it runs with:
/// a dsh the user installed themselves lives in their own global prefix, and an
/// npm of ours would default to a different one and install a second copy there.
pub fn update(app: &AppHandle, prefix: &Path, installed: &Version, report: &Report) -> Updated {
    let args = [
        OsStr::new("-Mode"),
        OsStr::new("update"),
        OsStr::new("-Prefix"),
        prefix.as_os_str(),
    ];

    match run(app, &args, report) {
        Ok(true) => {
            report("", -1.0);
            Updated::Done
        }
        Ok(false) => Updated::Quit,
        Err(error) => {
            eprintln!("dsh-desktop: updating dsh failed: {error}");
            report("", -1.0);
            failed(
                app,
                t!("dsh 更新失败", "Updating dsh failed"),
                &t!(
                    "更新 dsh 时出错，将继续使用当前的 {}。\n\n{}",
                    "Something went wrong updating dsh; the installed {} stays in use.\n\n{}",
                    installed,
                    error
                ),
                &error,
            );
            Updated::Failed
        }
    }
}

/// Run the bootstrap script with `args`, mirroring its progress onto the
/// loading page. `Ok(false)` means the app quit while it was still working.
///
/// The script emits `::status <text>` and `::progress <percent>` lines for
/// this, and everything else it prints is npm's own log, which goes to stderr
/// for whoever is watching the app from a console.
pub(crate) fn run(app: &AppHandle, args: &[&OsStr], report: &Report) -> Result<bool, String> {
    let script = script(app).ok_or_else(|| {
        t!("找不到安装脚本 {}", "the install script {} is missing", SCRIPT)
    })?;

    // Whether this run is going to reach a registry at all -- see `FETCHES`.
    // The chooser's `list` and `switch` install nothing, so neither the question
    // below nor the channel beside it means anything to them.
    let fetching =
        mode_of(args).is_some_and(|mode| FETCHES.iter().any(|fetches| OsStr::new(fetches) == mode));

    // Before the spawn and not inside it: this can put a dialog up, and the
    // question is about the install that is being started here.
    let source = fetching.then(|| registry_source(app)).flatten();

    let mut command = interpreter(&script);
    command
        .args(args)
        // Turns the plain log into `::` lines and switches stdout to UTF-8,
        // which is what the reader below expects.
        .arg("-Progress")
        // The language the loading page is in, so what the script says onto it
        // is too. The scripts default to Chinese, which is what the uninstaller
        // and a run by hand have always had.
        .arg("-Lang")
        .arg(crate::i18n::tag())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // Kept now, for the log: a PowerShell exception or a shell error lands
        // here and nowhere else.
        .stderr(Stdio::piped());

    if let Some(source) = source {
        command.arg("-Registry").arg(source.as_str());
    }

    // Which release line the install takes. Passed on every fetching mode
    // rather than only on a switch, so that a user on alpha stays on it through
    // an ordinary update and a fresh `install-dsh` — the script defaults to rc,
    // and a missing flag here would quietly move them back.
    if fetching {
        let channel = crate::settings::dsh_channel(app);
        command.arg("-Channel").arg(channel.as_str());
        // And which of the rc line's two tags, when it is not the one the
        // scripts take on their own. Only ever added, so a run by hand or from
        // the installer hooks keeps installing `latest`.
        if channel == Channel::Rc {
            let tag = rc_tag(app);
            if tag != Channel::Rc.tag() {
                command.arg("-RcTag").arg(tag);
            }
        }
    }

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    // npm is a tree of its own, and this one runs for minutes.
    #[cfg(unix)]
    crate::server::group_leader(&mut command);

    // Claimed before the spawn, so that two callers cannot both end up in the
    // slot below with one of the children left unowned. `main` keeps them from
    // reaching this at once at all; this is the backstop that makes the slot's
    // invariant true rather than merely likely.
    let mut running = RUNNING.lock().unwrap();
    if running.is_some() {
        return Err(t!(
            "已经有一个 dsh 安装或更新在进行中",
            "a dsh install or update is already running"
        )
        .to_string());
    }

    let mut child = crate::server::tethered(command).map_err(|error| error.to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or(t!("无法读取脚本输出", "the script's output cannot be read"))?;

    // Everything the script says, both streams, for the failure dialog to hand
    // over. Without it a failed install on someone else's machine is one
    // sentence and nothing behind it.
    let log = Arc::new(Mutex::new(open_log(app, args)));
    if let Some(stderr) = child.stderr.take() {
        let log = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                logged(&log, &format!("[stderr] {line}"));
            }
        });
    }

    #[cfg(windows)]
    let job = crate::server::Job::hold(&child);

    *running = Some(Running {
        child,
        #[cfg(windows)]
        _job: job,
    });
    drop(running);

    // Read on this thread, so that the reporter does not have to be `Send` — it
    // writes to the window, which the caller owns.
    //
    // The two kinds of line are independent: a status without a percentage must
    // not disturb the bar, so the last one seen is repeated rather than made up.
    let mut failure = None;
    let mut percent = -1.0;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        logged(&log, &line);
        if let Some(text) = line.strip_prefix("::status ") {
            report(text, percent);
        } else if let Some(reported) = line.strip_prefix("::progress ") {
            if let Ok(reported) = reported.trim().parse() {
                percent = reported;
                report("", percent);
            }
        } else if let Some(text) = line.strip_prefix("::error ") {
            failure = Some(text.to_string());
        } else {
            crate::server::echo("bootstrap", &line);
        }
    }

    // The pipe closed, so the script is finished or a syscall away from it.
    let status = loop {
        let mut running = RUNNING.lock().unwrap();
        // Taken by `stop`: the app is on its way out.
        let Some(active) = running.as_mut() else {
            return Ok(false);
        };

        let finished = match active.child.try_wait() {
            Ok(Some(status)) => Some(Ok(status)),
            Ok(None) => None,
            Err(error) => Some(Err(error.to_string())),
        };
        if let Some(result) = finished {
            *running = None;
            break result?;
        }

        drop(running);
        std::thread::sleep(POLL);
    };

    if status.success() {
        Ok(true)
    } else {
        let failure = failure
            .unwrap_or_else(|| t!("脚本退出码 {}", "the script exited with {}", status));
        logged(&log, &format!("-- failed: {failure}"));
        Err(match hint(&failure, cfg!(windows)) {
            Some(hint) => format!("{failure}\n\n{hint}"),
            None => failure,
        })
    }
}

/// Where the last bootstrap run's whole output is kept: one file, replaced by
/// the next run, because the run that matters is always the one that just
/// failed.
pub fn log_path(app: &AppHandle) -> Option<PathBuf> {
    Some(app_dir(app)?.join("logs").join("bootstrap.log"))
}

/// Start the log for one run, with what a bug report asks first. `None` is a
/// log that could not be written, which costs the report and nothing else.
fn open_log(app: &AppHandle, args: &[&OsStr]) -> Option<std::fs::File> {
    let path = log_path(app)?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mut file = std::fs::File::create(&path).ok()?;

    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let _ = writeln!(file, "{}", about(app));
    let _ = writeln!(file, "{SCRIPT} {}", args.join(" "));
    Some(file)
}

fn logged(log: &Mutex<Option<std::fs::File>>, line: &str) {
    if let Ok(mut log) = log.lock() {
        if let Some(file) = log.as_mut() {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// The app, its version and the platform, as one line.
fn about(app: &AppHandle) -> String {
    format!(
        "dsh desktop {} · {} {}",
        app.package_info().version,
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// What to paste into an issue or the QQ group when an install failed: the
/// app and platform, the message the user saw, and the end of the log.
pub fn diagnostics(app: &AppHandle, message: &str) -> String {
    let log = log_path(app).and_then(|path| std::fs::read_to_string(path).ok());
    report_text(&about(app), message, log.as_deref())
}

/// The assembling half of [`diagnostics`], without the app a test cannot build.
fn report_text(about: &str, message: &str, log: Option<&str>) -> String {
    /// Enough for npm's error block and the lines that led to it, and short
    /// enough to paste into a chat.
    const TAIL: usize = 60;

    let mut text = format!("{about}\n\n{message}\n");
    if let Some(log) = log {
        let lines: Vec<&str> = log.lines().collect();
        let tail = &lines[lines.len().saturating_sub(TAIL)..];
        text.push_str("\n--- bootstrap.log ---\n");
        text.push_str(&tail.join("\n"));
    }
    text
}

/// A failed install, said with a way to hand it on: the log opened in the file
/// manager, and the diagnostics copied for a chat or an issue.
pub fn failed(app: &AppHandle, title: &str, body: &str, message: &str) {
    let answering = app.clone();
    crate::dialog::ask(
        app,
        crate::dialog::Ask {
            title: title.to_string(),
            body: body.to_string(),
            choices: vec![
                crate::dialog::Choice::new("logs", t!("打开日志", "Open the log")),
                crate::dialog::Choice::copy(
                    "copy",
                    t!("复制诊断信息", "Copy diagnostics"),
                    diagnostics(app, message),
                ),
                crate::dialog::Choice::primary("ok", t!("知道了", "OK")),
            ],
            answered: Box::new(move |_, id| {
                if id == "logs" {
                    open_logs(&answering);
                }
            }),
        },
    );
}

/// Show the log directory in the file manager.
pub fn open_logs(app: &AppHandle) {
    use tauri_plugin_opener::OpenerExt;

    let Some(dir) = log_path(app).and_then(|path| path.parent().map(Path::to_path_buf)) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    if let Err(error) = app.opener().open_path(dir.to_string_lossy(), None::<&str>) {
        eprintln!("dsh-desktop: could not open the log directory: {error}");
    }
}

/// What to try next, for the npm failures a first install actually meets.
///
/// Read off the code npm printed, which the scripts carry into the message.
/// `None` for everything else: the message already says what npm said, and a
/// guess added to it is the kind of wrong that sends someone into their proxy
/// settings for an afternoon.
///
/// `windows` for the locks only it has: a directory a running process sits in
/// cannot be renamed there, and `dsh-cua-windows` is what sits in it.
fn hint(message: &str, windows: bool) -> Option<&'static str> {
    let has = |codes: &[&str]| codes.iter().any(|code| message.contains(code));

    if has(&["ENOSPC"]) {
        Some(t!(
            "磁盘空间不足。清理出至少 1 GB 空间后再试。",
            "The disk is full. Free up at least 1 GB and try again."
        ))
    } else if has(&["connect EACCES", "connect EPERM"]) {
        // Ahead of the same codes about files, which these are not.
        Some(t!(
            "连接被拦截了，通常是防火墙或安全软件。允许 Node 和本应用联网，或换一个网络后再试。",
            "The connection was blocked, usually by a firewall or security software. Allow Node and this app through, or try another network."
        ))
    } else if windows && has(&["EBUSY", "dsh-cua-windows.exe("]) {
        // The second is the script having found who holds the tree, which
        // settles what an EPERM or an EACCES leaves open.
        Some(t!(
            "通常是还有一个 dsh 在运行，包括另一个终端里的 dsh web，以及它拉起、占着安装目录的 dsh-cua-windows。完全退出它们再试；都关了还不行，可能是杀毒软件正在扫描，过一会儿再试。",
            "A dsh is usually still running, including a dsh web in another terminal and the dsh-cua-windows helper it keeps in the install directory. Quit them all and try again; if that does not help, antivirus may be scanning the files, so try again a little later."
        ))
    } else if windows && has(&["EPERM"]) {
        Some(t!(
            "可能是文件被占用，也可能是没有写入权限。先完全退出其他正在运行的 dsh（包括终端里的 dsh web）再试；如果 npm 的全局目录在 Program Files 这类只有管理员能写的地方，换成「安装新的 Node」，它装在应用自己的目录里。",
            "Either a file is in use or there is no permission to write. First quit any other dsh that is running, including a dsh web in a terminal, and try again; if npm's global directory is somewhere only administrators can write, such as Program Files, use \"Install a fresh Node\" instead, which goes into the app's own directory."
        ))
    } else if has(&["EPERM", "EBUSY"]) {
        Some(t!(
            "文件被占用或被拦截。常见原因是杀毒软件正在扫描刚下载的文件，或者还有一个 dsh / node 在运行。关掉它们，或暂时放行本应用后再试。",
            "A file was locked or blocked, usually by antivirus scanning what was just downloaded, or by a dsh or node still running. Close them, or let this app through, and try again."
        ))
    } else if has(&["EACCES"]) {
        Some(t!(
            "没有写入权限：npm 的全局目录只有管理员能写。换成「安装新的 Node」，它会装在应用自己的目录里，不需要管理员权限。",
            "No permission to write: npm's global directory needs administrator rights. Use \"Install a fresh Node\" instead, which goes into the app's own directory and needs none."
        ))
    } else if has(&[
        "SELF_SIGNED_CERT_IN_CHAIN",
        "UNABLE_TO_GET_ISSUER_CERT",
        "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
        "CERT_HAS_EXPIRED",
    ]) {
        Some(t!(
            "证书校验失败，通常是公司网络或代理/抓包软件替换了证书。换一个网络，或关掉代理软件后再试。",
            "A certificate check failed, usually because a company network or a proxy tool is replacing certificates. Try another network, or turn the proxy off."
        ))
    } else if has(&[
        "ETIMEDOUT",
        "ESOCKETTIMEDOUT",
        "ECONNRESET",
        "ECONNREFUSED",
        "ENOTFOUND",
        "EAI_AGAIN",
    ]) {
        Some(t!(
            "网络连接失败。检查网络是否正常；开着代理或 VPN 的话，试试关掉或换个节点再试。",
            "The network connection failed. Check you are online; if a proxy or VPN is on, try turning it off or switching servers."
        ))
    } else if has(&["EINTEGRITY"]) {
        Some(t!(
            "下载的文件校验失败，多半是镜像的缓存坏了。稍后再试，或在菜单的「安装源…」里换一个源。",
            "A download failed its checksum, most likely a mirror's stale cache. Try again later, or pick another source under \"Install source…\"."
        ))
    } else {
        None
    }
}

/// Set by a "quit" answer to [`confirm_exit`], so the `app.exit` it triggers is
/// not asked again. Cleared by [`forget_leaving`] when a later question in the
/// same quit is answered "stay", or every later quit would skip this one.
static LEAVING: AtomicBool = AtomicBool::new(false);

/// See [`LEAVING`] and [`crate::quit_declined`].
pub fn forget_leaving() {
    LEAVING.store(false, Ordering::Relaxed);
}

/// Ask before a quit that would cut a running install or update short, and
/// answer whether the quit has been held for that. The `remote::confirm_exit`
/// of installs.
///
/// npm replaces a global package in place: the old dsh is taken apart, and its
/// `dsh.cmd` removed, before the new one is finished. Killed in between, it
/// leaves neither, and no rollback — the machine has no dsh until something
/// installs one again. That happened to an update to 0.2.1-rc.2 whose progress
/// bar sat at the end for minutes and was taken for hung.
pub fn confirm_exit(app: &AppHandle, code: Option<i32>) -> bool {
    if LEAVING.load(Ordering::Relaxed) || RUNNING.lock().unwrap().is_none() {
        return false;
    }

    // Parked in the tray, the window would draw a question nobody sees.
    crate::reveal(app);

    let app_for_answer = app.clone();
    crate::dialog::ask(
        app,
        crate::dialog::Ask {
            title: t!("dsh 正在安装", "dsh is being installed").to_string(),
            body: t!(
                "现在退出会中断 npm，已经装了一半的 dsh 会无法使用，要重新安装才能恢复。安装可能要几分钟，建议等它完成。",
                "Quitting now stops npm part way, which leaves dsh unusable until it is \
                 installed again. The install can take a few minutes; it is best to let it finish."
            )
            .to_string(),
            choices: vec![
                crate::dialog::Choice::new("quit", t!("仍然退出", "Quit anyway")),
                crate::dialog::Choice::primary("stay", t!("等待完成", "Wait for it")),
            ],
            answered: Box::new(move |_app, id| {
                if id == "quit" {
                    LEAVING.store(true, Ordering::Relaxed);
                    if code == Some(tauri::RESTART_EXIT_CODE) {
                        app_for_answer.request_restart();
                    } else {
                        app_for_answer.exit(code.unwrap_or(0));
                    }
                } else {
                    crate::quit_declined();
                }
            }),
        },
    )
}

/// Kill a bootstrap that is still running. Called on the way out, once
/// [`confirm_exit`] has let the quit through: left alone it would keep
/// unpacking into a directory this process no longer owns.
pub fn stop() {
    if let Some(mut running) = RUNNING.lock().unwrap().take() {
        crate::server::kill_tree(&mut running.child);
    }
}

/// What each of dsh's release lines currently points at.
///
/// Both in one answer because the two are only ever interesting together: the
/// update check needs the one the user is on, and the channel dialog needs both
/// to decide whether alpha may be chosen at all. One `npm view` also means one
/// trip to a registry that may be slow, rather than two.
pub struct Tags {
    /// The release-candidate line: npm's `latest`, or `next` when that is
    /// ahead of it. See [`NEXT`].
    pub rc: Version,
    /// Which of the two tags [`Tags::rc`] was read from, for the install that
    /// has to fetch the same thing the check found.
    pub rc_tag: &'static str,
    /// npm's `alpha`, when the package has one. A package that has never
    /// published an alpha has no such tag, and that is not an error.
    pub alpha: Option<Version>,
}

impl Tags {
    /// Whether alpha may be switched to.
    ///
    /// Only when it is genuinely ahead. An `alpha` tag that has fallen behind
    /// the release candidates is one nobody should be moved onto: it is older
    /// code, and taking it would mean installing a *downgrade* and then sitting
    /// on a line that is not going anywhere. Equal counts as not ahead — the
    /// same code under two names is not a reason to move a user's sessions into
    /// a second home.
    ///
    /// This gates the choice, not the staying. A user already on alpha whom the
    /// release candidates have since overtaken keeps tracking alpha, and the
    /// dialog is where they are told rc has gone past and offered the way back.
    pub fn alpha_is_ahead(&self) -> bool {
        self.alpha.as_ref().is_some_and(|alpha| *alpha > self.rc)
    }

    /// What the channel in use resolves to.
    ///
    /// A channel whose tag the registry does not have falls back to rc, which
    /// is the only other thing there is to compare against. That answer never
    /// causes a downgrade on its own: every caller goes on to check it against
    /// what is installed, and anything ahead of it fails that check.
    pub fn on(&self, channel: Channel) -> Version {
        match channel {
            Channel::Rc => self.rc.clone(),
            Channel::Alpha => self.alpha.clone().unwrap_or_else(|| self.rc.clone()),
        }
    }
}

/// The dist-tag the release candidates of a new version go out under before
/// `latest` is moved onto them. 0.2.1-rc.1 was the first: published as `next`
/// while `latest` stayed on 0.2.0-rc.2, so an rc line that read only `latest`
/// never saw it. Read alongside `latest` and taken only when it is ahead, so a
/// `next` left behind once upstream moves `latest` past it loses the comparison.
const NEXT: &str = "next";

/// The tag the last answer from [`tags`] resolved the rc line to, so the
/// install that follows a check fetches what the check found without asking
/// the registry a second time. See [`rc_tag`].
static RC_TAG: Mutex<Option<&'static str>> = Mutex::new(None);

/// The npm tag the rc line installs from: the one the last check resolved, or
/// a fresh check when there has been none this session, and `latest` when the
/// registry cannot be asked — what the scripts take with no `-RcTag` at all.
fn rc_tag(app: &AppHandle) -> &'static str {
    if let Some(tag) = *RC_TAG.lock().unwrap() {
        return tag;
    }
    tags(app).map_or(Channel::Rc.tag(), |tags| tags.rc_tag)
}

/// The npm tag the channel in use installs from.
fn channel_tag(app: &AppHandle) -> &'static str {
    match crate::settings::dsh_channel(app) {
        Channel::Rc => rc_tag(app),
        channel => channel.tag(),
    }
}

/// `npm view` rather than a request of our own: it reads the user's `.npmrc`,
/// so a private registry or a corporate proxy keeps working.
///
/// Given [`CHECK_TIMEOUT`] to answer, because this one is on the path to the
/// window. npm has no timeout of its own worth the name — behind a proxy that
/// black-holes the connection it will sit there for minutes.
///
/// `dist-tags --json` rather than `version`, which is the same request with the
/// rest of the answer thrown away. A registry that answers with something this
/// cannot read — a mirror serving an error page, a proxy serving a login form —
/// is a registry that could not be asked, and reads as `None` the same way a
/// timeout does.
///
/// Raced against npmmirror unless the user said to keep their own registry.
/// The install that put dsh here measured its sources and may well have taken
/// the mirror, but nothing on this side knows that: without the race a machine
/// that cannot reach registry.npmjs.org sat on "Checking for a dsh update…" for
/// the whole of [`CHECK_TIMEOUT`] on every launch and was never offered one.
/// Whichever answers first is taken, so the race costs no wait.
pub fn tags(app: &AppHandle) -> Option<Tags> {
    let view = |registry: Option<String>| {
        let mut npm = npm(app)?;
        npm.args(["view", PACKAGE, "dist-tags", "--json"]);
        if let Some(registry) = registry {
            npm.arg(format!("--registry={registry}"));
        }
        Some(npm)
    };

    let mut asks = vec![view(None)?];
    if crate::settings::registry(app) != Some(RegistrySource::Own) {
        asks.extend(view(Some(format!("https://{}/", PUBLIC_MIRRORS[0]))));
    }

    let count = asks.len();
    let (send, receive) = std::sync::mpsc::channel();
    for ask in asks {
        let send = send.clone();
        std::thread::spawn(move || {
            let _ = send.send(printed(ask, CHECK_TIMEOUT).and_then(|text| read_tags(&text)));
        });
    }
    let tags = receive.iter().take(count).flatten().next()?;
    *RC_TAG.lock().unwrap() = Some(tags.rc_tag);
    Some(tags)
}

/// The parsing half of [`tags`], without the npm a test cannot run.
fn read_tags(printed: &str) -> Option<Tags> {
    let document: serde_json::Value = serde_json::from_str(printed).ok()?;
    let tag = |name: &str| {
        document
            .get(name)
            .and_then(serde_json::Value::as_str)
            .and_then(|text| Version::parse(text).ok())
    };

    // No `latest` is a package this app cannot install at all, so there is
    // nothing to answer with.
    let latest = tag(Channel::Rc.tag())?;
    let (rc, rc_tag) = match tag(NEXT) {
        Some(next) if next > latest => (next, NEXT),
        _ => (latest, Channel::Rc.tag()),
    };

    Some(Tags {
        rc,
        rc_tag,
        alpha: tag(Channel::Alpha.tag()),
    })
}

/// What the channel in use currently points at, for the two update paths.
fn latest(app: &AppHandle) -> Option<Version> {
    Some(tags(app)?.on(crate::settings::dsh_channel(app)))
}

/// npm, run through Node rather than its shell shim, so there is no console
/// window and no dependency on how the machine resolves `npm`.
///
/// The pair the bootstrap script recorded comes first: on a machine where it
/// installed a Node of its own, that Node is the one whose global prefix holds
/// the dsh being asked about.
pub fn npm(app: &AppHandle) -> Option<Command> {
    let state = bootstrap(app);
    let (node, cli) = match (state.node, state.npm) {
        (Some(node), Some(cli)) if node.is_file() && cli.is_file() => (node, cli),
        _ => {
            // Beside the binary on Windows, and one level up under `lib`
            // everywhere else — the same two layouts `root_of` covers.
            //
            // `executable` rather than bare presence: `look_up` deliberately
            // reports a dangling shim so it can be named, and a Node that cannot
            // run is no use to the caller, which is about to spawn it. Bailing
            // here turns it into "no npm to install pnpm with" rather than a
            // spawn failure from inside the install.
            let node = look_up(app, NODE).filter(|node| executable(node))?;
            let dir = node.parent()?;
            let cli = [
                dir.join("node_modules/npm/bin/npm-cli.js"),
                dir.parent()
                    .unwrap_or(dir)
                    .join("lib/node_modules/npm/bin/npm-cli.js"),
            ]
            .into_iter()
            .find(|candidate| candidate.is_file())?;
            (node, cli)
        }
    };

    let mut command = Command::new(&node);
    command.arg(cli).stdin(Stdio::null());

    // npm runs a dependency's install script through the shell, and the ones
    // that build something spell it `node …` — resolved off the child's PATH,
    // not from the Node running npm. This process's own PATH is whatever the
    // app was launched with, which on a GUI launch is neither a version
    // manager's nor, of course, the Node the bootstrap script unpacked: on
    // macOS a `.app` started from Finder gets launchd's minimal PATH and never
    // the user's shell. So `npm install -g pnpm` reaches pnpm's `node
    // install.js` preinstall and dies with `sh: node: command not found`,
    // exit 127 — issue #11.
    //
    // Both installer scripts already do this for their own `npm install -g`
    // (`install-deps.sh` and `install-deps.ps1`); this is the same fix for the
    // npm this module spawns. The chosen Node's own directory goes in front
    // rather than merely somewhere on the list, so the install script runs the
    // Node npm itself is running and not one that happens to be earlier on the
    // inherited PATH.
    if let Ok(path) = std::env::join_paths(node_first(&node, search_path(app))) {
        command.env("PATH", path);
    }
    unbundle(&mut command);

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    Some(command)
}

/// `rest` with the directory holding `node` in front of it.
///
/// Split out so that the ordering — the whole point of it — is testable
/// without a running app. A `node` with no parent is not a path any of the
/// callers can produce; it leaves the list as it was rather than inventing an
/// entry.
fn node_first(node: &Path, rest: Vec<PathBuf>) -> Vec<PathBuf> {
    node.parent()
        .map(Path::to_path_buf)
        .into_iter()
        .chain(rest)
        .collect()
}

/// Run `command` and take the single line it prints, giving it `timeout` to do
/// so. `None` if it would not start, failed, or was still going when the time
/// ran out — every caller is asking a question it can do without an answer to.
///
/// One short line is the whole contract, but [`version_of`] runs whatever
/// `DSH_BIN` names. So the pipe is drained on a thread of its own rather than
/// after the wait below — a child that fills it would block on the write while
/// this blocked on the exit, and nothing but the deadline would break the tie.
pub(crate) fn printed(mut command: Command, timeout: Duration) -> Option<String> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let (send, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut printed = Vec::new();
        let _ = stdout.read_to_end(&mut printed);
        let _ = send.send(printed);
    });

    // Waited on the pipe rather than polled on the process: the pipe closes
    // with the process, so the read ending is the answer arriving — where a
    // poll made every `--version` take a whole tick however fast it printed.
    // The early returns leave the reader running, which costs nothing: they
    // all end with a process that is gone or killed.
    let deadline = Instant::now() + timeout;
    let Ok(printed) = read.recv_timeout(timeout) else {
        crate::server::kill_tree(&mut child);
        return None;
    };

    // Closed is not quite exited, so the status is still waited for — briefly,
    // and against the same deadline, for a child that shut its stdout and
    // carried on.
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                crate::server::kill_tree(&mut child);
                return None;
            }
            Err(_) => return None,
        }
    }

    Some(String::from_utf8_lossy(&printed).trim().to_string())
}

/// npm's own registry, and what an unset one resolves to. Written here as well
/// as in both installer scripts because all three have to agree on which
/// address means "no opinion"; see [`configured_registry`].
const PUBLIC_REGISTRY: &str = "https://registry.npmjs.org";

/// The registry npm is configured to, when it is one of the user's own.
///
/// `None` covers every way of having no opinion: unset, npm's literal
/// `undefined`, and the public registry itself. Those are the machines where
/// there is nothing to choose between, and so nothing to ask.
///
/// The last line rather than the whole output, the way both scripts read it:
/// an `.npmrc` problem makes npm print a warning first and the value last.
pub fn configured_registry(app: &AppHandle) -> Option<String> {
    let mut npm = npm(app)?;
    npm.args(["config", "get", "registry"]);

    let printed = printed(npm, CHECK_TIMEOUT)?;
    let configured = printed.lines().next_back()?.trim().trim_end_matches('/');

    if configured.is_empty() || configured == "undefined" || configured == PUBLIC_REGISTRY {
        return None;
    }

    Some(configured.to_string())
}

/// Which source an install takes dsh from, as `-Registry` spells it.
///
/// `None` is a machine with no registry of its own: there is nothing to choose
/// between, so the flag is left off and the scripts do what they always did.
///
/// On a machine that does have one, the question is put once and the answer
/// kept in `desktop.json`. Once rather than per install, because it is a
/// preference and not a confirmation -- the menu is where it is changed
/// afterwards; see [`crate::settings::RegistrySource`].
///
/// Blocking, like the update question below and for the same reason: the answer
/// decides what the install about to run is pointed at.
pub fn registry_source(app: &AppHandle) -> Option<RegistrySource> {
    if let Some(stored) = crate::settings::registry(app) {
        return Some(stored);
    }

    let configured = configured_registry(app)?;

    // A public mirror is not a registry of the user's own: it is what every
    // tutorial for a Chinese network says to set, and the question below —
    // "a private mirror or a company proxy is usually there for a reason" —
    // means nothing to someone who pasted that line once. The measured list
    // already has the same mirrors in it, so it is taken without asking. Not
    // written down, so pointing npm at a private registry later still asks.
    if is_public_mirror(&configured) {
        return Some(RegistrySource::Auto);
    }

    let source = choose_registry(app, &configured)?;
    crate::settings::set_registry(app, source);
    Some(source)
}

/// The public mirrors the scripts race, and the dead Taobao address older
/// tutorials still hand out — which fails every install it is left in charge
/// of, so racing past it is the only thing that works on those machines.
///
/// Scheme-less and without a trailing slash, for [`is_public_mirror`].
const PUBLIC_MIRRORS: &[&str] = &[
    "registry.npmmirror.com",
    "mirrors.cloud.tencent.com/npm",
    "mirrors.huaweicloud.com/repository/npm",
    "registry.npm.taobao.org",
];

/// Whether `registry` is one of [`PUBLIC_MIRRORS`], however it was spelled.
fn is_public_mirror(registry: &str) -> bool {
    let bare = registry.trim().trim_end_matches('/').to_ascii_lowercase();
    let bare = bare
        .strip_prefix("https://")
        .or_else(|| bare.strip_prefix("http://"))
        .unwrap_or(&bare);
    PUBLIC_MIRRORS.contains(&bare)
}

/// The question itself. Also what the menu item calls to change the answer.
///
/// `None` is nobody having answered — no window to ask on, or the card left
/// alone. Nothing is written down for that, and the install runs with no flag
/// at all: the scripts then do what they did before there was a question, which
/// is to defer to the registry the machine is configured to. The conservative
/// half of the choice is the one an unanswered question falls to.
pub fn choose_registry(app: &AppHandle, configured: &str) -> Option<RegistrySource> {
    let auto = crate::dialog::choose(
        app,
        crate::dialog::Ask {
            title: t!("从哪里安装 dsh", "Where to install dsh from").to_string(),
            body: t!(
                "检测到你配置了自己的 npm 源：\n{}\n\n\
                 可以继续用它，也可以让 dsh desktop 自己测速选一个。私有源或公司代理\
                 通常是有原因的，不确定就用你自己的。\n\n\
                 这个选择会记住，之后可以在菜单的「安装源…」里改。",
                "Your npm is pointed at a registry of your own:\n{}\n\n\
                 dsh can keep using it, or measure its own sources and take the \
                 fastest. A private mirror or a company proxy is usually there for a \
                 reason — if you are not sure, keep yours.\n\n\
                 This is remembered, and can be changed later under “Install source…”.",
                configured
            ),
            choices: vec![
                crate::dialog::Choice::new("auto", t!("自动选源", "Choose for me")),
                crate::dialog::Choice::primary("own", t!("用我配置的源", "Keep mine")),
            ],
            // Replaced by `confirm`; it is the channel send that answers.
            answered: Box::new(|_, _| {}),
        },
        "auto",
    )?;

    Some(if auto {
        RegistrySource::Auto
    } else {
        RegistrySource::Own
    })
}

/// The modes that fetch dsh from a registry, and so the only ones the question
/// belongs in front of. `list` and `switch` reach no registry at all, and
/// neither does any of the removals.
const FETCHES: [&str; 3] = ["update", "install-dsh", "install-node"];

/// The `-Mode` out of a caller's argument list, for [`FETCHES`] to be checked
/// against. Read back out rather than passed alongside, so a call site that
/// grows a new mode cannot silently miss this.
fn mode_of<'a>(args: &'a [&'a OsStr]) -> Option<&'a OsStr> {
    let at = args.iter().position(|arg| *arg == OsStr::new("-Mode"))?;
    args.get(at + 1).copied()
}

/// The question [`check_in_background`] asks, with dsh already serving the
/// window. Blocking: the answer decides whether the server comes down, and the
/// background thread asking has nothing else to do until it arrives.
///
/// Unlike [`confirm`], turning it down sticks to this version — the user did
/// not ask for this one, and being re-asked every six hours wears thin fast.
/// Which is why this is [`crate::dialog::choose`]: `None` is a question that
/// was replaced or never answered, and must not be written down as a skip.
fn ask(app: &AppHandle, installed: &Version, latest: &Version) -> Option<bool> {
    crate::dialog::choose(
        app,
        crate::dialog::Ask {
            title: t!("dsh 有可用更新", "A dsh update is available").to_string(),
            body: t!(
                "dsh 有新版本 {}（当前 {}）。\n\n\
                 下载约需 {}。更新前会先关闭正在运行的 dsh —— \
                 正在进行的会话会被中断 —— 完成后自动重新启动。",
                "dsh {} is available (this machine has {}).\n\n\
                 The download is {}. The running dsh is stopped first — a session in \
                 progress will be interrupted — and started again when it is done.",
                latest,
                installed,
                download_size()
            ),
            choices: vec![
                crate::dialog::Choice::new("skip", t!("跳过此版本", "Skip this version")),
                crate::dialog::Choice::primary("update", t!("更新", "Update")),
            ],
            // Replaced by `confirm`; it is the channel send that answers.
            answered: Box::new(|_, _| {}),
        },
        "update",
    )
}

/// The same question from the tray, where dsh is already serving the window.
///
/// Also blocking: the answer decides whether the server comes down, and the
/// caller has nothing to do until it arrives.
fn confirm(app: &AppHandle, installed: &Version, latest: &Version) -> bool {
    crate::dialog::confirm(
        app,
        crate::dialog::Ask {
            title: t!("更新 dsh", "Update dsh").to_string(),
            body: t!(
                "dsh 有新版本 {}（当前 {}）。\n\n\
                 下载约需 {}。更新前会先关闭正在运行的 dsh —— \
                 正在进行的会话会被中断 —— 完成后自动重新启动。",
                "dsh {} is available (this machine has {}).\n\n\
                 The download is {}. The running dsh is stopped first — a session in \
                 progress will be interrupted — and started again when it is done.",
                latest,
                installed,
                download_size()
            ),
            choices: vec![
                crate::dialog::Choice::new("cancel", t!("取消", "Cancel")),
                crate::dialog::Choice::primary("update", t!("更新", "Update")),
            ],
            answered: Box::new(|_, _| {}),
        },
        "update",
    )
}

/// Tell the user about an update to a dsh that is not laid out as one
/// `npm install -g` this app can point npm at, and leave it at that.
///
/// Nothing here offers to apply it, because doing so would not land where the
/// working copy is: see [`prefix_of`] for what rules a tree out. So the command
/// goes in the message instead, for the user to run against whatever they
/// actually installed it with.
fn tell(app: &AppHandle, installed: &Version, latest: &Version) {
    // The channel's tag rather than a bare `@latest`: on the alpha line that
    // command would quietly move the user back onto the release candidates,
    // and on the rc line it would miss an rc published under `next`.
    let command = update_command(channel_tag(app));
    crate::dialog::ask(
        app,
        crate::dialog::Ask {
            title: t!("dsh 有可用更新", "A dsh update is available").to_string(),
            body: t!(
                "dsh 有新版本 {}（当前 {}）。\n\n\
                 这份 dsh 不在应用能写的 npm 全局目录里（比如用版本管理器装的，\
                 或者装在只有管理员能写的地方），应用不会去改动它。要更新的话，\
                 复制下面这行命令，在终端里执行：\n\n{}",
                "dsh {} is available (this machine has {}).\n\n\
                 This dsh is not in an npm global directory the app can write to — a \
                 version manager put it there, or it needs administrator rights — so \
                 the app will not touch it. To update it, copy this command and run \
                 it in a terminal:\n\n{}",
                latest,
                installed,
                command
            ),
            choices: vec![
                crate::dialog::Choice::copy(
                    "copy",
                    t!("复制命令", "Copy the command"),
                    command.clone(),
                ),
                crate::dialog::Choice::primary("ok", t!("知道了", "OK")),
            ],
            answered: Box::new(|_, _| {}),
        },
    );
}

/// The command [`tell`] hands over, on the release line the user is on.
fn update_command(tag: &str) -> String {
    format!("npm install -g {PACKAGE}@{tag}")
}

/// The version the user turned down. Re-asking on every launch for a download
/// this size wears thin fast, so a refusal sticks — but only to that version:
/// the next release asks again.
fn skipped(app: &AppHandle) -> Option<Version> {
    let recorded = std::fs::read_to_string(skip_file(app)?).ok()?;
    Version::parse(recorded.trim()).ok()
}

fn skip(app: &AppHandle, version: &Version) {
    let Some(path) = skip_file(app) else { return };

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&path, version.to_string()) {
        // Not worth interrupting anyone over; the cost is being asked again.
        eprintln!("dsh-desktop: could not remember the skipped dsh version: {error}");
    }
}

fn skip_file(app: &AppHandle) -> Option<PathBuf> {
    Some(app_dir(app)?.join("dsh-skipped"))
}

/// Whether the registry was asked recently enough that asking again would only
/// cost the user the wait. See [`CHECK_INTERVAL`].
///
/// A clock that has moved backwards makes `elapsed` fail, which reads here as
/// "not recent" — one extra check, rather than a check suppressed until the
/// clock catches up.
fn checked_recently(app: &AppHandle) -> bool {
    let Some(path) = checked_file(app) else {
        return false;
    };

    std::fs::metadata(&path)
        .and_then(|file| file.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|since| since < CHECK_INTERVAL))
}

/// Write down that the registry answered. The file's own timestamp is the
/// record, so there is nothing in it and nothing to parse.
fn mark_checked(app: &AppHandle) {
    let Some(path) = checked_file(app) else { return };

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&path, b"") {
        // The cost is checking again next launch, which is what would have
        // happened anyway before any of this existed.
        eprintln!("dsh-desktop: could not record the dsh update check: {error}");
    }
}

fn checked_file(app: &AppHandle) -> Option<PathBuf> {
    Some(app_dir(app)?.join("dsh-checked"))
}

/// `%LOCALAPPDATA%\<identifier>`, `~/Library/Application Support/<identifier>`,
/// `~/.local/share/<identifier>`. Both bootstrap scripts and
/// `installer-hooks.nsh` build the same path out of the platform's own variable
/// and the bundle identifier; they all have to agree.
pub fn app_dir(app: &AppHandle) -> Option<PathBuf> {
    Some(simplified(app.path().app_local_data_dir().ok()?))
}

pub fn resources(app: &AppHandle) -> Option<PathBuf> {
    Some(simplified(app.path().resource_dir().ok()?).join("resources"))
}

/// Where a channel switch would install, and what is installed there now.
///
/// `None` for the two cases a switch cannot do anything about: no dsh on the
/// machine at all, and a dsh in a directory this app may not write — a
/// system-wide prefix, a package manager's. Asked before the question is put,
/// because a dialog whose answer cannot be acted on is worse than the note that
/// replaces it.
pub fn installable(app: &AppHandle) -> Option<(PathBuf, Version)> {
    let installed = current(app)?;
    let prefix = updatable(&installed)?.to_path_buf();
    Some((prefix, installed.version))
}

/// The bootstrap script for this platform. Both are staged into `resources/` by
/// `scripts/bundle-runtime.mjs` and shipped by the bundler; they take the same
/// arguments and print the same `::` lines.
#[cfg(windows)]
const SCRIPT: &str = "install-deps.ps1";
#[cfg(not(windows))]
const SCRIPT: &str = "install-deps.sh";

pub(crate) fn script(app: &AppHandle) -> Option<PathBuf> {
    let script = resources(app)?.join(SCRIPT);
    script.is_file().then_some(script)
}

/// Put `dsh` and `pnpm` on the user's PATH for a machine whose Node this app
/// installed before the script learned to.
///
/// The script does it itself now, whenever the Node changes — see `Add-Shims`
/// in `install-deps.ps1` for what goes on the PATH and why it is not the Node
/// directory. What it cannot reach is a machine that set up its Node under an
/// older version and has no reason to run the script again; this runs its
/// `link` mode for that machine, once.
///
/// Once, and recorded whether or not it worked: a user who takes the entry back
/// off their PATH has decided something, and a launch that put it back would be
/// arguing. Only on the app's own Node — on any other the dsh and pnpm a user
/// can type are theirs to arrange — and without a window, since it neither
/// downloads nor asks anything.
#[cfg(windows)]
pub fn link_shims(app: &AppHandle) {
    let Some(dir) = app_dir(app) else { return };
    let marker = dir.join("shims-linked");
    if marker.exists() || dir.join("bin").exists() {
        return;
    }
    let managed = dir.join("node");
    let ours = active_node(app)
        .as_deref()
        .and_then(Path::parent)
        .is_some_and(|parent| {
            parent
                .to_string_lossy()
                .eq_ignore_ascii_case(&managed.to_string_lossy())
        });
    if !ours {
        return;
    }
    let Some(script) = script(app) else { return };

    let mut command = interpreter(&script);
    command.args(["-Mode", "link"]).stdin(Stdio::null());
    command.creation_flags(CREATE_NO_WINDOW);
    if printed(command, Duration::from_secs(30)).is_none() {
        eprintln!("dsh-desktop: could not put dsh and pnpm on the user's PATH");
    }
    if let Err(error) = std::fs::write(&marker, b"") {
        eprintln!("dsh-desktop: could not record shims-linked: {error}");
    }
}

/// Windows only. On macOS and Linux a PATH entry means editing the user's shell
/// startup files, which this app does not do; [`terminal`] is the way to a dsh
/// there.
#[cfg(not(windows))]
pub fn link_shims(_app: &AppHandle) {}

/// What to run the script with.
#[cfg(windows)]
pub(crate) fn interpreter(script: &Path) -> Command {
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script);
    command
}

/// `/bin/sh` rather than the script itself: a resource copied into a `.app` or
/// unpacked from a `.deb` does not reliably keep its executable bit, and there
/// is nothing in the script that a stock `/bin/sh` cannot run.
#[cfg(not(windows))]
pub(crate) fn interpreter(script: &Path) -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg(script);
    unbundle(&mut command);
    command
}

/// A dialog with nothing to answer. Public because the tray has one thing to say
/// that this module knows nothing about — see `update_dsh` in `main.rs`.
pub fn note(app: &AppHandle, title: &str, detail: &str) {
    crate::dialog::ask(
        app,
        crate::dialog::Ask {
            title: title.to_string(),
            body: detail.to_string(),
            choices: vec![crate::dialog::Choice::primary("ok", t!("知道了", "OK"))],
            answered: Box::new(|_, _| {}),
        },
    );
}

/// Put the directories dsh needs at the front of a child's PATH.
///
/// Two things depend on this. A Node the bootstrap script installed is on
/// nobody's PATH — not the user's, and so not this process's either — so
/// without it `dsh.cmd` would run and fail to find the `node` it shells out to.
/// And dsh shells out to `node` again for workers and plugin tooling, which
/// should reach the same one the app is running it with, not whichever one a
/// version manager happens to have active.
///
/// `DSH_HOME` is deliberately not here. Which home dsh uses is dsh's own
/// answer, read off the environment the user gave it, and the release channels
/// do not change that: both lines share the one home. Setting it here would
/// have meant the app's children and the user's own terminal disagreeing about
/// where the sessions are, which is worse than either answer alone.
///
/// Every caller is starting a program off the host rather than out of this
/// bundle, which is the other half of the same question — so [`unbundle`] runs
/// here too, and the sites that shape a command without needing dsh's PATH call
/// it on their own.
pub fn apply_path(app: &AppHandle, command: &mut Command) {
    // The user's own terminal environment first, so the PATH below and
    // `unbundle` after it have the last word. See `login_env`.
    crate::login_env::apply(command);

    if let Ok(path) = std::env::join_paths(search_path(app)) {
        command.env("PATH", path);
    }

    unbundle(command);
}

/// The variables an AppImage points at its own bundle: [`AppRun`] sets the
/// first block, and the GTK hook linuxdeploy installs beside it sets the rest.
///
/// [`AppRun`]: https://github.com/AppImage/AppImageKit/blob/master/src/AppRun.c
const BUNDLED: &[&str] = &[
    "LD_LIBRARY_PATH",
    "XDG_DATA_DIRS",
    "GSETTINGS_SCHEMA_DIR",
    "PYTHONPATH",
    "PERLLIB",
    "QT_PLUGIN_PATH",
    "GST_PLUGIN_SYSTEM_PATH",
    "GTK_PATH",
    "GTK_EXE_PREFIX",
    "GTK_DATA_PREFIX",
    "GTK_IM_MODULE_FILE",
    "GDK_PIXBUF_MODULE_FILE",
    "GDK_PIXBUF_MODULEDIR",
    "GIO_EXTRA_MODULES",
];

/// Take the AppImage's own library and module directories back out of a child's
/// environment.
///
/// An AppImage's `AppRun` puts `$APPDIR/usr/lib` and its neighbours at the front
/// of `LD_LIBRARY_PATH` — that is how the bundled webkit and GTK get found — and
/// every process this one spawns inherits them. None of the children here are
/// bundled: they are the host's `node`, the host's `dsh` shim, the host's
/// `/bin/sh`. Aiming the loader at libraries built on Ubuntu 22.04 while it
/// resolves a binary built against the host's is what issue #7 reported from
/// Arch, whose libraries are newer than anything the bundle carries:
///
/// ```text
/// version `LIBFFI_CALL_PLAN_8.4' not found
/// undefined symbol: BrotliDecoderAttachDictionary
/// undefined symbol: nghttp2_option_set_no_rfc9113_leading_and_trailing_ws_validation
/// ```
///
/// `AppRun` prepends, leaving whatever the user already had at the tail, so
/// dropping the entries that live in an AppImage — `$APPDIR`, or another
/// AppImage's mount; see [`host_entries`] — hands the child back the value the
/// user had. Outside an AppImage `APPDIR` is unset and there is nothing to do —
/// which is every Windows and macOS launch, and a `.deb` install too.
///
/// Not done once to this process's own environment, which would save doing it
/// per child: the bundled webkit spawns `WebKitWebProcess` and dlopens its GIO
/// and gdk-pixbuf modules out of these same directories long after startup, and
/// it has to go on finding them.
pub(crate) fn unbundle(command: &mut Command) {
    let Some(appdir) = std::env::var_os("APPDIR") else {
        return;
    };
    let appdir = PathBuf::from(appdir);

    for name in BUNDLED {
        let Some(value) = std::env::var_os(name) else {
            continue;
        };

        match host_entries(&value, &appdir) {
            Some(kept) => command.env(name, kept),
            None => command.env_remove(name),
        };
    }
}

/// `value` with every entry inside an AppImage dropped, and `None` when that
/// leaves nothing — the caller's cue to unset the variable rather than hand the
/// child an empty one, which for `XDG_DATA_DIRS` is not the same thing at all.
///
/// Inside an AppImage means under `appdir`, or [`in_an_appimage`]. The other
/// AppImage is most often the version this one updated from. The updater's restart starts this process with the old
/// version's environment, so `AppRun` adds this mount's directories in front of
/// the old ones and `APPDIR` names only this mount. The old mount does not go
/// away either. Its runtime unmounts once nothing holds its keepalive pipe
/// open, and this process inherited that pipe from the old version. So
/// `/tmp/.mount_<old>/usr/lib` stays at the tail of `LD_LIBRARY_PATH` and still
/// serves libraries. Issue #16 is the result: a host `node` resolving libffi to
/// the bundle's Ubuntu 22.04 copy on the first start after an update.
fn host_entries(value: &OsStr, appdir: &Path) -> Option<OsString> {
    let kept: Vec<PathBuf> = std::env::split_paths(value)
        .filter(|entry| !entry.starts_with(appdir) && !in_an_appimage(entry))
        .collect();

    if kept.is_empty() {
        return None;
    }

    std::env::join_paths(kept).ok()
}

/// Whether `path` is inside a running AppImage: under a directory the runtime
/// made — `.mount_XXXXXX` for the FUSE mount, `appimage_extracted_<hash>` for
/// `--appimage-extract-and-run` — that has an `AppRun` in it. The `AppRun` is
/// what tells the runtime's directory from a user's own `~/.mount_cache`, and it
/// is only there while that AppImage is: a dead mount's entries are ones the
/// loader cannot read from anyway.
fn in_an_appimage(path: &Path) -> bool {
    path.ancestors().any(|dir| {
        dir.file_name().is_some_and(|name| {
            let name = name.as_encoded_bytes();
            name.starts_with(b".mount_") || name.starts_with(b"appimage_extracted_")
        }) && dir.join("AppRun").is_file()
    })
}

/// Stop holding the AppImage's mount on behalf of anything this process
/// starts. Called first thing in `main`, before there are other threads.
///
/// The runtime keeps its mount up for as long as anyone holds the read end of
/// its keepalive pipe, and `AppRun` leaves this process's working directory at
/// `$APPDIR/usr`. Every child inherited both: the pipe because it is not
/// close-on-exec, the directory because nothing changed it. The child that
/// matters is the updater's restart. It held the old version's mount open for
/// as long as the new version ran, and that mount still served libraries —
/// issue #16. The restarted runtime also mounts the new version from inside
/// the old one, which keeps the old mount busy after it should have gone.
///
/// So: back to the directory the AppImage was started from (`OWD`, set by the
/// runtime), which is also the directory a relative path on the command line
/// means, and close-on-exec on every inherited descriptor. Only close-on-exec,
/// never closed: this process still has to hold its own mount up.
///
/// What it cannot do is let go of the *previous* version's mount on the first
/// start after an update from a version without this: that pipe is held by
/// this process itself, and it cannot be told from this AppImage's own. That
/// mount stays up until the app quits; [`unbundle`] and [`search_path`] keep it
/// out of the children.
#[cfg(target_os = "linux")]
pub fn leave_the_mount() {
    // `APPIMAGE` alone is inherited: a `.deb` install started from a terminal
    // that is itself an AppImage has it too. Running from inside `APPDIR` is
    // what makes this process the one `AppRun` started.
    let (Some(appdir), Ok(exe)) = (std::env::var_os("APPDIR"), std::env::current_exe()) else {
        return;
    };
    if std::env::var_os("APPIMAGE").is_none() || !exe.starts_with(&appdir) {
        return;
    }

    // An `OWD` inside an AppImage is a launch by an older version's restart,
    // which started us from its `$APPDIR/usr`.
    let dirs = [std::env::var_os("OWD"), std::env::var_os("HOME")]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .filter(|dir| !in_an_appimage(dir))
        .chain([PathBuf::from("/")]);
    for dir in dirs {
        if std::env::set_current_dir(&dir).is_ok() {
            break;
        }
    }

    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return;
    };
    let fds: Vec<libc::c_int> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in fds {
        // SAFETY: flag changes on a descriptor number; one that has closed
        // since the listing (the listing's own) fails with EBADF and is skipped.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// Linux only: there is no AppImage anywhere else.
#[cfg(not(target_os = "linux"))]
pub fn leave_the_mount() {}

/// Drop the `\\?\` prefix Tauri's path APIs come back with on Windows. Rust's
/// own file APIs accept a verbatim path, but Node's module resolver parses one
/// as the bare drive `C:` and refuses to load the entry point.
///
/// Only plain drive paths are unwrapped — `\\?\UNC\server\share` means
/// something different and is left alone.
fn simplified(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(rest) = path.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
        if rest.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(rest);
        }
    }

    path
}

/// Open a terminal that has dsh in it.
///
/// The app knows where dsh and its Node are — it resolved them at startup and
/// hands them to every child it runs (see [`apply_path`]). The user's shell does
/// not, and deliberately: nothing here writes to their PATH, because a desktop
/// app editing the environment of every terminal on the machine is a change they
/// did not ask for and cannot see. The cost of that decision is that on a machine
/// where this app installed Node itself, `dsh` is a command the user cannot type.
///
/// This is the way out. One terminal with the same PATH the app's own children
/// get, for as long as it is open, and nothing left behind when it closes. It is
/// how the CLI gets used at all on such a machine — `dsh plugin`, `dsh` itself,
/// anything the window does not put a button on.
///
/// The environment travels by inheritance rather than as a command to run: the
/// child is spawned with the PATH already set and the shell it opens inherits
/// it. Writing it into a command line instead would mean quoting a list of
/// Windows paths through two levels of `cmd`.
pub fn terminal(app: &AppHandle) -> Result<(), String> {
    #[cfg(windows)]
    {
        // `start` reads its first quoted argument as a window title, so it is
        // given one rather than eating the command. `dsh --version` is the
        // greeting: ASCII, instant, and it answers the only question this
        // terminal was opened to settle.
        let mut command = Command::new("cmd");
        command.args(["/c", "start", "dsh", "cmd", "/k", "dsh --version"]);
        apply_path(app, &mut command);
        command.spawn().map(|_| ()).map_err(|error| error.to_string())
    }

    #[cfg(target_os = "macos")]
    {
        // Terminal.app takes a file to run, not an environment, so the
        // environment is the file. Rewritten on every open rather than cached:
        // the paths move when dsh is reinstalled somewhere else.
        let script = app_dir(app)
            .ok_or_else(|| t!("找不到应用数据目录", "no application data directory").to_string())?
            .join("dsh-shell.command");
        if let Some(parent) = script.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let path = std::env::join_paths(search_path(app))
            .map_err(|error| error.to_string())?
            .to_string_lossy()
            .into_owned();
        // Not a login shell: one would re-read the user's profile, which is
        // free to put its own Node back in front of ours.
        let body = format!(
            "#!/bin/sh\nPATH={}\nexport PATH\nexec \"${{SHELL:-/bin/sh}}\"\n",
            shell_quote(&path)
        );
        std::fs::write(&script, body).map_err(|error| error.to_string())?;

        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .map_err(|error| error.to_string())?;

        Command::new("open")
            .args([OsStr::new("-a"), OsStr::new("Terminal"), script.as_os_str()])
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // No single answer here, so the list is walked until one of them
        // starts. `x-terminal-emulator` comes first because on Debian it is
        // whatever the user already chose.
        const TERMINALS: [&str; 6] = [
            "x-terminal-emulator",
            "gnome-terminal",
            "konsole",
            "xfce4-terminal",
            "alacritty",
            "xterm",
        ];

        for name in TERMINALS {
            let mut command = Command::new(name);
            apply_path(app, &mut command);
            if command.spawn().is_ok() {
                return Ok(());
            }
        }

        Err(t!(
            "没有找到可用的终端程序。",
            "no terminal emulator could be started."
        )
        .to_string())
    }
}

/// One argument, safe to paste into a `sh` script. Single quotes take everything
/// literally, and the only thing they cannot hold is a single quote.
#[cfg(target_os = "macos")]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::{
        dsh_on, executable, first_writable_prefix, host_entries, installs_globally, marker, mode_of,
        node_first, node_version, npm_is_installing, package_root, package_version, prefix_of,
        present, resolve, retired, set_aside, shim_dir, writable, DSH, FETCHES, NODE_MINIMUM,
        PACKAGE, PUBLIC_REGISTRY,
    };
    use crate::settings::{Channel, RegistrySource};
    use semver::Version;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    /// What `AppRun` hands a child, and what has to come back out of it: the
    /// bundle's own directories go, and the user's own entry stays, in the
    /// place it was in.
    #[test]
    fn the_bundles_libraries_are_dropped_and_the_users_kept() {
        let appdir = Path::new("/tmp/.mount_dshdesQWERTY");
        let value = std::env::join_paths([
            // `AppRun` writes its own entries with a trailing slash.
            Path::new("/tmp/.mount_dshdesQWERTY/usr/lib/"),
            Path::new("/tmp/.mount_dshdesQWERTY/usr/lib/x86_64-linux-gnu/"),
            Path::new("/tmp/.mount_dshdesQWERTY/lib64/"),
            Path::new("/home/user/.local/lib"),
        ])
        .expect("a joinable value");

        let kept = host_entries(&value, appdir).expect("the user's own entry to survive");
        assert_eq!(kept, std::ffi::OsString::from("/home/user/.local/lib"));
    }

    /// A wholly bundled value is unset rather than emptied. An empty
    /// `XDG_DATA_DIRS` is a child that looks for `.desktop` files nowhere at
    /// all, where an absent one falls back to `/usr/share`.
    #[test]
    fn a_wholly_bundled_value_becomes_nothing() {
        let appdir = Path::new("/tmp/.mount_dshdesQWERTY");
        let value = std::env::join_paths([
            Path::new("/tmp/.mount_dshdesQWERTY/usr/lib/"),
            Path::new("/tmp/.mount_dshdesQWERTY/usr/lib64/"),
        ])
        .expect("a joinable value");

        assert_eq!(host_entries(&value, appdir), None);
    }

    /// A directory whose *name* merely begins with the AppDir's is not inside
    /// it. `Path::starts_with` compares whole components, and this is here so
    /// that nobody swaps it for a string prefix and takes
    /// `/opt/dsh.AppDirnot` out of a value that had nothing to do with the
    /// bundle. (An extracted AppDir, so the `.mount_` rule stays out of it.)
    #[test]
    fn only_whole_path_components_count_as_inside_the_bundle() {
        let appdir = Path::new("/opt/dsh.AppDir");
        let value = std::ffi::OsString::from("/opt/dsh.AppDirnot/lib");

        assert_eq!(host_entries(&value, appdir), Some(value.clone()));
    }

    /// Issue #16: the first start after an in-app update. `AppRun` puts the
    /// new mount in front, `APPDIR` names only the new one, and the old
    /// version's entries are still at the tail of what was inherited, with the
    /// old mount still alive behind them.
    #[test]
    fn the_previous_versions_mount_is_dropped_too() {
        let scratch = Scratch::new("old-mount");
        let old = scratch.shim(".mount_dsh-deDdbccj/AppRun");
        let old = old.parent().expect("the mount");
        let appdir = scratch.at(".mount_dsh-deNEWNEW");
        let value = std::env::join_paths([
            appdir.join("usr/lib"),
            old.join("usr/lib"),
            old.join("lib64"),
            PathBuf::from("/home/user/.local/lib"),
        ])
        .expect("a joinable value");

        let kept = host_entries(&value, &appdir).expect("the user's own entry to survive");
        assert_eq!(kept, std::ffi::OsString::from("/home/user/.local/lib"));
    }

    /// The name alone is not an AppImage: a user's own `.mount_` directory,
    /// with no `AppRun` in it, stays where it was.
    #[test]
    fn a_users_own_mount_directory_is_kept() {
        let scratch = Scratch::new("own-mount");
        let own = scratch.at(".mount_cache/lib");
        std::fs::create_dir_all(&own).expect("the user's directory");
        let value = own.clone().into_os_string();

        assert_eq!(
            host_entries(&value, Path::new("/tmp/.mount_dsh-deNEWNEW")),
            Some(value.clone())
        );
    }

    /// The Node npm is being run with has to be the one its install scripts
    /// find, so its directory goes in *front* of everything the search path
    /// already had — including an earlier entry holding a different Node. This
    /// is what keeps `npm install -g pnpm` from dying in pnpm's `node
    /// install.js` preinstall on a launch whose PATH never saw the user's shell.
    #[test]
    fn npm_runs_with_its_own_node_at_the_front_of_the_path() {
        let node = PathBuf::from("/home/user/.nvm/versions/node/v24.3.0/bin/node");
        let path = node_first(
            &node,
            vec![PathBuf::from("/usr/bin"), PathBuf::from("/opt/other/bin")],
        );

        assert_eq!(
            path,
            vec![
                PathBuf::from("/home/user/.nvm/versions/node/v24.3.0/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/opt/other/bin"),
            ]
        );
    }

    /// The floor lives in three files: this one, and the two scripts. Ours
    /// decides whether a machine that already has a dsh is sent to the chooser;
    /// theirs decides which Nodes the chooser will offer. Disagreeing means a
    /// Node the app refuses to boot and the panel will not let the user fix.
    #[test]
    fn the_floor_matches_the_scripts() {
        for (path, literal) in [
            (
                concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.ps1"),
                format!("$NodeMinimum = [version] '{NODE_MINIMUM}'"),
            ),
            (
                concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.sh"),
                format!("NODE_MINIMUM='{NODE_MINIMUM}'"),
            ),
        ] {
            let script = std::fs::read(path).expect("a readable bootstrap script");
            let script = String::from_utf8_lossy(&script);
            assert!(script.contains(&literal), "{path} does not say {literal}");
        }
    }

    /// `-Channel` is spelled in three places, the same way `-Registry` is, and
    /// with one extra trap: the word this side stores is not the word npm knows
    /// the tag by. `rc` is stored and passed, `latest` is installed. Both halves
    /// are read back out of the scripts rather than trusted to stay in step.
    #[test]
    fn both_scripts_take_the_channel_values_this_one_sends() {
        let sh = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.sh"
        ))
        .expect("a readable bootstrap script");
        let sh = String::from_utf8_lossy(&sh);

        let ps1 = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.ps1"
        ))
        .expect("a readable bootstrap script");
        let ps1 = String::from_utf8_lossy(&ps1);

        // The one line in each that decides what is accepted.
        assert!(
            sh.contains("rc|alpha) CHANNEL=$2 ;;"),
            "install-deps.sh does not accept rc and alpha"
        );
        assert!(
            ps1.contains("[ValidateSet('rc', 'alpha')]"),
            "install-deps.ps1 does not accept rc and alpha"
        );

        // And the line in each that turns the channel into the npm tag. The rc
        // line is published under `latest`; a script that installed `@rc` would
        // name a tag that does not exist and fail every install.
        // `-RcTag` may name `next` for the rc line, never for alpha, and with
        // no flag the rc line stays on `latest`.
        assert!(
            sh.contains("if [ \"$CHANNEL\" = alpha ]; then TAG=alpha; else TAG=$RC_TAG; fi")
                && sh.contains("RC_TAG='latest'")
                && sh.contains("latest|next) RC_TAG=$2 ;;"),
            "install-deps.sh does not map the channel onto an npm tag"
        );
        assert!(
            ps1.contains(
                "$Tag = if ($Channel -eq 'alpha') { 'alpha' } elseif ($RcTag) { $RcTag } else { 'latest' }"
            ) && ps1.contains("[ValidateSet('', 'latest', 'next')]"),
            "install-deps.ps1 does not map the channel onto an npm tag"
        );

        // Nothing installs a bare `@latest` any more: a call site left behind
        // would quietly ignore the channel and put an rc on an alpha machine.
        assert!(
            !sh.contains("@latest\"") && !ps1.contains("@latest\""),
            "a bootstrap script still installs the latest tag regardless of the channel"
        );

        for channel in [Channel::Rc, Channel::Alpha] {
            let spelling = channel.as_str();
            assert!(
                sh.contains(spelling) && ps1.contains(spelling),
                "a bootstrap script does not know the channel {spelling}"
            );
        }
    }

    /// The default both scripts fall back to when nothing passes `-Channel` —
    /// the installer hooks, and a run by hand. It has to be the release
    /// candidates: an absent answer must never be able to put a machine onto
    /// the line that writes sessions the other one cannot read.
    #[test]
    fn a_script_run_with_no_channel_installs_the_release_candidates() {
        let sh = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.sh"
        ))
        .expect("a readable bootstrap script");
        let sh = String::from_utf8_lossy(&sh);

        let ps1 = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.ps1"
        ))
        .expect("a readable bootstrap script");
        let ps1 = String::from_utf8_lossy(&ps1);

        assert!(sh.contains("CHANNEL='rc'"), "install-deps.sh defaults elsewhere");
        assert!(
            ps1.contains("[string] $Channel = 'rc',"),
            "install-deps.ps1 defaults elsewhere"
        );
    }

    /// What `npm view … dist-tags --json` answers with, read the way the
    /// channel dialog reads it.
    #[test]
    fn reads_the_dist_tags() {
        let tags = super::read_tags(
            r#"{"latest":"0.1.5-rc.2","alpha":"0.1.7-alpha.1","next":"0.1.5-rc.3"}"#,
        )
        .expect("a readable answer");

        // `next` is ahead of `latest`, so it is what the rc line resolves to.
        assert_eq!(tags.rc, Version::parse("0.1.5-rc.3").unwrap());
        assert_eq!(tags.rc_tag, "next");
        assert_eq!(tags.alpha, Some(Version::parse("0.1.7-alpha.1").unwrap()));
        assert!(tags.alpha_is_ahead());
    }

    /// The shape 0.2.1-rc.1 shipped in: the new rc under `next` only, with
    /// `latest` left on the previous version's rc.
    #[test]
    fn an_rc_published_under_next_is_found() {
        let tags = super::read_tags(
            r#"{"latest":"0.2.0-rc.2","alpha":"0.2.1-alpha.5","next":"0.2.1-rc.2"}"#,
        )
        .expect("a readable answer");

        assert_eq!(tags.on(Channel::Rc), Version::parse("0.2.1-rc.2").unwrap());
        assert_eq!(tags.rc_tag, "next");
        // `0.2.1-alpha.5` sorts before `0.2.1-rc.2`: the rc line has overtaken it.
        assert!(!tags.alpha_is_ahead());
    }

    /// A `next` left behind once `latest` has moved past it is ignored, and so
    /// is one that cannot be read.
    #[test]
    fn a_stale_or_unreadable_next_leaves_latest() {
        for text in [
            r#"{"latest":"0.2.1","next":"0.2.1-rc.2"}"#,
            r#"{"latest":"0.2.1","next":"0.2.1"}"#,
            r#"{"latest":"0.2.1","next":"not a version"}"#,
            r#"{"latest":"0.2.1"}"#,
        ] {
            let tags = super::read_tags(text).expect("a readable answer");
            assert_eq!(tags.rc, Version::parse("0.2.1").unwrap(), "for {text:?}");
            assert_eq!(tags.rc_tag, "latest", "for {text:?}");
        }
    }

    /// A package with no alpha, and every way the answer can be unusable. None
    /// of them is an error worth a dialog — but none of them may offer alpha
    /// either.
    #[test]
    fn an_unreadable_answer_never_offers_alpha() {
        let none = super::read_tags(r#"{"latest":"0.1.5-rc.2"}"#).expect("a readable answer");
        assert_eq!(none.alpha, None);
        assert!(!none.alpha_is_ahead());
        // Nothing to fall back to but rc, which is what the caller compares
        // against what is installed.
        assert_eq!(none.on(Channel::Alpha), none.rc);

        for text in [
            "",
            "{",
            "null",
            "[1, 2, 3]",
            "{}",
            // A mirror serving an error page, or a proxy serving a login form.
            "<!doctype html>",
            // Present, and not a version.
            r#"{"latest":"main"}"#,
            // No `latest` at all is a package this app cannot install.
            r#"{"alpha":"0.1.7-alpha.1"}"#,
        ] {
            assert!(super::read_tags(text).is_none(), "for {text:?}");
        }
    }

    /// Alpha is offered only while it is genuinely ahead. Behind and level both
    /// read the same: not a reason to move anyone's sessions into a second
    /// home.
    #[test]
    fn alpha_has_to_be_ahead_to_be_offered() {
        let ahead = |rc: &str, alpha: &str| {
            super::Tags {
                rc: Version::parse(rc).unwrap(),
                rc_tag: "latest",
                alpha: Some(Version::parse(alpha).unwrap()),
            }
            .alpha_is_ahead()
        };

        assert!(ahead("0.1.5-rc.2", "0.1.7-alpha.1"));
        // Released past the alpha: the alpha line is the older code now.
        assert!(!ahead("0.1.8-rc.1", "0.1.7-alpha.1"));
        // The same core version, where semver puts `alpha` before `rc`.
        assert!(!ahead("0.1.5-rc.3", "0.1.5-alpha.2"));
        assert!(ahead("0.1.5-alpha.2", "0.1.5-rc.3"));
        // Level, which is the same code under two names.
        assert!(!ahead("0.1.7-alpha.1", "0.1.7-alpha.1"));
    }

    /// `-Registry` is spelled in three places: here, and the option parser in
    /// each script. A value this side sends that neither parser takes is an
    /// install that exits 2 before it does anything, so the two spellings are
    /// read back out of the scripts rather than trusted to stay in step.
    #[test]
    fn both_scripts_take_the_registry_values_this_one_sends() {
        let sh = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.sh"
        ))
        .expect("a readable bootstrap script");
        let sh = String::from_utf8_lossy(&sh);

        let ps1 = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.ps1"
        ))
        .expect("a readable bootstrap script");
        let ps1 = String::from_utf8_lossy(&ps1);

        // The one line in each that decides what is accepted, so a value added
        // here without touching the parsers fails rather than passing on a
        // mention somewhere in the prose.
        assert!(
            sh.contains("own|auto) REGISTRY=$2 ;;"),
            "install-deps.sh does not accept own and auto"
        );
        assert!(
            ps1.contains("[ValidateSet('', 'own', 'auto')]"),
            "install-deps.ps1 does not accept own and auto"
        );

        for source in [RegistrySource::Own, RegistrySource::Auto] {
            let spelling = source.as_str();
            assert!(
                sh.contains(spelling) && ps1.contains(spelling),
                "{spelling} is not a value either script names"
            );
        }
    }

    /// Both scripts have to agree with this one about which address means "no
    /// opinion": disagree, and a machine on the public registry is asked a
    /// question it has no second answer to.
    #[test]
    fn the_public_registry_is_the_one_the_scripts_recognise() {
        for (path, literal) in [
            (
                concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.ps1"),
                format!("$PublicRegistry = '{PUBLIC_REGISTRY}/'"),
            ),
            (
                concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.sh"),
                format!("PUBLIC_REGISTRY='{PUBLIC_REGISTRY}'"),
            ),
        ] {
            let script = std::fs::read(path).expect("a readable bootstrap script");
            let script = String::from_utf8_lossy(&script);
            assert!(script.contains(&literal), "{path} does not say {literal}");
        }
    }

    /// The mode is read back out of the argument list the caller already built,
    /// so that the flag reaches exactly the modes that fetch. Finding nothing
    /// has to mean nothing, not the first mode in the list.
    #[test]
    fn finds_the_mode_a_caller_asked_for() {
        let args: Vec<&OsStr> = ["-Mode", "install-node", "-Prefix", "/tmp/x"]
            .iter()
            .map(OsStr::new)
            .collect();
        assert_eq!(mode_of(&args), Some(OsStr::new("install-node")));

        // `-Mode` last, with nothing after it: a malformed list, and not one to
        // read the flag off the end of.
        let dangling: Vec<&OsStr> = ["-Prefix", "/tmp/x", "-Mode"]
            .iter()
            .map(OsStr::new)
            .collect();
        assert_eq!(mode_of(&dangling), None);

        let none: Vec<&OsStr> = ["-Progress"].iter().map(OsStr::new).collect();
        assert_eq!(mode_of(&none), None);
    }

    /// Every mode that fetches is one the scripts actually dispatch. A typo
    /// here is a mode that quietly never gets the flag, which is the failure
    /// this whole thing was written to stop.
    #[test]
    fn every_fetching_mode_is_one_the_scripts_run() {
        let ps1 = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/install-deps.ps1"
        ))
        .expect("a readable bootstrap script");
        let ps1 = String::from_utf8_lossy(&ps1);

        for mode in FETCHES {
            assert!(
                ps1.contains(&format!("'{mode}'")),
                "install-deps.ps1 has no mode {mode}"
            );
        }
    }

    /// What `node --version` actually prints, including the shapes that would
    /// not parse on their own — a version that does not parse is treated as no
    /// answer, which boots rather than asks, so a mistake here is silent.
    #[test]
    fn reads_the_version_a_node_prints() {
        assert_eq!(node_version("v24.19.0").map(|v| v.to_string()).as_deref(), Some("24.19.0"));
        assert_eq!(node_version("24.19.0").map(|v| v.to_string()).as_deref(), Some("24.19.0"));
        assert_eq!(
            node_version("v25.0.0-nightly20260101abc").map(|v| v.to_string()).as_deref(),
            Some("25.0.0")
        );
        assert!(node_version("").is_none());
        assert!(node_version("not a version").is_none());
    }

    /// The question the whole search order turns on; see [`super::search_path`].
    /// Answering it wrong in one direction runs a dsh the user's terminal cannot
    /// see, and in the other ignores the marker on the one kind of machine where
    /// it is the only record of where dsh is.
    #[test]
    fn spots_a_dsh_among_directories() {
        let scratch = Scratch::new("dsh-on");

        let empty = scratch.at("empty");
        std::fs::create_dir_all(&empty).expect("an empty directory");
        assert!(!dsh_on(std::slice::from_ref(&empty)));

        // A directory that is not there matches nothing rather than panicking:
        // the app's own prefix is listed unconditionally and usually absent.
        assert!(!dsh_on(&[scratch.at("not-there")]));
        assert!(!dsh_on(&[]));

        // Both names are looked for on every platform, so both have to hit.
        for name in DSH {
            let dir = scratch.at(&format!("holding-{}", name.replace('.', "-")));
            std::fs::create_dir_all(&dir).expect("the directory");
            std::fs::write(dir.join(name), b"").expect("the shim");
            assert!(dsh_on(&[empty.clone(), dir]), "did not spot {name}");
        }
    }

    /// The layout an interrupted npm leaves, as found on a real machine: the
    /// old dsh whole under its retired names, the new one half unpacked.
    fn interrupted(scratch: &Scratch, new: Option<&str>) -> (PathBuf, PathBuf) {
        let (dir, modules) = if cfg!(windows) {
            (scratch.at("p"), scratch.at("p/node_modules"))
        } else {
            (scratch.at("p/bin"), scratch.at("p/lib/node_modules"))
        };
        let scope = modules.join("@deepseek-ai");
        let package = |name: &str, version: &str| {
            std::fs::create_dir_all(scope.join(name)).expect("the package");
            let manifest = format!(r#"{{"version":"{version}"}}"#);
            std::fs::write(scope.join(name).join("package.json"), manifest).expect("manifest");
        };
        package(".dsh-iB1UbO7S", "0.3.0-rc.5");
        if let Some(new) = new {
            package("dsh", new);
        }
        std::fs::create_dir_all(&dir).expect("the shim directory");
        for shim in [".dsh-TX0Kc7MX", ".dsh.cmd-TfMO7Ckl", ".dsh.ps1-vxoCxZg0"] {
            std::fs::write(dir.join(shim), b"old").expect("a retired shim");
        }
        // The app's own marker, which only looks like one of npm's.
        std::fs::write(dir.join(".dsh-owns-pnpm"), b"").expect("the pnpm marker");
        (dir, scope.join("dsh"))
    }

    #[test]
    fn puts_back_the_dsh_an_interrupted_npm_set_aside() {
        for (name, new) in [("over", Some("0.4.0-rc.1")), ("bare", None)] {
            let scratch = Scratch::new(&format!("restore-{name}"));
            let (dir, home) = interrupted(&scratch, new);

            let aside = set_aside(&dir).expect("something to put back");
            aside.restore().expect("put back");

            assert_eq!(package_version(&home), Version::parse("0.3.0-rc.5").ok());
            assert!(dsh_on(std::slice::from_ref(&dir)));
            assert!(dir.join(".dsh-owns-pnpm").exists());
            assert!(set_aside(&dir).is_none(), "nothing is left to put back");
        }
    }

    /// Each of these may be half a dsh, or not npm's at all.
    #[test]
    fn leaves_alone_what_may_not_be_a_whole_dsh() {
        let scratch = Scratch::new("restore-same");
        let (dir, home) = interrupted(&scratch, Some("0.3.0-rc.5"));
        assert!(set_aside(&dir).is_none(), "the same version on both sides");
        std::fs::remove_file(home.join("package.json")).expect("removed");
        assert!(set_aside(&dir).is_none(), "no version on one side");

        let scratch = Scratch::new("restore-two");
        let (dir, home) = interrupted(&scratch, None);
        std::fs::create_dir_all(home.with_file_name(".dsh-AAAAAAAA")).expect("a second one");
        assert!(set_aside(&dir).is_none(), "two to choose between");

        let scratch = Scratch::new("restore-shim");
        let (dir, _) = interrupted(&scratch, None);
        let shim = if cfg!(windows) { "dsh.cmd" } else { "dsh" };
        std::fs::remove_file(retired(&dir, shim).expect("the shim")).expect("removed");
        assert!(set_aside(&dir).is_none(), "no shim to run it by");
    }

    #[test]
    fn tells_a_global_npm_install_from_other_nodes() {
        for line in [
            r#""D:\nodejs\node.exe" D:\nodejs\node_modules\npm\bin\npm-cli.js install -g --prefix=D:\nodejs @deepseek-ai/dsh@latest"#,
            r#""node.exe" "D:\nodejs/node_modules/npm/bin/npm-cli.js" update --global"#,
            "npm install @deepseek-ai/dsh@latest",
            "npm update",
        ] {
            assert!(installs_globally(line), "{line}");
        }
        for line in [
            r#""D:\nodejs\node.exe" D:\nodejs/node_modules/pnpm/bin/pnpm.cjs run dev"#,
            r#"node "D:\nodejs\node_modules\npm\bin\npm-cli.js" run dev"#,
            "node /usr/lib/node_modules/@deepseek-ai/dsh/lib/bin.js web",
            "npm run dev",
            "listed",
        ] {
            assert!(!installs_globally(line), "{line}");
        }
    }

    /// The real listing, so that a query that stopped working — and would
    /// quietly turn the restore off for good — is noticed.
    #[test]
    #[ignore = "lists this machine's processes; fails while an npm install is running"]
    fn the_process_listing_answers() {
        assert!(!npm_is_installing());
    }

    /// A directory of this test's own, gone again when the test ends. Both
    /// layouts below are built on disk, because what [`prefix_of`] answers is a
    /// question about which files are where.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let unique = format!("dsh-prefix-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a scratch directory under the temp dir");
            Self(dir)
        }

        /// An empty shim, and the package tree npm would have put beside it.
        fn install(&self, shim: &str, root: &str) -> PathBuf {
            let package = self.0.join(root).join("node_modules").join(PACKAGE);
            std::fs::create_dir_all(&package).expect("the package directory");
            std::fs::write(package.join("package.json"), b"{}").expect("the manifest");
            self.shim(shim)
        }

        fn shim(&self, shim: &str) -> PathBuf {
            let bin = self.0.join(shim);
            std::fs::create_dir_all(bin.parent().expect("the shim has a directory"))
                .expect("the shim directory");
            std::fs::write(&bin, b"").expect("the shim");
            bin
        }

        fn at(&self, path: &str) -> PathBuf {
            self.0.join(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Verbatim from a machine where the app reported no dsh: the marker was
    /// right about everything, and unreadable because of the three bytes in
    /// front of it.
    const MARKER: &str = concat!(
        "\u{feff}",
        r#"{
    "prefix":  "C:\\Users\\me\\AppData\\Local\\ai.deepseek.dsh.desktop\\node",
    "dsh":  "managed",
    "node":  "managed",
    "npmCli":  "C:\\Users\\me\\AppData\\Local\\ai.deepseek.dsh.desktop\\node\\node_modules\\npm\\bin\\npm-cli.js",
    "nodeExe":  "C:\\Users\\me\\AppData\\Local\\ai.deepseek.dsh.desktop\\node\\node.exe"
}"#
    );

    #[test]
    fn reads_a_marker_that_powershell_wrote_a_bom_onto() {
        let state = marker(MARKER);

        assert_eq!(
            state.prefix,
            Some(PathBuf::from(
                r"C:\Users\me\AppData\Local\ai.deepseek.dsh.desktop\node"
            ))
        );
        assert_eq!(
            state.node,
            Some(PathBuf::from(
                r"C:\Users\me\AppData\Local\ai.deepseek.dsh.desktop\node\node.exe"
            ))
        );
        assert!(state.npm.is_some(), "npm's entry point is recorded too");
    }

    #[test]
    fn reads_a_marker_without_one_the_same_way() {
        assert_eq!(
            marker(MARKER.trim_start_matches('\u{feff}')).prefix,
            marker(MARKER).prefix,
            "the BOM is the only difference between these two files"
        );
    }

    #[test]
    fn a_marker_that_is_not_json_leaves_the_search_to_the_path() {
        let state = marker("not json at all");

        assert!(state.prefix.is_none());
        assert!(state.node.is_none());
        assert!(state.npm.is_none());
    }

    #[test]
    fn takes_the_directory_a_windows_shim_sits_in() {
        let scratch = Scratch::new("windows");
        let shim = scratch.install("prefix/dsh.cmd", "prefix");

        assert_eq!(prefix_of(&shim), Some(scratch.at("prefix")));
    }

    #[test]
    fn takes_the_directory_above_a_unix_bin() {
        let scratch = Scratch::new("unix");
        let shim = scratch.install("prefix/bin/dsh", "prefix/lib");

        assert_eq!(prefix_of(&shim), Some(scratch.at("prefix")));
    }

    /// A version manager's shim, or a `DSH_BIN` pointing into a checkout: there
    /// is no global install around it for npm to replace.
    #[test]
    fn refuses_a_shim_with_no_package_around_it() {
        let scratch = Scratch::new("bare");
        let shim = scratch.shim("elsewhere/dsh");

        assert_eq!(prefix_of(&shim), None);
    }

    #[test]
    fn refuses_a_shim_at_the_root_of_the_filesystem() {
        assert_eq!(prefix_of(Path::new("/")), None);
    }

    /// The bug this pair is here for: npm's global shims are symlinks on every
    /// platform but Windows, and `is_file` follows them. A shim whose target is
    /// gone — a Node switched by a version manager, a half-removed global
    /// package — read as *absent*, so the app announced there was no pnpm and no
    /// dsh on a machine where both names were sitting in the prefix, then
    /// reinstalled over the top and reported the wrong cause when that failed.
    ///
    /// Unix-only because it is about symlink semantics; the Windows shim is a
    /// plain file and was never affected.
    #[cfg(unix)]
    #[test]
    fn finds_a_shim_whose_symlink_target_is_gone() {
        let scratch = Scratch::new("dangling");
        let target = scratch.at("lib/node_modules/pnpm/bin/pnpm.cjs");
        let link = scratch.at("bin/pnpm");
        std::fs::create_dir_all(link.parent().expect("the bin directory"))
            .expect("the bin directory");
        std::os::unix::fs::symlink(&target, &link).expect("the shim symlink");

        assert!(!target.exists(), "the target is deliberately absent");
        assert!(
            present(&link),
            "a dangling shim is still an entry npm left behind"
        );
        assert!(
            !executable(&link),
            "and it is exactly what cannot be run, which is what gets reported"
        );
    }

    /// The healthy Unix layout: a symlink to a real executable is both found and
    /// runnable, so nothing reinstalls over a working pnpm.
    #[cfg(unix)]
    #[test]
    fn accepts_a_shim_that_is_a_symlink_to_something_runnable() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new("linked");
        let target = scratch.shim("lib/node_modules/pnpm/bin/pnpm.cjs");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("the executable bit");

        let link = scratch.at("bin/pnpm");
        std::fs::create_dir_all(link.parent().expect("the bin directory"))
            .expect("the bin directory");
        std::os::unix::fs::symlink(&target, &link).expect("the shim symlink");

        assert!(present(&link));
        assert!(executable(&link));
    }

    /// A global bin that lost its executable bit fails to spawn with an error no
    /// clearer than the dangling case, so it is caught the same way.
    #[cfg(unix)]
    #[test]
    fn rejects_a_shim_without_its_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new("unreadable");
        let shim = scratch.shim("bin/pnpm");
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o644))
            .expect("the permissions");

        assert!(present(&shim), "it is there");
        assert!(!executable(&shim), "but it cannot be run");
    }

    /// A directory named `pnpm` on the search path is not the pnpm anybody wants
    /// to execute.
    #[test]
    fn ignores_a_directory_with_the_name_of_a_shim() {
        let scratch = Scratch::new("dir");
        let dir = scratch.at("bin/pnpm");
        std::fs::create_dir_all(&dir).expect("the directory");

        assert!(!present(&dir));
        assert!(!executable(&dir));
    }

    #[test]
    fn a_missing_path_is_neither_present_nor_executable() {
        let scratch = Scratch::new("absent");
        let nothing = scratch.at("bin/pnpm");

        assert!(!present(&nothing));
        assert!(!executable(&nothing));
    }

    /// npm writes its shim targets as relative paths, so the liveness test has
    /// to resolve them against the link's directory rather than this process's
    /// working directory — which would call a healthy shim dangling depending on
    /// where the app was started from.
    #[test]
    fn resolves_a_relative_symlink_target_against_the_link() {
        let link = Path::new("/usr/local/bin/pnpm");

        assert_eq!(
            resolve(link, Path::new("../lib/node_modules/pnpm/bin/pnpm.cjs")),
            Path::new("/usr/local/bin/../lib/node_modules/pnpm/bin/pnpm.cjs")
        );
        // An absolute target is already the answer.
        assert_eq!(
            resolve(link, Path::new("/opt/pnpm/bin/pnpm.cjs")),
            Path::new("/opt/pnpm/bin/pnpm.cjs")
        );
    }

    /// The same thing on disk: a relative link to a real file is not reported as
    /// broken, whatever the working directory is.
    #[cfg(unix)]
    #[test]
    fn a_relative_shim_to_a_real_target_is_not_broken() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new("relative");
        let target = scratch.shim("lib/node_modules/pnpm/bin/pnpm.cjs");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("the executable bit");

        let link = scratch.at("bin/pnpm");
        std::fs::create_dir_all(link.parent().expect("the bin directory"))
            .expect("the bin directory");
        std::os::unix::fs::symlink("../lib/node_modules/pnpm/bin/pnpm.cjs", &link)
            .expect("the relative shim symlink");

        let stored = std::fs::read_link(&link).expect("the target");
        assert!(stored.is_relative(), "npm stores a relative target");
        assert!(
            resolve(&link, &stored).exists(),
            "and it resolves to the real file"
        );
        assert!(present(&link) && executable(&link));
    }

    /// The prefix choice behind `--prefix`: the first candidate that can be
    /// written to wins, a nonexistent one is skipped rather than created, and
    /// nothing usable answers `None` so the caller falls back to its own prefix.
    ///
    /// This is what stops the macOS/Linux `EACCES`: pnpm goes where dsh already
    /// is when that is writable, and never into a `/usr` prefix chosen by npm.
    #[test]
    fn takes_the_first_prefix_it_can_write_to() {
        let scratch = Scratch::new("toolprefix");
        let good = scratch.at("writable");
        std::fs::create_dir_all(&good).expect("the writable prefix");

        // A prefix that is not there is not a candidate — even though its
        // ancestors are writable, which an unguarded `ancestors()` walk would
        // have accepted, sending npm off to build a tree nothing looks at. This
        // assertion is here because the first version of the code did exactly
        // that and this test caught it.
        let missing = scratch.at("no/such/prefix");

        assert_eq!(
            first_writable_prefix([Some(missing.clone()), Some(good.clone())]),
            Some(good.clone()),
            "an unusable candidate is skipped for the next one"
        );
        assert_eq!(
            first_writable_prefix([Some(good.clone()), Some(missing.clone())]),
            Some(good),
            "and the first usable one wins"
        );
        assert_eq!(
            first_writable_prefix([None, Some(missing)]),
            None,
            "nothing usable means the caller uses its own prefix"
        );
        assert_eq!(first_writable_prefix([]), None);
    }

    /// A prefix that exists but has no `lib/node_modules` yet is still usable —
    /// npm creates those itself. Rejecting it would push every fresh install
    /// into the fallback prefix and defeat the point of installing beside dsh.
    #[test]
    fn accepts_a_prefix_npm_has_not_filled_in_yet() {
        let scratch = Scratch::new("freshprefix");
        let fresh = scratch.at("fresh");
        std::fs::create_dir_all(&fresh).expect("an empty prefix");

        assert!(
            !package_root(&fresh).is_dir(),
            "the package root is deliberately absent"
        );
        assert_eq!(
            first_writable_prefix([Some(fresh.clone())]),
            Some(fresh),
            "an empty but writable prefix is where npm should go"
        );
    }

    /// The one definition both the search path and the `--prefix` install rely
    /// on. If these two ever disagree, a tool is installed into a directory
    /// nothing looks in — which is the failure `tool_prefix` exists to prevent,
    /// so it is pinned per platform rather than left to a `cfg!` written twice.
    #[test]
    fn puts_shims_where_npm_puts_them() {
        let prefix = Path::new("/some/prefix");

        if cfg!(windows) {
            assert_eq!(shim_dir(prefix), prefix);
        } else {
            assert_eq!(shim_dir(prefix), prefix.join("bin"));
        }
    }

    /// The probe behind the `EACCES` message: it answers for a directory that
    /// exists and refuses one that does not, so a fresh prefix is not reported as
    /// unwritable.
    #[test]
    fn probes_a_directory_it_can_write_to() {
        let scratch = Scratch::new("probe");

        assert!(writable(&scratch.0));
        assert!(!writable(&scratch.at("does/not/exist")));
    }

    /// What the write probe is aimed at, which is the directory npm replaces.
    #[test]
    fn puts_the_package_root_where_the_package_is() {
        let scratch = Scratch::new("root");
        scratch.install("prefix/bin/dsh", "prefix/lib");

        let prefix = scratch.at("prefix");
        assert_eq!(
            package_root(&prefix),
            prefix.join("lib").join("node_modules")
        );
        assert_eq!(
            package_root(&scratch.at("nothing-here")),
            scratch.at("nothing-here").join("node_modules")
        );
    }

    /// The codes a first install actually fails with each get a next step, and
    /// a failure nobody has a hint for gets none rather than a guess.
    #[test]
    fn a_known_npm_code_comes_with_something_to_try() {
        for code in [
            "ENOSPC",
            "EPERM",
            "EBUSY",
            "EACCES",
            "SELF_SIGNED_CERT_IN_CHAIN",
            "ETIMEDOUT",
            "ECONNRESET",
            "ENOTFOUND",
            "EINTEGRITY",
        ] {
            let message = format!("dsh 下载失败。 npm 报错 {code}：something");
            for windows in [true, false] {
                assert!(super::hint(&message, windows).is_some(), "no hint for {code}");
            }
        }

        let refused = "dsh 下载失败。 npm 报错 ETARGET：No matching version";
        assert!(super::hint(refused, true).is_none());
        assert!(super::hint("脚本退出码 1", true).is_none());
    }

    /// The codes a local failure comes with mean different things, and each has
    /// to be answered as itself: quitting dsh frees no disk space and grants no
    /// permission.
    #[test]
    fn a_local_failure_is_answered_as_what_it_is() {
        // Either language: which one `t!` answers in is the machine's.
        let says = |message: &str, windows, words: [&str; 2]| {
            let hint = super::hint(message, windows).expect("a hint");
            words.iter().any(|word| hint.contains(word))
        };
        let helper = "dsh-cua-windows";
        let permission = ["没有写入权限", "o permission to write"];

        assert!(says("npm 报错 EBUSY：rename C:\\x", true, [helper; 2]));
        assert!(says("npm 报错 EPERM：rename C:\\x", true, permission));
        assert!(says("npm 报错 EACCES：mkdir C:\\x", true, permission));
        assert!(!says("npm 报错 EACCES：mkdir C:\\x", true, [helper; 2]));
        // Whoever holds it having been found outranks what the code suggests.
        let held = "npm 报错 EACCES：rename C:\\x。占用它的是：dsh-cua-windows.exe(42)。";
        assert!(says(held, true, [helper; 2]));
        // A connection turned away, which shares a code with a directory.
        let blocked = "npm 报错：connect EACCES，连接被系统或防火墙拒绝了";
        assert!(says(blocked, true, ["防火墙", "firewall"]));
        assert!(!says(blocked, true, permission));

        // Not a helper, or a lock, that any other platform has.
        for code in ["EBUSY", "EPERM", "EACCES"] {
            assert!(!says(&format!("npm 报错 {code}：x"), false, [helper; 2]));
        }
    }

    /// The mirrors every Chinese tutorial hands out are not asked about, however
    /// they were typed; anything else still is.
    #[test]
    fn a_public_mirror_is_not_a_registry_of_ones_own() {
        assert!(super::is_public_mirror("https://registry.npmmirror.com/"));
        assert!(super::is_public_mirror("https://registry.npmmirror.com"));
        assert!(super::is_public_mirror("http://REGISTRY.NPMMIRROR.COM/"));
        assert!(super::is_public_mirror("https://registry.npm.taobao.org"));
        assert!(super::is_public_mirror("https://mirrors.cloud.tencent.com/npm/"));

        assert!(!super::is_public_mirror("https://npm.corp.example.com/"));
        assert!(!super::is_public_mirror("https://registry.npmmirror.com.evil.example/"));
        assert!(!super::is_public_mirror("https://mirrors.cloud.tencent.com/"));
    }

    /// The live mirrors on that list are the ones the scripts race. A mirror
    /// dropped from the scripts and left here would be a registry the app
    /// declines to ask about and then never measures.
    #[test]
    fn the_public_mirrors_are_the_ones_the_scripts_race() {
        for path in [
            concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.ps1"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.sh"),
        ] {
            let script = std::fs::read(path).expect("a readable bootstrap script");
            let script = String::from_utf8_lossy(&script);
            for mirror in super::PUBLIC_MIRRORS
                .iter()
                .filter(|mirror| !mirror.contains("taobao"))
            {
                assert!(
                    script.contains(&format!("https://{mirror}/")),
                    "{path} does not race {mirror}"
                );
            }
        }
    }

    /// `-Lang` carries `i18n::tag`, and both scripts have to take both of its
    /// answers — one they refused would fail every install in that language.
    #[test]
    fn both_scripts_take_the_languages_this_one_sends() {
        let read = |path: &str| {
            let bytes = std::fs::read(path).expect("a readable bootstrap script");
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let ps1 = read(concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.ps1"));
        let sh = read(concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/install-deps.sh"));

        assert!(ps1.contains("[ValidateSet('zh', 'en')]"));
        assert!(ps1.contains("[string] $Lang = 'zh'"));
        assert!(sh.contains("zh|en) UI_LANG=$2 ;;"));
        assert!(sh.contains("UI_LANG='zh'"));
    }

    /// What gets pasted into a chat: who, what failed, and the end of the log —
    /// the end, because npm's error block is the last thing it prints.
    #[test]
    fn diagnostics_carry_the_message_and_the_end_of_the_log() {
        let log: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        let text = super::report_text("dsh desktop 1.0 · windows x86_64", "it broke", Some(&log));

        assert!(text.starts_with("dsh desktop 1.0 · windows x86_64\n\nit broke\n"));
        assert!(text.contains("line 100"));
        assert!(text.contains("line 41"));
        assert!(!text.contains("line 40\n"));

        let bare = super::report_text("about", "it broke", None);
        assert!(!bare.contains("bootstrap.log"));
    }

    /// The command handed over for a dsh the app cannot update keeps the user
    /// on their release line.
    #[test]
    fn the_update_command_follows_the_channel() {
        assert_eq!(
            super::update_command(Channel::Rc.tag()),
            "npm install -g @deepseek-ai/dsh@latest"
        );
        assert_eq!(
            super::update_command(Channel::Alpha.tag()),
            "npm install -g @deepseek-ai/dsh@alpha"
        );
        assert_eq!(
            super::update_command(super::NEXT),
            "npm install -g @deepseek-ai/dsh@next"
        );
    }
}
