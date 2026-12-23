//! Profile plugins: listing what dsh can be extended with, and installing one
//! for a user who has no way to do it themselves.
//!
//! `dsh plugin --profile web <args…>` is a thin pnpm forwarder — it initializes
//! `$DSH_HOME/profiles/web`, runs `pnpm <args…>` in it, and reconciles the
//! `dsh.profile.bundles` list against what pnpm actually installed. Which means
//! installing a plugin needs three things on the machine: dsh, the Node under
//! it, and pnpm. This app already goes to some trouble to get the first two onto
//! a machine that has neither — and then leaves them where only it can reach
//! them, because it does not write to the user's PATH (see `dsh`). So a user who
//! arrived with no Node has a working dsh, no `dsh` command in their terminal,
//! and no way to type the command that would add a plugin to it.
//!
//! Hence this module. It runs that command with the paths the app resolved,
//! puts pnpm beside them when it is missing, and prints the whole thing onto a
//! panel drawn over whatever the window is showing (see `panel`). There is
//! nothing here the user could not have done in a terminal; the point is that
//! this user cannot open one that has dsh in it.
//!
//! ## The preset list
//!
//! `resources/preset-plugins.json` ships with the app and is the whole of what
//! the panel offers by name. Adding one is an edit to that file, not to this
//! module — which is the point: the list is going to move faster than the app,
//! and a plugin that turns out to be abandoned should be removable without a
//! release. Anything not on it goes in the panel's own text box, which passes
//! whatever is typed straight through to pnpm.
//!
//! Both strings the panel draws are written twice in that file: `name` and
//! `description` in Chinese, `nameEn` and `descriptionEn` beside them. The
//! English half is optional so that a new entry is offered before it has been
//! translated, and [`parse`] falls back to the Chinese one — which is why a
//! test refuses to let an entry whose Chinese half is actually Chinese ship
//! without the other.
//!
//! ## What is not automated
//!
//! pnpm 10 and later refuse to run a dependency's build scripts until the
//! package is listed under `allowBuilds` in the profile's `pnpm-workspace.yaml`,
//! and every `github:` plugin builds on install. dsh prints the exact key to
//! add; this module puts that output on screen verbatim and offers to open the
//! directory holding the file, rather than writing the key itself. Doing it
//! automatically would mean this app deciding, on the user's behalf and without
//! showing them, that a package downloaded from a repository may run code during
//! installation.
//!
//! The same reasoning does *not* extend to `minimumReleaseAge`, pnpm's cooldown
//! on newly published versions — but what follows from it depends on who the
//! cooldown is actually stopping, because pnpm re-verifies every entry in the
//! lockfile before it does anything at all.
//!
//! - A *removal* lifts it outright: taking a dependency out cannot install
//!   anything, so the check has nothing to protect there. See [`remove`].
//! - An *install* that the cooldown blocks over a package on the command line
//!   keeps the refusal. That is the check doing its job — stopping a freshly
//!   compromised version — and the user is told what it is rather than having
//!   it switched off for them.
//! - An install blocked *only* over lockfile entries nobody asked about lifts
//!   it too. A version pinned earlier (a plugin that updated itself) fails
//!   every later install until it ages out, over a package the user is not
//!   touching; refusing there protects nothing and strands the panel. See
//!   [`install`].

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use tauri::AppHandle;

/// The shim names and the three states one can be in, from the module that owns
/// finding them; see [`crate::dsh::DSH`]. Imported rather than requalified at
/// each of the five call sites below, so that the names this module asks about
/// are visibly the same ones the app resolves dsh with.
use crate::dsh::{Tool, DSH, PNPM};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The profile the app's `dsh web` boots, and so the one a plugin has to be
/// installed into to be part of what the window shows.
pub(crate) const PROFILE: &str = "web";

/// The list that ships with the app.
const PRESETS: &str = "preset-plugins.json";

/// The install running right now, if one is. Held so that quitting takes pnpm
/// down rather than leaving it writing into the profile with no owner.
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// The folder or `.tgz` last chosen with one of the panel's local buttons; see
/// [`pick_local`]. Kept here rather than sent to the page and back: the page
/// only ever says *whether* to install it, never *what*.
static PICKED: Mutex<Option<PathBuf>> = Mutex::new(None);

struct Running {
    child: Child,
    /// See [`crate::server::Job`]: the backstop for a crash or a force-kill.
    #[cfg(windows)]
    _job: Option<crate::server::Job>,
}

/// One entry of `resources/preset-plugins.json`.
///
/// Deserialized by hand out of `serde_json::Value` rather than with a derive,
/// because a single malformed entry should cost that entry and not the list: a
/// preset file shipped with a typo would otherwise leave the panel empty.
struct Preset {
    id: String,
    /// What is handed to pnpm: a registry name, or a `github:owner/repo`.
    spec: String,
    /// The name the package installs under, which is what the profile manifest
    /// records and so what "already installed" is decided against. Only a
    /// registry spec is its own name; a `github:` one resolves to whatever the
    /// repository's manifest declares, and nothing here can work that out
    /// without fetching it.
    package: String,
    /// What the panel calls it, in the language of the moment: `nameEn` where
    /// the file has one, `name` otherwise. A name that reads the same in both
    /// languages needs only the one field; anything written in Chinese needs
    /// both, or it stays Chinese in an English panel.
    name: String,
    /// The same two halves, `description` and `descriptionEn`.
    description: String,
    /// Which group of the panel it is drawn under. Free-form, because the panel
    /// decides what a group is called and in what order the groups come; an
    /// entry naming one the panel does not know falls in with the rest rather
    /// than disappearing. Defaults to `recommended`, so an entry written before
    /// there were groups still lands somewhere.
    section: String,
    /// Offered only on Windows — the one entry so far is a fix for a Windows
    /// failure, and listing it elsewhere is an invitation to install a no-op.
    windows_only: bool,
    /// Ticked when the panel opens.
    checked: bool,
    /// Drawn with a "fix" chip rather than the ordinary one.
    fix: bool,
    url: String,
}

fn presets(app: &AppHandle) -> Vec<Preset> {
    let Some(path) = preset_file(app) else {
        eprintln!("dsh-desktop: {PRESETS} is not where it should be; no presets to offer");
        return Vec::new();
    };

    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("dsh-desktop: could not read {}: {error}", path.display());
            return Vec::new();
        }
    };

    parse(&raw)
        .into_iter()
        .filter(|preset| !preset.windows_only || cfg!(windows))
        .collect()
}

/// The list as the file spells it, before the platform filter. Separate from
/// [`presets`] so the shipped file can be read by a test — a preset whose
/// `checked` is a string, or whose `id` is missing, is a mistake that only shows
/// up as a wrong-looking panel otherwise.
fn parse(raw: &str) -> Vec<Preset> {
    let parsed: serde_json::Value = match serde_json::from_str(raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("dsh-desktop: could not parse {PRESETS}: {error}");
            return Vec::new();
        }
    };

    let Some(entries) = parsed.as_array() else {
        eprintln!("dsh-desktop: {PRESETS} is not a list");
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            let text = |key: &str| entry.get(key)?.as_str().map(str::to_string);
            let flag = |key: &str| entry.get(key).and_then(serde_json::Value::as_bool) == Some(true);

            // One of a field's two halves, in the language of the moment. The
            // English one is optional: a preset that has not been translated
            // yet reads in Chinese rather than not at all. Nothing here is
            // settled at startup — `listing` builds this again every time the
            // panel opens, so a language switch reaches it on the next
            // opening, the way it reaches the panel's own labels.
            let half = |zh: &str, en: &str| {
                if crate::i18n::chinese() {
                    text(zh)
                } else {
                    text(en).or_else(|| text(zh))
                }
            };

            Some(Preset {
                package: text("package").or_else(|| text("id"))?,
                id: text("id")?,
                spec: text("spec")?,
                name: half("name", "nameEn")?,
                description: half("description", "descriptionEn").unwrap_or_default(),
                section: text("section")
                    .map(|section| section.trim().to_string())
                    .filter(|section| !section.is_empty())
                    .unwrap_or_else(|| "recommended".to_string()),
                windows_only: flag("windowsOnly"),
                checked: flag("checked"),
                fix: flag("fix"),
                url: text("url").unwrap_or_default(),
            })
        })
        .collect()
}

/// The spec prefix of a plugin that ships inside this app.
///
/// Not a scheme pnpm has ever heard of — it is resolved here, before pnpm sees
/// it, into the absolute path of a *persistent* copy under `$DSH_HOME`, not the
/// directory inside the application resources. pnpm records a local directory
/// as `link:`, and a link into `$INSTDIR` (or an AppImage's temporary mount)
/// outlives the files it points at the moment the app is uninstalled, moved, or
/// simply next launched from a new mount. See [`stage_bundled`].
const BUNDLED: &str = "bundled:";

/// Where a bundled plugin is copied before pnpm is allowed to see it.
///
/// Under `$DSH_HOME` rather than this app's own data directory: the profile
/// that links the copy lives there too, and a Windows uninstall that deletes
/// app data must not take the far end of that link with it.
fn staged_root() -> PathBuf {
    dsh_home().join(".dsh-desktop").join("bundled")
}

/// What pnpm is handed for one preset, which for all but [`BUNDLED`] is what
/// the file already says.
fn spec_for(app: &AppHandle, spec: &str) -> Result<String, String> {
    let Some(name) = spec.strip_prefix(BUNDLED) else {
        return Ok(spec.to_string());
    };

    let dir = stage_bundled(app, name)?;
    Ok(local_spec(&dir))
}

/// Copy a directory that ships inside the app out to [`staged_root`], and
/// answer with the copy's path.
///
/// This is the whole of the reason `bundled:` is not just "the path under
/// `resources/`". pnpm turns a local directory into a `link:`, and that link is
/// recorded in the user's profile — which is theirs and outlives this app.
/// Linking straight at the installation directory leaves:
///
/// - a dangling link after uninstall, on every platform that has no
///   `unlink-plugin` hook (macOS and Linux have none — see `install-deps.sh`);
/// - a dangling link after the user moves the install;
/// - a *permanently* dangling link under AppImage, whose mount path changes
///   every launch while `package.json` keeps recording the previous one.
///
/// The copy is under `$DSH_HOME`, beside the profile that uses it, so all three
/// go away. An app update that changes the plugin's files is handled by
/// re-running this on every launch that finds the plugin already installed —
/// see [`adopt`] — so the linked directory is refreshed from the new build.
///
/// Written into a sibling first and only then swapped in, so a failed copy
/// leaves yesterday's copy — and the link pointing at it — alone. A file
/// deleted from the plugin does not live on in the new copy, because the
/// destination is replaced rather than merged over.
fn stage_bundled(app: &AppHandle, name: &str) -> Result<PathBuf, String> {
    let source = bundled(app, name).ok_or_else(|| {
        t!(
            "{} 应该随这个应用一起装上的，但它不在安装目录里。重新安装一次应用能把它带回来。",
            "{} ships inside this app, and it is not in the installation directory. \
             Reinstalling the app puts it back.",
            name
        )
    })?;

    let dest = staged_root().join(name);
    let tmp = dest.with_file_name(format!("{name}.new"));

    if tmp.exists() {
        if let Err(error) = std::fs::remove_dir_all(&tmp) {
            return Err(t!(
                "无法清掉 {}：{error}",
                "could not clear {}: {error}",
                tmp.display()
            ));
        }
    }

    copy_tree(&source, &tmp).map_err(|error| {
        t!(
            "无法把 {} 拷到 {}：{error}",
            "could not copy {} to {}: {error}",
            source.display(),
            tmp.display()
        )
    })?;

    if dest.exists() {
        if let Err(error) = std::fs::remove_dir_all(&dest) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(t!(
                "无法更新 {} 里已有的插件副本：{error}",
                "could not replace the existing plugin copy in {}: {error}",
                dest.display()
            ));
        }
    }

    if let Err(rename_error) = std::fs::rename(&tmp, &dest) {
        // Same volume under `$DSH_HOME`, so rename should not be the one that
        // fails — but a leftover from a previous run that is not ours, or a
        // virus scanner holding the path, would. Copy the finished tree across
        // rather than leaving nothing at `dest`.
        copy_tree(&tmp, &dest).map_err(|error| {
            t!(
                "无法把 {} 挪到 {}：{error}（rename 也失败：{rename_error}）",
                "could not move {} into place at {}: {error} (rename failed too: {rename_error})",
                tmp.display(),
                dest.display()
            )
        })?;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    Ok(dest)
}

/// Recursive file copy, for the handful of files one bundled plugin is.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

/// The path a `link:` range names, or `None` when the range is not one.
fn link_target(range: &str) -> Option<PathBuf> {
    range.strip_prefix("link:").map(PathBuf::from)
}

/// Where the profile's dependency on [`SIGNAL`] points, if it is a local link
/// at all.
fn signal_link(app: &AppHandle) -> Option<PathBuf> {
    let range = dependencies_in(&profile_manifest(app))
        .into_iter()
        .find(|(name, _)| name == SIGNAL)?
        .1;
    link_target(&range)
}

/// Whether the profile's copy of [`SIGNAL`] has lost the files it points at.
///
/// True after an AppImage unmounts — the recorded mount is gone — and after an
/// older install that linked into this app was uninstalled or moved. False for
/// a healthy link, wherever it points: a developer's `dsh plugin add -w
/// ./plugin` is a valid link to their own checkout and is none of this
/// function's business. Same rule `Remove-BundledPlugin` in the bootstrap
/// script applies.
fn signal_link_is_gone(app: &AppHandle) -> bool {
    signal_link(app).is_some_and(|path| !path.exists())
}

/// Where a directory that ships with the app is: the staged resource, or the
/// one in the source tree when this is a `tauri dev` build that has never been
/// bundled. Same two places and same order as [`preset_file`].
///
/// The two names line up on purpose: `scripts/bundle-runtime.mjs` stages the
/// repository's `plugin/` as `resources/plugin`, so one preset spec addresses
/// both. What pnpm is given is never this path — [`stage_bundled`] copies it
/// out first. Editing the plugin against a running dsh is `dsh plugin add -w
/// ./plugin`, which is a link to the working tree.
fn bundled(app: &AppHandle, name: &str) -> Option<PathBuf> {
    if let Some(staged) = crate::dsh::resources(app).map(|dir| dir.join(name)) {
        if staged.is_dir() {
            return Some(staged);
        }
    }

    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .join(name);
    source.is_dir().then_some(source)
}

/// A local directory as pnpm has to receive it.
///
/// The quotes on Windows are load-bearing. `dsh plugin` forwards its arguments
/// to pnpm through Node's `spawnSync(…, { shell: true })`, and Node does not
/// quote when it does that — it joins the arguments with spaces and hands the
/// one string to `cmd.exe`. The app installs to `C:\Program Files\…` by
/// default, so an unquoted spec arrives at pnpm as *two* arguments, and what
/// pnpm does with them is not fail: it installs two dependencies named after
/// the halves (`Program`, `plugin`), warns that neither declares a bundle, and
/// exits 0. Measured, both halves — and Rust's own escaping on the way out
/// carries the quotes through intact rather than eating them.
///
/// Nothing to quote anywhere else: off Windows there is no shell in the path,
/// and a quote would become part of the filename.
///
/// And not even on Windows unless there is a space to protect. dsh 0.2 hands
/// pnpm its arguments through `execa` without a shell, so a quote is no longer
/// eaten on the way: it arrives as part of the spec, which then reads as a
/// relative path — `profiles\web\"C:\…"` — and the install finds nothing
/// there. The staged copy lives under `$DSH_HOME` rather than Program Files
/// now, so the path has a space only where the user's home does, and that one
/// case still needs the quotes on an older dsh and still breaks on a newer one.
fn local_spec(dir: &Path) -> String {
    let path = dir.display().to_string();
    if cfg!(windows) && path.contains(char::is_whitespace) {
        format!("\"{path}\"")
    } else {
        path
    }
}

/// Where the shipped list is: the bundled resource, or the one in the source
/// tree when this is a `tauri dev` build that has never been bundled.
fn preset_file(app: &AppHandle) -> Option<PathBuf> {
    if let Some(bundled) = crate::dsh::resources(app).map(|dir| dir.join(PRESETS)) {
        if bundled.is_file() {
            return Some(bundled);
        }
    }

    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join(PRESETS);
    source.is_file().then_some(source)
}

/// The presets and their state, as the panel's `dshPlugins` hook wants them.
/// See `dist/index.html`.
pub fn listing(app: &AppHandle, behind: &[(String, String, String)]) -> String {
    let presets = presets(app);
    // One read and one parse for both questions below. They used to be a call
    // apiece, each opening the profile manifest for itself — and pnpm is free
    // to rewrite that directory between two reads of it, which would build the
    // list of what can go in and the list of what is in out of two different
    // files.
    let manifest = profile_manifest(app);
    let installed = installed_in(&manifest);

    // A preset already on the machine is not something to offer again; it is
    // listed below instead, where it can be taken off.
    let entries: Vec<serde_json::Value> = presets
        .iter()
        .filter(|preset| !installed.contains(&preset.package))
        .map(|preset| {
            // Only a preset that ships inside the app has a package on this
            // machine to take a picture out of before it is installed. The
            // rest are drawn with the one [`refresh_icons`] last fetched out of
            // their published package, and only an entry with neither — never
            // fetched, or offline since the first launch — gets the panel's
            // lettered tile.
            let icon = preset
                .spec
                .strip_prefix(BUNDLED)
                .and_then(|name| bundled(app, name))
                .and_then(|dir| own(&dir).icon)
                .or_else(|| cached_icon(app, &preset.package));
            serde_json::json!({
                "id": preset.id,
                "name": preset.name,
                "icon": icon,
                // Beside the name on the card. The names are translated now,
                // so the card no longer says anywhere what it is about to put
                // on the machine — the row on the installed list carries the
                // package name for the same reason.
                "package": preset.package,
                "description": preset.description,
                "section": preset.section,
                "url": preset.url,
                "fix": preset.fix,
                "checked": preset.checked,
            })
        })
        .collect();

    // What pnpm put there, which is the whole of what it can take away again.
    // Carrying the preset's own label where the list knows one, so a plugin
    // reads the same on the way out as it did on the way in — and, for the
    // same reason, everything else its card is drawn out of. The panel draws
    // one kind of card for both halves of this listing: an installed plugin
    // keeps the description, the repository and the section it had while it
    // was still something to install. A plugin the shipped list has never
    // heard of has none of the three, and gets what the package says about
    // itself instead; see [`own`].
    let modules = profile_dir(app).join("node_modules");
    let held: Vec<serde_json::Value> = holdings(&manifest)
        .into_iter()
        .map(|(name, version, stale)| {
            let preset = presets.iter().find(|preset| preset.package == name);
            let own = own(&modules.join(&name));
            let label = preset
                .map(|preset| preset.name.clone())
                .or(own.title)
                .unwrap_or_else(|| name.clone());
            serde_json::json!({
                "name": name,
                "label": label,
                "icon": own.icon,
                "version": version,
                // What residue is, in place of whatever the shipped list says
                // the package does. A card reading "插件市场" with a red chip on
                // it and the description it has always had explains nothing;
                // the fact worth having is why it is on the list twice.
                "description": if stale {
                    t!(
                        "这一条还挂在 profile 的层列表上，但它已经不是依赖了 —— \
                         上次装或卸插件没收尾留下的。勾上卸载就能清掉，不会动到别的插件。",
                        "This is still on the profile's layer stack but is no longer a \
                         dependency — residue from a plugin change that did not finish. \
                         Tick it and remove to clear it; nothing else is touched."
                    )
                    .to_string()
                } else {
                    preset
                        .map(|preset| preset.description.clone())
                        .filter(|description| !description.is_empty())
                        .or(own.description)
                        .unwrap_or_default()
                },
                "url": preset.map(|preset| preset.url.as_str()),
                "section": preset.map(|preset| preset.section.as_str()),
                // Drawn with a chip of its own, and worth the extra field: a
                // card the user is told is residue reads differently from one
                // that says a plugin is working.
                "stale": stale,
                // Only where there is one, so the card can draw the button on
                // the presence of the field rather than on a comparison of its
                // own. Residue is never in `behind` — it is not a dependency,
                // so pnpm does not report it — and neither is a `link:` or a
                // `file:`, which have no release to be behind of.
                "update": behind
                    .iter()
                    .find(|(package, _, _)| package == &name)
                    .map(|(_, from, to)| serde_json::json!({ "from": from, "to": to })),
            })
        })
        .collect();

    serde_json::json!({
        "presets": entries,
        "installed": held,
        "directory": profile_dir(app),
    })
    .to_string()
}

/// How long the update check may take before it is given up on.
///
/// Two seconds on a profile with five plugins and a registry that answers. The
/// budget is for the one that does not: pnpm reaches the network here, and
/// behind a proxy that black-holes the connection it will sit there — the same
/// reason `dsh::CHECK_TIMEOUT` exists. Nothing waits on this, so a generous
/// number costs nothing but a thread; what it buys is not leaving a pnpm behind.
const OUTDATED_TIMEOUT: Duration = Duration::from_secs(30);

/// Which installed plugins have a newer release, as `(name, installed, latest)`.
///
/// `dsh plugin --profile web outdated`, forwarded to `pnpm outdated` in the
/// profile the way every other command in this module is. Asked of pnpm rather
/// than of the registry directly, because pnpm is what an update would run:
/// it reads the same `.npmrc`, the same lockfile and the same ranges, so what
/// it calls outdated is what updating would actually change. A registry query
/// of our own would be a second opinion with no bearing on the install.
///
/// `--no-table` because the table form is drawn with box characters and padded
/// columns; the list form is two lines an entry — the name, then `old => new`.
///
/// Three things this deliberately does not report. A `link:` or `file:`
/// dependency has no release to be behind of, and pnpm leaves both out on its
/// own — which is what keeps the bundled signal plugin from ever growing an
/// update button. And residue, which is not a dependency at all, is not in
/// pnpm's answer either.
///
/// `None` when there is no answer: no dsh, or a pnpm that would not start or
/// did not finish in time. Output in a shape this does not recognise is an
/// answer, and an empty one. Either way the panel draws no update buttons, which
/// is exactly what it did before there were any; the difference is for the
/// titlebar's mark, which a check that never got through should not clear.
fn outdated(app: &AppHandle) -> Option<Vec<(String, String, String)>> {
    let dsh = crate::dsh::current(app)?;

    let mut command = Command::new(&dsh.bin);
    command.args(["plugin", "--profile", PROFILE, "outdated", "--no-table"]);
    crate::dsh::apply_path(app, &mut command);

    captured(command, OUTDATED_TIMEOUT).map(|printed| parse_outdated(&printed))
}

/// What the latest update check to finish found, under the number it was
/// started with; see [`check_updates`].
static BEHIND: Mutex<(u64, Vec<(String, String, String)>)> = Mutex::new((0, Vec::new()));

/// Numbers the checks in the order they started.
static CHECKS: AtomicU64 = AtomicU64::new(0);

/// Ask [`outdated`], and keep the answer for the titlebar's mark.
///
/// Checks overlap — one when dsh comes up, one when the panel opens, one after
/// every change it makes — and the network decides which finishes first. So an
/// answer is only kept when no check started after it has already been kept:
/// a slow one from before an update must not put the mark back for the version
/// that update just installed.
pub fn check_updates(app: &AppHandle) -> Option<Vec<(String, String, String)>> {
    let ticket = CHECKS.fetch_add(1, Ordering::SeqCst) + 1;
    let behind = outdated(app)?;

    if let Ok(mut kept) = BEHIND.lock() {
        if ticket > kept.0 {
            *kept = (ticket, behind.clone());
        }
    }
    Some(behind)
}

/// The whole of what the last kept check found behind, for a redraw that is
/// not itself an update check to keep the update marks on the cards; see
/// `refresh_preset_icons` in `main`.
pub fn behind() -> Vec<(String, String, String)> {
    BEHIND.lock().map(|kept| kept.1.clone()).unwrap_or_default()
}

/// The names of the plugins the last kept check found behind.
pub fn updates_waiting() -> Vec<String> {
    BEHIND
        .lock()
        .map(|kept| kept.1.iter().map(|(name, _, _)| name.clone()).collect())
        .unwrap_or_default()
}

/// Run `command` and take its stdout, whatever it exits with.
///
/// The exit code is deliberately not consulted. `pnpm outdated` answers 1 when
/// it *found* something — which is the whole of what this is for — and dsh
/// prints a line of its own about pnpm having "failed" behind it. Reading
/// either as an error would throw away the answer at exactly the moment there
/// is one.
///
/// `None` only for a command that would not start, or one still running when
/// the deadline passed; that one is killed rather than left behind.
fn captured(mut command: Command, timeout: Duration) -> Option<String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Both npm and pnpm turn colour off for a pipe on their own. This is for
        // the one that decides otherwise: an escape sequence would be parsed as
        // part of a package name and drawn as line noise on a card.
        .env("NO_COLOR", "1");

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    // Tied to the app the way an install is: a panel opened and the app quit
    // straight after left this dsh and the pnpm under it running.
    #[cfg(unix)]
    crate::server::group_leader(&mut command);

    // Never beside an install: `outdated` is a plugin command too, and dsh
    // re-syncs the profile's manifest after it from what it read at the start —
    // over whatever the install wrote meanwhile. Checked and listed under the
    // install's own lock, so `run` either sees this check or this sees it.
    let (generation, mut child) = {
        let running = RUNNING.lock().unwrap();
        if running.is_some() {
            return None;
        }
        // Read under the lock `run` cancels under, so only a cancel that lands
        // after this check is listed can change it.
        let generation = CHECKS_CANCELLED.load(Ordering::SeqCst);
        let child = crate::server::tethered(command).ok()?;
        CHECKING.lock().unwrap().push(child.id());
        (generation, child)
    };
    #[cfg(windows)]
    let _job = crate::server::Job::hold(&child);
    let pid = child.id();
    let forget = || CHECKING.lock().unwrap().retain(|&other| other != pid);
    let Some(mut stdout) = child.stdout.take() else {
        forget();
        crate::server::kill_tree(&mut child);
        return None;
    };

    // Drained on a thread of its own: a child that fills the pipe would block on
    // the write while this blocked on the exit, and nothing would break the tie.
    let reader = std::thread::spawn(move || {
        let mut printed = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut printed);
        printed
    });

    let deadline = std::time::Instant::now() + timeout;
    loop {
        // Reaped and taken off the list under one lock: see [`stop_checks`].
        let waited = {
            let mut checking = CHECKING.lock().unwrap();
            let waited = child.try_wait();
            if !matches!(waited, Ok(None)) {
                checking.retain(|&other| other != pid);
            }
            waited
        };
        match waited {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                forget();
                crate::server::kill_tree(&mut child);
                return None;
            }
            Err(_) => return None,
        }
    }

    let printed = reader.join().ok()?;
    // Killed by an install starting: what it printed is half an answer, and
    // an empty list kept as the latest would clear the update marks.
    if CHECKS_CANCELLED.load(Ordering::SeqCst) != generation {
        return None;
    }
    Some(String::from_utf8_lossy(&printed).into_owned())
}

/// The update checks running now, by pid; see [`captured`].
static CHECKING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Bumped each time [`stop_checks`] kills the checks in flight, so each can tell
/// that it was.
static CHECKS_CANCELLED: AtomicU64 = AtomicU64::new(0);

/// Kill every update check in flight. Called by [`run`] with the install's slot
/// already claimed, so no new one can start behind it.
///
/// Under [`CHECKING`]'s lock, which every reap of a check also takes, so no pid
/// here has been handed back to the system yet.
fn stop_checks() {
    let mut checking = CHECKING.lock().unwrap();
    if checking.is_empty() {
        return;
    }
    CHECKS_CANCELLED.fetch_add(1, Ordering::SeqCst);
    for pid in checking.drain(..) {
        crate::server::kill_tree_by_pid(pid);
    }
}

/// Pull `(name, installed, latest)` out of what `pnpm outdated --no-table`
/// prints: a package name on one line, `1.45.1 => 1.47.0` on the next.
///
/// Written to ignore everything it does not recognise rather than to reject the
/// whole answer, because the output has a line in it that is nobody's entry —
/// dsh appends its own "pnpm failed in profile directory" when pnpm exits 1,
/// which is every run that found something. A name is only taken when the line
/// after it is an arrow line, so that trailing line cannot become a plugin.
fn parse_outdated(printed: &str) -> Vec<(String, String, String)> {
    let lines: Vec<&str> = printed.lines().map(str::trim).collect();
    let mut behind = Vec::new();

    for (at, line) in lines.iter().enumerate() {
        let Some((from, to)) = line.split_once("=>") else {
            continue;
        };
        let (from, to) = (from.trim(), to.trim());
        if from.is_empty() || to.is_empty() {
            continue;
        }

        // The name is the line above, and it has to be one: a blank line, or
        // another arrow, means this is not an entry in the shape expected.
        let Some(name) = at.checked_sub(1).and_then(|above| lines.get(above)) else {
            continue;
        };
        if name.is_empty() || name.contains("=>") {
            continue;
        }

        // Both halves have to be versions, and the right way round. pnpm puts
        // other things in the second column: `Deprecated` when the latest
        // release is deprecated — printed even when it is the very version
        // installed, so a current plugin grew an "Update to Deprecated" button
        // that ran `pnpm add name@Deprecated` — and `missing` in the first.
        // And a registry mirror that lags behind can name a `latest` older
        // than what is installed. None of those is an update.
        match (semver::Version::parse(from), semver::Version::parse(to)) {
            (Ok(old), Ok(new)) if new > old => {}
            _ => continue,
        }

        behind.push((name.to_string(), from.to_string(), to.to_string()));
    }

    behind
}

/// The profile manifest, read and parsed once.
///
/// `Value::Null` for a profile that is not there yet, or a manifest that is not
/// JSON — which both readers below answer as an empty profile, the same as the
/// separate reads they replaced did.
fn profile_manifest(app: &AppHandle) -> serde_json::Value {
    std::fs::read_to_string(profile_dir(app).join("package.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// What pnpm was asked to install: every dependency, with the range recorded.
///
/// `dsh.profile.bundles` is deliberately not read here, though [`installed_in`]
/// reads both: `@deepseek-ai/dsh-base` and `@deepseek-ai/dsh-web-app` are on
/// that list and are not plugins. Offering to remove the profile's own
/// foundation would be offering to break it — which is what [`holdings`],
/// which does read both, has [`IN_BOX`] for.
fn dependencies_in(manifest: &serde_json::Value) -> Vec<(String, String)> {
    manifest
        .get("dependencies")
        .and_then(serde_json::Value::as_object)
        .map(|deps| {
            deps.iter()
                .map(|(name, range)| {
                    (name.clone(), range.as_str().unwrap_or_default().to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Everything the panel may offer to take out, with the range pnpm recorded and
/// whether the entry is residue rather than a plugin.
///
/// `dependencies` is what pnpm installed and the whole of what `dsh plugin
/// remove` can act on. The layer stack carries a second, smaller set: a name
/// dsh still loads on every boot that is no longer a dependency at all. That
/// state is reachable — see [`audit`] for the line in dsh that leaves it — and
/// reading `dependencies` alone made it invisible here and unremovable in
/// [`remove`], while [`installed_in`] went on counting it as installed and so
/// kept the matching preset off the offered half too. A plugin that is in the
/// profile twice over and listed nowhere is the shape of a user reinstalling
/// the app, which is what this is for.
///
/// The residue half carries no range because there is no dependency to have
/// recorded one.
fn holdings(manifest: &serde_json::Value) -> Vec<(String, String, bool)> {
    let mut held: Vec<(String, String, bool)> = dependencies_in(manifest)
        .into_iter()
        .map(|(name, range)| (name, range, false))
        .collect();

    for name in bundles_in(manifest) {
        if name.starts_with(IN_BOX) {
            continue;
        }
        if held.iter().any(|(held, _, _)| held == &name) {
            continue;
        }
        held.push((name, String::new(), true));
    }

    held
}

/// What the profile manifest says is in it.
///
/// Both halves of it: `dependencies` is what pnpm installed, and
/// `dsh.profile.bundles` is the layer stack dsh reconciled out of that — a
/// plugin is in the first and, once dsh has seen it declare `dsh.bundle`, the
/// second. Reading both means an entry matches whichever name it went in under.
fn installed_in(manifest: &serde_json::Value) -> HashSet<String> {
    let dependencies = manifest
        .get("dependencies")
        .and_then(serde_json::Value::as_object)
        .map(|deps| deps.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();

    dependencies.into_iter().chain(bundles_in(manifest)).collect()
}

/// The layer stack, in the order dsh composes it.
fn bundles_in(manifest: &serde_json::Value) -> Vec<String> {
    manifest
        .pointer("/dsh/profile/bundles")
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// What a plugin says about itself, out of the package it installed as.
///
/// The shipped list only speaks for the handful of presets on it. Anything
/// else in the profile — whatever the market put there, or `dsh plugin add`
/// in a terminal — used to be drawn as its bare package name with nothing
/// under it, though most of them say what they are: `locale/<lang>.json`
/// carries the `meta.title` and `meta.description` dsh's own plugin list reads,
/// and the manifest's `icon` names the picture that goes with them.
#[derive(Default)]
struct Own {
    title: Option<String>,
    description: Option<String>,
    /// A `data:` URL, so the panel can draw it without a fetch into a page
    /// whose network this app does not own; see `controls::lucide`.
    icon: Option<String>,
}

/// The most an icon may weigh and still be drawn. Every one installed today is
/// under a kilobyte; the listing is sent into the page whole each time the
/// panel opens, and a plugin that ships a photograph as its icon should cost
/// that plugin its picture rather than every card a slower panel.
const ICON_LIMIT: u64 = 64 * 1024;

/// [`Own`] for the package installed at `dir`. Empty for a directory that is
/// not there, which is what residue's always is.
fn own(dir: &Path) -> Own {
    let read = |path: PathBuf| -> Option<serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let Some(manifest) = read(dir.join("package.json")) else {
        return Own::default();
    };

    // The language of the moment first, the other one after it, the way a
    // preset's two halves fall back; see `parse`. The manifest's own
    // description is English by convention, so it comes before the Chinese
    // locale in an English panel and after it in a Chinese one.
    let locale = |lang: &str| read(dir.join("locale").join(format!("{lang}.json")));
    let (first, second) = if crate::i18n::chinese() {
        (locale("zh"), locale("en"))
    } else {
        (locale("en"), locale("zh"))
    };
    let said = |file: &Option<serde_json::Value>, key: &str| {
        let text = file.as_ref()?.get("meta")?.get(key)?.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_string())
    };
    let summary = || {
        let text = manifest.get("description")?.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_string())
    };

    Own {
        title: said(&first, "title").or_else(|| said(&second, "title")),
        description: if crate::i18n::chinese() {
            said(&first, "description")
                .or_else(|| said(&second, "description"))
                .or_else(summary)
        } else {
            said(&first, "description")
                .or_else(summary)
                .or_else(|| said(&second, "description"))
        },
        icon: manifest
            .get("icon")
            .and_then(serde_json::Value::as_str)
            .and_then(|path| icon(dir, path)),
    }
}

/// The picture the manifest's `icon` names, as a `data:` URL.
///
/// Only from inside the package: the path is the plugin's to write, and a
/// `../../` out of it is a file on the user's disk being read into a page.
/// Only the image types an `<img>` draws, so the panel never needs anything but
/// one — which is also what keeps a script inside an SVG from running.
fn icon(dir: &Path, path: &str) -> Option<String> {
    image_kind(path)?;
    // Both resolved, so a `link:` dependency — a junction, for the bundled
    // plugin — is compared where it actually is.
    let root = dir.canonicalize().ok()?;
    let file = root.join(path).canonicalize().ok()?;
    if !file.starts_with(&root) || std::fs::metadata(&file).ok()?.len() > ICON_LIMIT {
        return None;
    }

    data_url(path, &std::fs::read(&file).ok()?)
}

/// The type an `<img>` is told the picture at `path` is, by its extension;
/// `None` for anything that is not one of the four it is allowed to be.
fn image_kind(path: &str) -> Option<&'static str> {
    Some(
        match Path::new(path).extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            _ => return None,
        },
    )
}

/// `bytes` as a `data:` URL of the kind `path` names, under the same type and
/// size rules wherever the bytes came from — a package on disk, or one fetched
/// before it is installed; see [`refresh_icons`].
fn data_url(path: &str, bytes: &[u8]) -> Option<String> {
    let kind = image_kind(path)?;
    if bytes.len() as u64 > ICON_LIMIT {
        return None;
    }

    use base64::Engine as _;
    Some(format!(
        "data:{kind};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// Where the icons [`refresh_icons`] fetched are kept between launches: one
/// file per package, holding the `data:` URL the panel is handed. In the app's
/// own data directory rather than `$DSH_HOME`, because nothing but this app
/// reads them and an uninstall should take them along.
fn icon_cache(app: &AppHandle) -> Option<PathBuf> {
    Some(crate::dsh::app_dir(app)?.join("preset-icons"))
}

/// The cache file for `package`. A scoped name's `/` would be a directory, so
/// it is spelled out of the way; `@` is legal on every filesystem.
fn icon_cache_file(cache: &Path, package: &str) -> PathBuf {
    cache.join(format!("{}.txt", package.replace('/', "__")))
}

/// The last icon fetched for `package`, if there is one. Checked on the way
/// back in, so a file that is not what this module wrote is never put into the
/// page.
fn cached_icon(app: &AppHandle, package: &str) -> Option<String> {
    let text = std::fs::read_to_string(icon_cache_file(&icon_cache(app)?, package)).ok()?;
    let text = text.trim();
    let ok = ["image/svg+xml", "image/png", "image/jpeg", "image/webp"]
        .iter()
        .any(|kind| text.starts_with(&format!("data:{kind};base64,")));
    ok.then(|| text.to_string())
}

/// The CDNs that serve one file out of a published npm package by path, in the
/// order they are tried. A registry only hands out whole tarballs; these three
/// read the same tarball and answer with the single file. npmmirror's own
/// equivalent is not here: it only serves packages on a whitelist, and none of
/// the presets are on it.
const PACKAGE_CDNS: [&str; 3] = [
    "https://cdn.jsdelivr.net/npm/",
    "https://fastly.jsdelivr.net/npm/",
    "https://unpkg.com/",
];

/// How long one request to one CDN may take before the next CDN is tried.
const ICON_PATIENCE: Duration = Duration::from_secs(8);

/// Fetch, out of each preset's published package, the icon its manifest names
/// — the same picture [`own`] reads once the package is installed — and keep
/// it in [`icon_cache`] for [`listing`] to draw.
///
/// Fetched again every time the panel opens, rather than once: an icon a
/// plugin changes in a release then reaches the card without this app having
/// to know, which is the whole point of reading it out of the package instead
/// of shipping a copy. Only for presets not yet installed and not bundled —
/// the rest already have their package on the machine to read.
///
/// What a failure leaves is the previous cache, so a launch offline draws
/// yesterday's pictures. A package that no longer names an icon has its cached
/// one removed. Answers whether any cached icon changed, which is whether the
/// open panel is worth redrawing.
///
/// Blocking: call it on a thread of its own.
pub fn refresh_icons(app: &AppHandle) -> bool {
    let Some(cache) = icon_cache(app) else {
        return false;
    };
    let installed = installed_in(&profile_manifest(app));
    let packages: Vec<String> = presets(app)
        .into_iter()
        .filter(|preset| !preset.spec.starts_with(BUNDLED))
        .filter(|preset| !installed.contains(&preset.package))
        .map(|preset| preset.package)
        .collect();
    if packages.is_empty() {
        return false;
    }

    // See `remote::patch::fetch`: reqwest on `rustls-no-provider` panics on
    // building a client unless a provider is installed. `Err` is "already".
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Ok(client) = reqwest::Client::builder().timeout(ICON_PATIENCE).build() else {
        return false;
    };

    let fetched: Vec<(String, Option<Option<String>>)> = tauri::async_runtime::block_on(async {
        // All at once: each one is two requests to a CDN that can take
        // seconds, and the presets have nothing to wait on each other for.
        let tasks: Vec<_> = packages
            .into_iter()
            .map(|package| {
                let client = client.clone();
                tauri::async_runtime::spawn(async move {
                    let icon = fetch_icon(&client, &package).await;
                    (package, icon)
                })
            })
            .collect();
        let mut out = Vec::new();
        for task in tasks {
            if let Ok(done) = task.await {
                out.push(done);
            }
        }
        out
    });

    if std::fs::create_dir_all(&cache).is_err() {
        return false;
    }
    let mut changed = false;
    for (package, icon) in fetched {
        let file = icon_cache_file(&cache, &package);
        match icon {
            // Unreachable from every CDN: keep what is there.
            None => {}
            Some(None) => {
                if file.exists() && std::fs::remove_file(&file).is_ok() {
                    changed = true;
                }
            }
            Some(Some(url)) => {
                let same = std::fs::read_to_string(&file).is_ok_and(|old| old.trim() == url);
                if !same && std::fs::write(&file, &url).is_ok() {
                    changed = true;
                }
            }
        }
    }
    changed
}

/// One package's icon, from the first CDN that answers.
///
/// `None` is no answer from any of them — the network, not the package.
/// `Some(None)` is an answer: the package names no icon, or one this panel
/// would not draw.
async fn fetch_icon(client: &reqwest::Client, package: &str) -> Option<Option<String>> {
    for cdn in PACKAGE_CDNS {
        let Some(manifest) = fetch_bytes(client, &format!("{cdn}{package}@latest/package.json")).await
        else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&manifest) else {
            continue;
        };
        let Some(path) = manifest.get("icon").and_then(serde_json::Value::as_str) else {
            return Some(None);
        };
        // A URL path, not a file: but the same rule as on disk, that the icon
        // is a file inside the package and nothing the manifest reaches out to.
        let path = path.trim_start_matches("./");
        if path.starts_with('/') || path.split(['/', '\\']).any(|part| part == "..") {
            return Some(None);
        }
        if image_kind(path).is_none() {
            return Some(None);
        }
        // Pinned to the version the manifest came from, so a release published
        // between the two requests cannot pair one version's manifest with
        // another's picture.
        let version = manifest
            .get("version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("latest");
        let Some(bytes) = fetch_bytes(client, &format!("{cdn}{package}@{version}/{path}")).await
        else {
            continue;
        };
        return Some(data_url(path, &bytes));
    }
    None
}

/// One GET's body, or `None` for anything but a 2xx with a body under
/// [`ICON_LIMIT`] — the manifest is held to the same cap, which every real one
/// is far under.
async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let answer = client.get(url).send().await.ok()?.error_for_status().ok()?;
    if answer.content_length().is_some_and(|size| size > ICON_LIMIT) {
        return None;
    }
    let body = answer.bytes().await.ok()?;
    (body.len() as u64 <= ICON_LIMIT).then(|| body.to_vec())
}

/// The scope dsh's own in-box bundles are named in.
///
/// A profile's layer stack is born with names that were never dependencies —
/// `@deepseek-ai/dsh-base` and `@deepseek-ai/dsh-web-app` for the `web`
/// template dsh ships today. dsh's own reconcile protects them by never taking
/// out a name that has not been a dependency: it has the manifest as it was
/// before pnpm ran, so it can tell an in-box bundle from one a user installed.
/// [`audit`] has only the manifest as it stands, so the same protection has to
/// be written down here.
///
/// Written as the scope rather than as a copy of that pair, because the pair is
/// not a constant this app can hold. dsh's `PROFILE_TEMPLATES` is what a
/// profile is born from and dsh normalizes an existing profile's tuple to it
/// across its own versions, so a dsh update is free to put a third in-box name
/// on a stack this app is about to read.
///
/// And the other two guards would not catch that name. It is not a dependency,
/// and it is not under the profile's `node_modules` either: dsh's
/// `resolveBundleDir` tries the dsh installation's anchor first and the
/// profile's second, so every in-box bundle resolves out of dsh's own tree —
/// which is exactly where this scope is, and where nothing pnpm installs into a
/// profile on a user's behalf ever is.
///
/// What it costs is residue whose package happens to be in this scope, which
/// [`audit`] leaves alone rather than guess about. That is a repair not done,
/// on a state that is already rare; the other way round is this app deleting a
/// layer the user's dsh needs, on every launch, over a dsh update it has never
/// heard of.
const IN_BOX: &str = "@deepseek-ai/";

/// Take out of `dsh.profile.bundles` every name the profile can no longer load,
/// and answer with what went.
///
/// This exists because of one line in dsh's plugin command:
///
/// ```js
/// if (exitCode === 0) reconcilePlugins(before, dir);
/// ```
///
/// pnpm writes `package.json` before it has finished rewriting `node_modules`,
/// and dsh reconciles the layer stack against the manifest only when pnpm came
/// back clean. So a removal that pnpm starts and then fails — on Windows most
/// often the `EPERM` a dangling junction answers with, which [`repair`] is the
/// other half of, or a `minimumReleaseAge` refusal — can leave the dependency
/// gone from `dependencies` and its name still on the layer stack. Nothing in
/// dsh ever reconciles that state again, because the reconcile it needs is the
/// one that was skipped.
///
/// What it costs is the whole app: `dsh web` resolves every bundle on the stack
/// before it binds a port, and a name it cannot resolve is a `throw` rather than
/// a warning — so dsh does not start at all, and this app's panel could neither
/// show the name nor remove it (see [`listing`] and [`remove`], which used to
/// read `dependencies` alone). The way out was reinstalling.
///
/// Best effort and loud: a manifest that will not parse, or a write that fails,
/// leaves the profile exactly as it was and says so on the terminal. Answering
/// with the names rather than a bool because the caller puts them on screen —
/// a repair nobody is told about is indistinguishable from a dsh that
/// inexplicably started this time.
pub fn audit(app: &AppHandle) -> Vec<String> {
    let stale = stale_bundles(
        &profile_manifest(app),
        &profile_dir(app).join("node_modules"),
    );

    if stale.is_empty() {
        return Vec::new();
    }

    match forget_bundles(app, &stale) {
        Ok(()) => {
            // Here rather than at each call site: two of the three reach this
            // from a path with no status line to draw on, and a repair of the
            // user's profile is worth a line in the terminal wherever it
            // happened.
            eprintln!(
                "dsh-desktop: took {} off the profile's layer stack — nothing installs them",
                stale.join(" ")
            );
            stale
        }
        Err(why) => {
            eprintln!(
                "dsh-desktop: could not take {} off the layer stack: {why}",
                stale.join(" ")
            );
            Vec::new()
        }
    }
}

/// The names on the layer stack that nothing in the profile can load.
///
/// All three guards, in order: [`IN_BOX`], then `dependencies`, then whether the
/// package is actually under `modules`. All three have to say no. Split out of
/// [`audit`] so the rule can be read — and tested — without an app handle, since
/// what it decides is which entries get deleted out of a file the user owns.
fn stale_bundles(manifest: &serde_json::Value, modules: &Path) -> Vec<String> {
    let held: HashSet<String> = dependencies_in(manifest)
        .into_iter()
        .map(|(name, _)| name)
        .collect();

    bundles_in(manifest)
        .into_iter()
        .filter(|name| !name.starts_with(IN_BOX))
        .filter(|name| !held.contains(name))
        // A scoped name carries its own separator, which `join` takes on every
        // platform this builds for.
        .filter(|name| !modules.join(name).join("package.json").is_file())
        .collect()
}

/// Rewrite the profile manifest without `names` on its layer stack.
///
/// Only `dsh.profile.bundles` is touched. `dependencies` is pnpm's, and a name
/// that is still listed there is not this function's business — [`audit`] has
/// already established that these are not.
fn forget_bundles(app: &AppHandle, names: &[String]) -> Result<(), String> {
    rewrite_manifest(app, |raw| without_bundles(raw, names))
}

/// Rewrite it with `names` back on that stack. The other half of what safe mode
/// does to a profile; see [`engage_safe`] and [`release_safe`].
fn restore_bundles(app: &AppHandle, names: &[String]) -> Result<(), String> {
    rewrite_manifest(app, |raw| with_bundles(raw, names))
}

/// Read the profile manifest, hand its text to `change`, and put back what
/// comes out.
///
/// Through a sibling and a rename, the way [`stage_bundled`] writes: the file
/// being replaced is the one thing standing between the user and a dsh that
/// starts, and a half-written one is worse than the state being repaired.
fn rewrite_manifest(
    app: &AppHandle,
    change: impl FnOnce(&str) -> Result<String, String>,
) -> Result<(), String> {
    let path = profile_dir(app).join("package.json");
    let raw = std::fs::read_to_string(&path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let text = change(&raw).map_err(|why| format!("{}: {why}", path.display()))?;

    let tmp = path.with_extension("json.new");
    std::fs::write(&tmp, text.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not move {} into place: {error}", tmp.display())
    })
}

/// One profile manifest, as text, without `names` on its layer stack.
///
/// The whole of what a repair changes, so that the change can be read against
/// a file rather than inferred from one. Only `dsh.profile.bundles` is touched:
/// `dependencies` is pnpm's, and a name still listed there is not this
/// function's business — [`audit`] has already established that these are not.
///
/// dsh writes this file as `JSON.stringify(manifest, undefined, 2) + "\n"`, and
/// this matches it down to the trailing newline, so a repair does not also
/// reformat the file under dsh. Key order survives because `serde_json` is
/// built here with `preserve_order`; see `Cargo.toml`, where that is the only
/// reason the feature is on.
fn without_bundles(raw: &str, names: &[String]) -> Result<String, String> {
    let mut manifest: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("could not parse it: {error}"))?;

    if let Some(list) = manifest
        .pointer_mut("/dsh/profile/bundles")
        .and_then(serde_json::Value::as_array_mut)
    {
        list.retain(|entry| match entry.as_str() {
            Some(name) => !names.iter().any(|gone| gone == name),
            // Not a string, so not a name anything here put there and not one
            // `audit` could have chosen. Left exactly as found.
            None => true,
        });
    }

    let mut text = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("could not serialize it: {error}"))?;
    text.push('\n');
    Ok(text)
}

/// One profile manifest, as text, with `names` back on its layer stack.
///
/// The inverse of [`without_bundles`], written the same way and for the same
/// reason — same key order, same indent, same trailing newline, so that putting
/// a plugin back does not also show up as a reformat.
///
/// Appended rather than put back where each name was. What a stack carries is
/// an order, and the only part of that order safe mode is entitled to
/// reconstruct is the order these names had *among themselves*: dsh's own
/// bundles were never taken off and are still at the front, which is where a
/// profile puts them, and the rest go back behind them in the order they were
/// recorded — which is the order they were on the stack in.
///
/// A name already there is left alone rather than added twice. dsh's own
/// reconcile can have put one back while safe mode was on (see [`engage_safe`]),
/// and the same bundle twice on a stack is its layer applied twice.
///
/// A manifest with no layer stack at all is an error rather than one this
/// invents. Safe mode only ever has names to put back because it took them off
/// a stack, so a missing one means the file changed underneath it, and writing
/// a fresh stack over whatever did that is not a repair.
fn with_bundles(raw: &str, names: &[String]) -> Result<String, String> {
    let mut manifest: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("could not parse it: {error}"))?;

    let list = manifest
        .pointer_mut("/dsh/profile/bundles")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or_else(|| "it has no dsh.profile.bundles to put them back on".to_string())?;

    for name in names {
        if !list.iter().any(|entry| entry.as_str() == Some(name.as_str())) {
            list.push(name.as_str().into());
        }
    }

    let mut text = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("could not serialize it: {error}"))?;
    text.push('\n');
    Ok(text)
}

// ------------------------------------------------------------- safe mode --
//
// A plugin that breaks dsh breaks the whole app: `dsh web` composes the layer
// stack before it binds a port, so a bundle that throws on the way up is a
// window that never gets past the loading page. In a terminal that is a `dsh
// plugin remove` away. Here it was not: the panel that removes a plugin is
// drawn over the page dsh serves, and there is no page. The one way out was
// reinstalling.
//
// So: start once with every installed plugin off the stack, which is enough of
// a dsh to open the panel with, and take the offender out from there.
//
// [`audit`] is the neighbouring repair and not this one. It clears names the
// profile can no longer *resolve*, which it can decide on its own because a
// name nothing installs cannot be anything but residue. A plugin that resolves
// and then misbehaves is indistinguishable from one that works until the user
// says which, and that is what this is: a thing the user asks for, and one that
// says so and can be undone.

/// What safe mode took off the layer stack, in the order it was on it.
///
/// The file *is* safe mode — there is no flag beside it, because a flag and a
/// list that disagreed would be a profile with plugins nobody could put back.
/// It lives under the app's own directory rather than in the profile, so that
/// whatever is wrong with the profile cannot also be wrong with the way out of
/// it. The markers next to it are empty files ([`remembered`]); this one has
/// something to say and says it as a JSON array of names.
const SAFE: &str = "safe-mode.json";

/// Whether this launch has any plugin set aside.
///
/// Not "runs on dsh's own bundles alone", which is what it meant while the only
/// safe mode was the total one. A repair aimed at the one plugin that broke the
/// boot leaves the others loading and is still safe mode: the record exists, the
/// chrome says so, and leaving puts them back. [`partial`] is what tells the two
/// apart for anything that has to word a sentence about it.
pub fn safe(app: &AppHandle) -> bool {
    marker(app, SAFE).is_some_and(|path| path.exists())
}

/// The verb the page below reports a stalled boot with; see
/// [`crate::controls::Action::PluginsStalled`].
const STALLED: &str = "plugins-stalled";

/// Watch dsh's page for a boot that stopped on a plugin, and say so.
///
/// ## The failure this exists for
///
/// dsh's web boot audits every loader entry once the loader has settled, and an
/// entry still pending on a service it declared in `inject` is a boot failure:
/// the audit throws, and the whole window becomes a "Failed to load plugins"
/// card. Nothing of the user's session loads. `plugin/lib/client.js` documents
/// this from the other side — it is why the bundled plugin injects nothing at
/// its entry — and a third-party plugin that does declare one hits it as soon
/// as a dsh turns up without that service, which is what the alpha line is for.
///
/// Every other way this app finds out that something is wrong is the server
/// process dying, and none of them fires here. `dsh web` started, reported
/// ready and is serving; the boot that failed is in the document it served. So
/// the rescue this app already has — take the plugins off the stack, restart
/// into the panel — was reachable from the loading page and from nowhere else,
/// at the one moment the user most needs it.
///
/// ## Why these two attributes
///
/// The overlay carries `data-dsh-boot` from the moment it is attached, and the
/// spinner inside it `data-dsh-boot-spinner`. On the failure path the card's
/// children are replaced by the wordmark and the failure block, which takes the
/// spinner out of the document; every non-failure render puts it back. So an
/// overlay present with no spinner under it is a boot that has stopped, and it
/// has stopped because it threw.
///
/// Both are `data-` attributes, which is the whole reason they are what this
/// reads. The card's classes are CSS-module names that the bundler rewrites
/// every build, and its text is a sentence that can be reworded or translated;
/// a `data-` attribute in a minified bundle is a hook somebody put there on
/// purpose. Nothing here is guaranteed across dsh versions — but of what is on
/// offer this is the part most likely to still be true, and a watcher that
/// stops matching goes quiet rather than firing wrongly.
pub fn stall_watch() -> String {
    format!(
        r#"(function () {{
  var told = false;
  var seen = false;
  var observer = null;

  function look() {{
    if (told) return;
    var boot = document.querySelector('[data-dsh-boot]');
    // The overlay is only replaced once the app mounts, which is once every
    // plugin has come up -- so one seen and then gone is a boot that worked,
    // and every later mutation of a streaming page would be a scan for nothing.
    if (boot !== null) seen = true;
    else if (seen && observer !== null) {{
      observer.disconnect();
      return;
    }}
    // An overlay with no spinner under it. Never true on the way up: the card
    // is built with the spinner in it before the overlay is attached to
    // anything, so there is no moment where one is in the document without the
    // other.
    if (boot === null || boot.querySelector('[data-dsh-boot-spinner]') !== null) return;
    told = true;

    // The card names what did not come up. Not parsed here -- the app
    // intersects this against the plugins it knows are installed, so the
    // wording is not something this depends on, and nothing sent from a page
    // can name a plugin that is not there. See `blamed`.
    var said = (boot.textContent || '').slice(0, {limit});
    window.location.href =
      '{scheme}://{verb}?said=' + encodeURIComponent(said);
  }}

  // The audit runs after the loader settles, which is well after the document
  // has finished loading -- so this cannot be a single look at page load. The
  // observer is the whole mechanism and the look beside it is only for a
  // document that arrived already failed.
  function arm() {{
    if (!document.documentElement) return false;
    observer = new MutationObserver(look);
    observer.observe(document.documentElement, {{
      childList: true,
      subtree: true,
    }});
    look();
    return true;
  }}

  // The guard is the whole reason this is a function. An initialization script
  // runs when the document is created and before anything is parsed into it,
  // and on WebView2 that is early enough for there to be no root element yet --
  // `observe(null)` throws, and a watcher that throws on the way up is one that
  // never runs on any page. `auth::shield` carries the same fallback for the
  // same reason.
  if (!arm()) {{
    document.addEventListener('readystatechange', function again() {{
      if (arm()) document.removeEventListener('readystatechange', again, true);
    }}, true);
  }}
}})();"#,
        scheme = crate::controls::SCHEME,
        verb = STALLED,
        limit = SAID_LIMIT,
    )
}

/// How much of the failure card travels back with the report.
///
/// Enough for the names and nothing like enough to be a way of pushing a large
/// payload through the navigation channel. What is read out of it is only ever
/// plugin names this app already knows; see [`blamed`].
const SAID_LIMIT: usize = 2000;

/// Which installed plugins the stalled boot named.
///
/// The page sends the card's text and this decides what it meant, by looking
/// for the names of the plugins actually on the layer stack. That direction is
/// deliberate and does two jobs at once. It does not depend on how dsh words
/// the failure -- a rewrite, a translation or a new format still contains the
/// name -- and it cannot be talked into blaming something that is not there,
/// which matters because `dsh-window://` is reachable from any page that runs
/// script.
///
/// Empty when nothing matched, which is a real answer and not a failure: a boot
/// that failed on dsh's own bundles, or on something with no name in it, is one
/// this app has nothing specific to say about.
pub fn blamed(app: &AppHandle, said: &str) -> Vec<String> {
    named_in(installed_bundles(&profile_manifest(app)), said)
}

/// The deciding half of [`blamed`], without the profile a test cannot read.
fn named_in(installed: Vec<String>, said: &str) -> Vec<String> {
    installed
        .into_iter()
        .filter(|name| said.contains(name.as_str()))
        .collect()
}

/// Whether safe mode has anything to offer, which is the question the loading
/// page's rescue button is drawn on. Not offered on a profile with no plugins
/// left on the stack, where it would promise a repair it cannot make.
///
/// Note what this deliberately does not ask: whether safe mode is already on.
/// It used to, and that was right while the only safe mode was the total one --
/// being in it meant there was nothing left to take off, which is the same
/// answer this gives now by looking at the stack. With a partial one there can
/// be four plugins still loading and a second of them breaking the boot, and
/// that user is owed the offer as much as the first.
pub fn rescuable(app: &AppHandle) -> bool {
    !installed_bundles(&profile_manifest(app)).is_empty()
}

/// The plugins safe mode can take off, with the range pnpm recorded and the
/// version actually on disk — what the repair doctor shows its model, and the
/// whole of what it may offer to set aside one at a time.
pub fn inventory(app: &AppHandle) -> Vec<(String, String, Option<String>)> {
    let manifest = profile_manifest(app);
    let ranges: std::collections::HashMap<String, String> =
        dependencies_in(&manifest).into_iter().collect();
    let modules = profile_dir(app).join("node_modules");
    installed_bundles(&manifest)
        .into_iter()
        .map(|name| {
            let version = std::fs::read_to_string(modules.join(&name).join("package.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|package| package.get("version")?.as_str().map(str::to_string));
            let range = ranges.get(&name).cloned().unwrap_or_default();
            (name, range, version)
        })
        .collect()
}

/// The layer stack minus dsh's own; see [`IN_BOX`]. Everything left got there
/// because somebody installed it, and it is the whole of what safe mode takes
/// off.
fn installed_bundles(manifest: &serde_json::Value) -> Vec<String> {
    bundles_in(manifest)
        .into_iter()
        .filter(|name| !name.starts_with(IN_BOX))
        .collect()
}

/// Take `wanted` off the layer stack, and remember that they went.
///
/// Run on the way into safe mode and again before every start for as long as it
/// lasts, because it does not stay done. dsh reconciles the stack against the
/// manifest after any `dsh plugin` command pnpm completes — so removing the
/// offending plugin from the panel, which is the entire point of being in here,
/// puts every *other* plugin straight back on. Hence idempotent, and hence what
/// it answers is what this particular call had to take off.
///
/// The record is written first, and that order is the one thing here that is
/// not arbitrary. A record written over a stack that then fails to be rewritten
/// is a launch that tries again and gets the same answer. A stack stripped with
/// no record of what came off it is a set of plugins nothing will ever put
/// back.
///
/// What is recorded is `wanted` and not what actually came off. The two differ
/// exactly when a name is already off the stack — a second call, or a profile
/// between `dsh plugin remove` and the reconcile that follows it — and in that
/// case the name still has to be in the record, or nothing will ever put it
/// back.
fn engage(app: &AppHandle, wanted: &[String]) -> Result<Vec<String>, String> {
    let (taken, record) = engagement(
        installed_bundles(&profile_manifest(app)),
        disabled(app),
        wanted,
    );

    // Always, even when nothing came off: this is also the write that creates
    // the record on the way in, and a profile can be between `dsh plugin
    // remove` and the reconcile that follows it, with an empty stack and every
    // name still to put back.
    remember_disabled(app, &record)?;

    if !taken.is_empty() {
        forget_bundles(app, &taken)?;
    }
    Ok(taken)
}

/// What [`engage`] decides, without the profile it decides it about: the
/// plugins to take off the stack, and the record to write.
fn engagement(
    on_stack: Vec<String>,
    mut record: Vec<String>,
    wanted: &[String],
) -> (Vec<String>, Vec<String>) {
    let taken: Vec<String> = on_stack
        .into_iter()
        .filter(|name| wanted.contains(name))
        .collect();

    for name in wanted {
        if !record.contains(name) {
            record.push(name.clone());
        }
    }

    (taken, record)
}

/// Take every installed plugin off the layer stack. The blunt way in, which is
/// what the loading page's rescue button and the stall dialog's fallback ask
/// for: nothing is known about which plugin is at fault, so all of them go.
pub fn engage_safe(app: &AppHandle) -> Result<Vec<String>, String> {
    engage(app, &installed_bundles(&profile_manifest(app)))
}

/// Take only these off, and leave the rest loading.
///
/// What the stall dialog asks for when dsh's card named a plugin this app can
/// recognise. The user keeps working with everything else, which is the whole
/// difference between a repair and an outage — and the named plugin is the one
/// that already was not loading, so nothing is lost by setting it aside.
pub fn engage_only(app: &AppHandle, names: &[String]) -> Result<Vec<String>, String> {
    engage(app, names)
}

/// Put the record back into effect, whatever it holds.
///
/// The every-start call, and it has to be this one rather than [`engage_safe`]:
/// with a record naming some of the plugins rather than all of them, a start
/// that re-engaged *everything* would quietly widen a repair the user asked for
/// into the outage they were spared. The record is what they agreed to.
pub fn engage_recorded(app: &AppHandle) -> Result<Vec<String>, String> {
    engage(app, &disabled(app))
}

/// The plugins currently set aside, in the order they went.
///
/// For the sentences the chrome draws: what is true of this launch is "these
/// are not loading", and how many there are is the difference between saying so
/// and saying no plugins loaded at all.
pub fn set_aside(app: &AppHandle) -> Vec<String> {
    disabled(app)
}

/// Whether some plugins are set aside and others are still loading.
///
/// The question every safe-mode sentence now has to ask before it says
/// anything: "no plugins loaded" is a lie on a launch that set one aside and
/// kept four.
pub fn partial(app: &AppHandle) -> bool {
    safe(app) && !installed_bundles(&profile_manifest(app)).is_empty()
}

/// Put the plugins back, and leave safe mode.
///
/// Only the ones that are still dependencies. The point of a safe launch is to
/// take a plugin out, and putting the name of one back on the stack after pnpm
/// has removed the package is precisely the unresolvable layer [`audit`] exists
/// to clean up after.
///
/// The record is deleted last and only once the stack has been written. The
/// other order fails silently: the app would be out of safe mode with every
/// plugin still off the stack and nothing left saying which ones.
pub fn release_safe(app: &AppHandle) -> Result<Vec<String>, String> {
    let held: HashSet<String> = dependencies_in(&profile_manifest(app))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let back: Vec<String> = disabled(app)
        .into_iter()
        .filter(|name| held.contains(name))
        .collect();

    if !back.is_empty() {
        restore_bundles(app, &back)?;
    }

    let path = marker(app, SAFE).ok_or_else(|| "there is no app data directory".to_string())?;
    match std::fs::remove_file(&path) {
        // Already gone is already out of safe mode.
        Ok(()) => Ok(back),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(back),
        Err(error) => Err(format!("could not delete {}: {error}", path.display())),
    }
}

/// What the record holds — nothing when there is no record, when it cannot be
/// read, or when it is not the array of names it should be. All three answer
/// the same because all three mean the same thing to a caller: there is nothing
/// here to put back.
fn disabled(app: &AppHandle) -> Vec<String> {
    let Some(path) = marker(app, SAFE) else {
        return Vec::new();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

/// Write it. Unlike [`remember`], a failure here is worth returning: the caller
/// is about to take these plugins off the stack, and it must not if this is the
/// only thing that would have known to put them back.
fn remember_disabled(app: &AppHandle, names: &[String]) -> Result<(), String> {
    let path = marker(app, SAFE).ok_or_else(|| "there is no app data directory".to_string())?;

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = serde_json::to_string(names).expect("a list of strings is always serializable");
    std::fs::write(&path, text.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// The plugin that tells this app what dsh is doing, by the name it installs
/// under. See [`crate::signal`] for what it reports and `plugin/` for the
/// thing itself.
///
/// Written down rather than read out of the preset list, because what depends
/// on it is one specific plugin and not "whatever the list happens to ship".
/// Both spellings are checked against the plugin's own manifest by a test, so
/// this and the list cannot drift apart from it or from each other.
pub const SIGNAL: &str = "dsh-desktop-signal";

/// Whether dsh has any way to tell this app what it is doing.
///
/// Which is the same question as "is [`SIGNAL`] installed", because it is the
/// only answer left. This app used to sniff dsh's DOM for a finished turn and
/// for a question waiting to be answered; both of those are gone, and every
/// notification now starts as a signal from that plugin. So without it there
/// is nothing to notify about, and the switch that turns notifications on is
/// drawn unavailable rather than on-and-silent. See [`crate::notify::show`],
/// which is the gate, and [`crate::controls::sync_notify`], which is the way
/// the menu is told.
///
/// Read from the profile manifest, and read the same way the panel decides
/// what is "already installed" — those two answers agreeing is the whole
/// point, since the panel is where a user goes to change this one.
///
/// The layer stack and not [`safe`], which is what this used to ask. The two
/// agreed while the only safe mode was the total one — being in it meant every
/// plugin was off the stack, this app's own included. They stop agreeing the
/// moment a repair can be aimed at one plugin: on a launch that set another
/// plugin aside, ours is still on the stack and dsh is still running it, and a
/// greyed-out row would be telling the user something untrue about a feature
/// that is working.
///
/// This app's own plugin is still not exempt from a *total* safe launch, which
/// is the property the old spelling was there for — a rescue that kept one
/// bundle loaded because the app that offered the rescue wrote it could not
/// clear the app's own plugin of causing the thing it is rescuing from. It
/// falls out of the stack check rather than being stated: a total safe launch
/// takes ours off with the rest.
/// Whether this app's own plugin is one of the ones set aside.
///
/// Only the notify row's sentence needs this, and it needs it because the two
/// reasons that row can be unavailable now read differently: a plugin that is
/// installed and set aside is brought back from the menu, and one that is not
/// installed at all is installed from the panel. Telling the second user to
/// "load plugins again" sends them looking for something that is not there.
pub fn signal_set_aside(app: &AppHandle) -> bool {
    set_aside(app).iter().any(|name| name == SIGNAL)
}

pub fn signalling(app: &AppHandle) -> bool {
    let manifest = profile_manifest(app);
    installed_in(&manifest).contains(SIGNAL) && bundles_in(&manifest).iter().any(|on| on == SIGNAL)
}

/// Whether [`adopt`] would run without installing anything, and so without
/// putting a line on the loading page or reaching the network: the plugin is
/// already in, or the one offer has been spent. Then it answers `false` (no
/// failure to raise the panel over) and touches nothing but files.
///
/// Asked by [`crate::early`], which runs `adopt` before there is a window and
/// may only do so when this holds. Kept beside `adopt` so the two cannot drift:
/// it is `adopt`'s two early returns, in order.
pub fn adopt_is_quiet(app: &AppHandle) -> bool {
    signalling(app) || remembered(app, ADOPTED)
}

/// Put [`SIGNAL`] in, once, on the first launch that finds it missing — and
/// keep the staged copy of it current on every launch after that.
///
/// The plugin ships inside this app and used to wait in the panel for someone
/// to notice it, which made every notification wait on a step the user had no
/// reason to know about: the menu item said what was missing, and that is a
/// worse place to learn it than never having to.
///
/// One offer and no more. A user who takes the plugin back out has decided
/// something, and a launch that reinstalled it would be arguing — so once the
/// offer is spent, a launch that finds the plugin missing answers to nothing.
/// That also settles what happens on the launch after a failed one: nothing.
/// The panel still lists it, and installing it there is the same install this
/// would have run.
///
/// The one exception to "do nothing when it is already here" is keeping the
/// staged copy under `$DSH_HOME` current — see [`stage_bundled`] — and
/// re-linking onto it when the profile's link has lost its target. The profile
/// links that copy rather than this app's own resources, so an app update that
/// changes the plugin's files is this function's job to walk over; an AppImage
/// that unmounted between launches, or an older install that linked into this
/// app and was then moved, is this function's job to notice and repair.
///
/// Recorded before the install rather than after, for the reason
/// [`mark_guided`] is: an install that takes this launch down with it should
/// not take the next one down too. So what is spent is the attempt, not the
/// success.
///
/// Which is why the one attempt has to be *seen* when it fails, and why this
/// answers whether it did. Borrowing [`mark_guided`]'s rule without borrowing
/// a way to say so would not be borrowing the same trade: what a spent marker
/// costs there is a panel the user can open whenever they like, and what it
/// costs here is every notification, silently, until somebody notices a menu
/// item is grey. The caller turns a `true` into the plugin panel — the one
/// place that lists this plugin, installs it on a click, and prints why if it
/// fails again. Retrying on the next launch instead would put an npm timeout
/// in front of every launch a machine spends offline.
///
/// Blocking, for as long as an install takes. The caller runs it on the boot
/// thread with no server up yet — which is the point of running it there
/// rather than later, since a plugin going in is a reason to stop `dsh web`
/// and there is nothing yet to stop.
///
/// @returns Whether this launch tried to install the plugin and could not.
/// False covers every other outcome, the three that do nothing included: the
/// offer was already spent, the plugin was already there, or it went in.
pub fn adopt(app: &AppHandle, report: &crate::dsh::Report) -> bool {
    // Already here — put in from the panel by hand, by an earlier launch, or by
    // a build that shipped before this did. Nothing to install, and the offer is
    // spent either way, so that taking it out later stays taken out.
    //
    // Two things still happen. The staged copy is refreshed, because the
    // profile links that copy rather than the directory inside this app and an
    // app update is what changes its files. And a link whose target is gone —
    // an AppImage's previous mount, or an older install that pointed into
    // `$INSTDIR` — is put back onto the staged copy. `install` runs `repair`
    // first, which clears the dangling junction that would otherwise stop
    // pnpm. A healthy link anywhere else is left alone: a developer's `dsh
    // plugin add -w ./plugin` is not ours to re-point. Both are best effort —
    // a failed refresh leaves yesterday's copy in place, which still works.
    if signalling(app) {
        if let Some(name) = bundled_name(app) {
            match stage_bundled(app, &name) {
                Ok(_staged) if signal_link_is_gone(app) => {
                    let log = |line: &str| eprintln!("dsh-desktop: {line}");
                    if let Err(why) = install(app, &[SIGNAL.to_string()], None, false, &log) {
                        eprintln!(
                            "dsh-desktop: could not re-link {SIGNAL} after its target went away: {why}"
                        );
                    }
                }
                Ok(_) => {}
                Err(why) => {
                    eprintln!("dsh-desktop: could not refresh the staged {SIGNAL} plugin: {why}");
                }
            }
        }
        remember(app, ADOPTED);
        return false;
    }

    if remembered(app, ADOPTED) {
        return false;
    }

    remember(app, ADOPTED);

    // To the terminal and nowhere else. This install is the app's own idea,
    // running before the window belongs to dsh and with no panel to print
    // into; a wall of pnpm output on the loading page would be answering a
    // question nobody asked. What the user sees is the status lines below.
    let log = |line: &str| eprintln!("dsh-desktop: {line}");

    // pnpm first, as a step of its own on the loading page. On a machine that
    // has never installed a plugin it is an `npm install -g` — the one part of
    // this that reaches the network and takes minutes rather than seconds — and
    // a single "installing the plugin" line over all of it read as a hang.
    // `install` asks the same question again and finds pnpm already there.
    if !matches!(crate::dsh::tool(app, PNPM), Tool::Ready) {
        report(
            t!(
                "正在装上「会话信号」插件：先安装 pnpm（插件都靠它安装，只需这一次，可能要一两分钟）…",
                "Installing the session signal plugin: setting up pnpm first (plugins install through it; this happens once and can take a minute or two)…"
            ),
            -1.0,
        );
        if let Err(why) = ensure_pnpm(app, &log) {
            eprintln!("dsh-desktop: could not install {SIGNAL} on this launch: {why}");
            return true;
        }
    }

    report(
        t!(
            "正在装上「会话信号」插件…",
            "Installing the session signal plugin…"
        ),
        -1.0,
    );
    match install(app, &[SIGNAL.to_string()], None, false, &log) {
        Ok(()) => false,
        Err(why) => {
            // The terminal gets the reason, because the panel the caller is
            // about to raise cannot hold it: this install ran before the panel
            // existed and its log started empty. What the panel offers is the
            // same install again, this time with somewhere to print.
            eprintln!("dsh-desktop: could not install {SIGNAL} on this launch: {why}");
            true
        }
    }
}

/// The directory name under `resources/` for the [`SIGNAL`] preset, if it is
/// still a [`BUNDLED`] entry.
///
/// Read out of the shipped list rather than written down again, so renaming the
/// staged directory does not leave [`adopt`] refreshing a path nothing
/// installs from.
fn bundled_name(app: &AppHandle) -> Option<String> {
    presets(app)
        .into_iter()
        .find(|preset| preset.id == SIGNAL)?
        .spec
        .strip_prefix(BUNDLED)
        .map(str::to_string)
}

/// `$DSH_HOME/profiles/web`, where a plugin ends up.
///
/// `DSH_HOME` is dsh's own variable and this app passes it through untouched, so
/// the answer has to be worked out the way dsh works it out — not read off
/// anything of ours.
pub fn profile_dir(app: &AppHandle) -> PathBuf {
    // Taken and not used, and the one place in this module that is true. The
    // answer is `$DSH_HOME`, which is dsh's and is read straight off the
    // environment — nothing about it comes from this app's own state. The
    // handle stays in the signature because every other path here is asked
    // for one and a dozen call sites would otherwise split into two shapes for
    // no gain; `dsh_home` below, which has one caller, does without it.
    let _ = app;
    dsh_home().join("profiles").join(PROFILE)
}

pub(crate) fn dsh_home() -> PathBuf {
    if let Some(home) = std::env::var_os("DSH_HOME") {
        return PathBuf::from(home);
    }

    #[allow(deprecated)]
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".dsh")
}

/// What an install writes as it goes: one line of output, verbatim.
pub type Log<'a> = dyn Fn(&str) + 'a;

/// Install the presets named by `ids`, plus `extra` if the user typed one, plus
/// the folder they picked with [`pick_local`] if `local` is set.
///
/// Blocking, and for minutes: pnpm is fetching packages. The caller runs it on a
/// thread with `dsh web` already stopped — pnpm is about to rewrite the profile
/// directory the running server loaded its plugins out of, and a half-written
/// one underneath a live server is worse than a wait.
pub fn install(
    app: &AppHandle,
    ids: &[String],
    extra: Option<&str>,
    local: bool,
    log: &Log,
) -> Result<(), String> {
    let presets = presets(app);
    let mut specs: Vec<String> = Vec::new();

    for id in ids {
        let preset = presets
            .iter()
            .find(|preset| &preset.id == id)
            .ok_or_else(|| t!("清单里没有插件 {}", "no preset called {}", id))?;
        specs.push(spec_for(app, &preset.spec)?);
    }
    if let Some(extra) = extra.map(str::trim).filter(|extra| !extra.is_empty()) {
        if !is_package_spec(extra) {
            return Err(t!(
                "{} 不是可以装的插件。这里接受 npm 上的包（@scope/name、name@1.2.3）\
                 和 github:owner/repo；本地的文件夹或 .tgz 请用旁边的按钮选，\
                 tarball 地址和其它协议都不行。",
                "{} is not something this can install. This field takes a package on npm — \
                 `@scope/name`, `name@1.2.3` — or `github:owner/repo`. A local folder or \
                 .tgz goes through the buttons beside it; a tarball URL or another scheme \
                 does not go in at all.",
                extra
            ));
        }
        specs.push(extra.to_string());
    }
    if local {
        let path = PICKED
            .lock()
            .ok()
            .and_then(|picked| picked.clone())
            .ok_or_else(|| t!("还没有选择本地插件", "no local plugin has been chosen").to_string())?;
        specs.push(local_spec(&path));
    }

    if specs.is_empty() {
        return Err(t!("没有选择任何插件", "nothing was selected").to_string());
    }

    add(app, &specs, log)
}

/// Bring the named plugins up to the release the panel offered.
///
/// `dsh plugin add <name>@<version>` is what an update is, and the version is
/// not optional. A bare name reads as "make sure this is installed", and pnpm
/// answers it against what is already recorded: a package whose range in the
/// profile manifest still admits the version the lockfile pinned is already
/// satisfied, so pnpm prints "Already up to date", resolves nothing and
/// rewrites nothing. `pnpm outdated` compares against the registry instead and
/// keeps reporting the newer release — which is how this managed to draw an
/// update button that ran, said it had worked, and left the old version in
/// place. Naming the version is what forces the range to be rewritten.
///
/// Which makes this the install path with the specs picked differently, and it
/// is the install path — `add` below — rather than a second one that would have
/// to grow its own `ensure_pnpm`, its own repair and its own reconcile.
///
/// The specs come from a click on a card the panel drew, which drew the name
/// from the profile manifest and the version from [`outdated`] — so they are
/// already installed by construction, at a version that exists. They are
/// checked anyway: the verb arrives on a navigation, and `controls` cannot tell
/// one this app's panel sent from one a script in the page sent. See
/// [`is_package_spec`], which takes `name@range` and is the same gate the
/// free-text box passes.
pub fn update(app: &AppHandle, names: &[String], log: &Log) -> Result<(), String> {
    let mut specs: Vec<String> = Vec::new();

    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if !is_package_spec(name) {
            return Err(t!(
                "{} 不是可以更新的插件名。",
                "{} is not a plugin name this can update.",
                name
            ));
        }
        specs.push(name.to_string());
    }

    if specs.is_empty() {
        return Err(t!("没有选择任何插件", "nothing was selected").to_string());
    }

    add(app, &specs, log)
}

/// Hand `specs` to `dsh plugin add`, which is the whole of installing and the
/// whole of updating alike.
pub(crate) fn add(app: &AppHandle, specs: &[String], log: &Log) -> Result<(), String> {
    let dsh = crate::dsh::current(app).ok_or_else(|| {
        // `current` answers `None` both for a machine with no dsh and for one
        // whose `dsh` shim is present but broken — a dangling symlink left by a
        // Node version switch. Those need different things done about them, and
        // telling the second user there is "no dsh" contradicts the working
        // `dsh` in their terminal.
        match crate::dsh::tool(app, DSH) {
            Tool::Broken(why) => t!(
                "找到了 dsh，但它无法运行。{}请重新安装 dsh 之后再装插件：npm install -g @deepseek-ai/dsh",
                "dsh is here but cannot run. {}Reinstall dsh before installing plugins: npm install -g @deepseek-ai/dsh",
                why
            ),
            _ => t!(
                "这台机器上还没有装好的 dsh，插件没有可以装进去的地方。",
                "there is no working dsh on this machine for a plugin to go into."
            )
            .to_string(),
        }
    })?;

    ensure_pnpm(app, log)?;
    repair(app, log);

    log(&t!("正在安装：{}", "Installing: {}", specs.join(" ")));

    let mut command = Command::new(&dsh.bin);
    command.args(["plugin", "--profile", PROFILE, "add"]);
    // The profile directory is a pnpm workspace whose only package is itself —
    // `packages: [.]`, in the `pnpm-workspace.yaml` dsh writes when it first
    // initialises the profile. pnpm will not add a dependency at a workspace
    // root unless the caller says they meant it, and here they did: the
    // profile's dependencies are exactly what a plugin is.
    //
    // Conditional on the file being there, because `-w` outside a workspace is
    // an error of its own — and the file is dsh's to write, not ours.
    if profile_dir(app).join("pnpm-workspace.yaml").is_file() {
        command.arg("-w");
    }
    command.args(specs);
    crate::dsh::apply_path(app, &mut command);

    // Marked for as long as pnpm is in the profile. The `?` on this run and on
    // the retry below are deliberately not places that clear it: an install the
    // app killed on its way out is exactly what the next run needs to know
    // about, and it is the only thing that gets to leave the file behind.
    mark(app);
    let mut outcome = run(command, log)?;

    // A release-age refusal that names only packages this install did not ask
    // for is a stale lockfile, not a verdict on what is being installed. pnpm
    // re-verifies every lockfile entry before adding anything, so a version
    // that was pinned earlier — by a plugin updating itself, say — keeps
    // failing every later install until it ages out, over a package the user
    // is not touching. Retried once with the cooldown lifted, as a removal is.
    //
    // The distinction is the whole point: if the cooldown names something on
    // the command line, the check is doing its job and the refusal stands.
    if outcome.code != 0 && outcome.flagged(RELEASE_AGE) {
        let wanted: HashSet<String> = specs.iter().filter_map(|spec| spec_name(spec)).collect();
        let blamed = outcome.blamed();
        let stale: Vec<&String> = blamed.iter().filter(|name| !wanted.contains(*name)).collect();

        if !blamed.is_empty() && stale.len() == blamed.len() {
            let mut names: Vec<&str> = stale.iter().map(|name| name.as_str()).collect();
            names.sort_unstable();
            log(&t!(
                "被拦下的是 lockfile 里已有的 {}，不是这次要装的东西。跳过这项检查重试…",
                "What was blocked is {}, already in the lockfile — not anything being installed now. Retrying with that check skipped…",
                names.join("、")
            ));

            let mut retry = Command::new(&dsh.bin);
            retry.args(["plugin", "--profile", PROFILE, "add"]);
            if profile_dir(app).join("pnpm-workspace.yaml").is_file() {
                retry.arg("-w");
            }
            retry.args(specs);
            crate::dsh::apply_path(app, &mut retry);
            retry.env("PNPM_CONFIG_MINIMUM_RELEASE_AGE", "0");
            outcome = run(retry, log)?;
        }
    }

    // pnpm exited on its own, whatever it exited with, so the directory is in a
    // state it chose rather than one it was interrupted in.
    unmark(app);

    match outcome.code {
        0 => {
            log(t!("插件安装完成。", "Plugins installed."));
            Ok(())
        }
        // 127 is what dsh answers with when pnpm is not on the PATH it was
        // given. Reaching it means `ensure_pnpm` said yes to something that then
        // could not be executed, so the shim it accepted is re-examined: a
        // broken one has a specific cause worth printing, and blaming the
        // install step for a pnpm that was already there and already broken sent
        // the user after the wrong thing.
        127 => Err(match crate::dsh::tool(app, PNPM) {
            Tool::Broken(why) => {
                t!("dsh 无法运行 pnpm。{}", "dsh could not run pnpm. {}", why)
            }
            _ => t!(
                "dsh 找不到 pnpm。插件安装需要 pnpm，自动安装它这一步没有成功。",
                "dsh could not find pnpm. Installing plugins needs it, and installing pnpm did not work."
            )
            .to_string(),
        }),
        _ => Err(diagnose(app, &outcome, false)),
    }
}

/// The pnpm error code for a package younger than the `minimumReleaseAge`
/// cooldown the machine is configured with.
const RELEASE_AGE: &str = "ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION";

/// Clear what a plugin run that did not finish left behind, before pnpm walks
/// back into it.
///
/// The profile links its plugins into `node_modules` as junctions — dsh sets
/// `nodeLinker: hoisted`, under which pnpm wants a real directory at that path
/// and a junction is what it has to replace. Kill pnpm while it is working and
/// those junctions outlive the virtual store entries they point at, and a
/// dangling one is a wall pnpm cannot get past on its own: with its target gone
/// it is no longer a directory, so pnpm clears it the way it clears a file, and
/// the way to clear a file is `DeleteFileW` — which refuses a *directory* link
/// with `ERROR_ACCESS_DENIED` however free of locks the path is. Every later
/// install then fails on that entry, reporting a permission problem that no
/// amount of closing things fixes.
///
/// Reproduced from nothing but a dangling junction, with no dsh running and
/// nothing holding the path: `pnpm add` under a hoisted linker answers
/// `failed to clear non-directory dirent at "…": (os error 5)`, and answers it
/// again forever. See [`unlink`] for the call that does work, and
/// [`pnpm_stuck`] for the failure as it arrives.
///
/// Announced when it finds something, and when the run before this one is known
/// not to have finished — see [`UNFINISHED`] — because a repair nobody is told
/// about is indistinguishable from an install that inexplicably worked this
/// time.
fn repair(app: &AppHandle, log: &Log) {
    let unfinished = unfinished(app);
    if unfinished {
        log(t!(
            "上次的插件操作没有正常收尾，先看看 node_modules 里留下了什么…",
            "The last plugin run did not finish; checking what it left in node_modules…"
        ));
    }

    let cleared = sweep(&profile_dir(app).join("node_modules"));
    if !cleared.is_empty() {
        log(&t!(
            "清掉了装到一半留下的断链：{}",
            "Cleared dangling links from an unfinished install: {}",
            cleared.join(" ")
        ));
    } else if unfinished {
        log(t!("没有残留需要清理。", "Nothing was left behind."));
    }
}

/// Delete every link under `root` whose target is gone, and answer with what
/// was deleted.
///
/// The top level, and one level into each `@scope` directory: that is where a
/// package is linked in. `.pnpm` — the virtual store below it, thousands of
/// entries deep — is deliberately not walked. The failure this clears is at the
/// level pnpm is adding a package to, and a sweep of the store would be a long
/// walk for a problem nothing has reported.
fn sweep(root: &Path) -> Vec<String> {
    let mut cleared = Vec::new();

    for entry in read(root) {
        let name = entry.file_name().to_string_lossy().to_string();

        // A scope is a real directory with the links inside it.
        if name.starts_with('@') && entry.path().is_dir() {
            for scoped in read(&entry.path()) {
                if clear(&scoped.path()) {
                    cleared.push(format!("{name}/{}", scoped.file_name().to_string_lossy()));
                }
            }
            continue;
        }

        if clear(&entry.path()) {
            cleared.push(name);
        }
    }

    cleared
}

/// One entry: deleted if it is a link with nothing at the other end, left alone
/// otherwise. Answers whether it went.
fn clear(path: &Path) -> bool {
    let Ok(link) = std::fs::symlink_metadata(path) else {
        return false;
    };

    // `exists` follows the link, so one that still resolves answers `true` here
    // and is none of this function's business: pnpm replaces those itself, and
    // deleting a working one would take a plugin out from under the user.
    if !link.file_type().is_symlink() || path.exists() {
        return false;
    }

    match unlink(path) {
        Ok(()) => true,
        // Reported and not raised: pnpm is about to hit the same path and say
        // so in its own words, and [`diagnose`] is what turns that into
        // something the user can act on.
        Err(error) => {
            eprintln!(
                "dsh-desktop: could not clear the dangling link {}: {error}",
                path.display()
            );
            false
        }
    }
}

/// Remove a link of either kind.
///
/// A directory link has to go through `RemoveDirectoryW`, which is
/// `remove_dir`; `remove_file` is `DeleteFileW` and refuses one. A file link is
/// the other way round. Both are tried rather than asked about, because asking
/// needs a platform-specific answer — `FileTypeExt::is_symlink_dir` — and the
/// fallback does not.
fn unlink(path: &Path) -> std::io::Result<()> {
    std::fs::remove_dir(path).or_else(|_| std::fs::remove_file(path))
}

/// The entries of a directory that may not be there at all. A `node_modules`
/// that cannot be read is a profile nothing has installed into yet, which is
/// not a failure of the sweep.
fn read(dir: &Path) -> Vec<std::fs::DirEntry> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

/// The file that says a pnpm run in this profile did not get to finish.
///
/// Written before pnpm starts and removed once it has exited on its own.
/// What leaves it behind is the one path nothing can clean up from: [`stop`]
/// kills pnpm because the app is quitting, and the thread that would remove
/// this is racing the process exit. A file still here on the next run is that
/// having happened, and the next run's [`repair`] is what it is for.
///
/// A spawn that never got pnpm started leaves it too, which is why neither the
/// file nor the line the panel prints about it claims more than it knows: the
/// last run did not finish, and the directory is worth a look.
const UNFINISHED: &str = ".dsh-desktop-unfinished";

fn unfinished(app: &AppHandle) -> bool {
    profile_dir(app).join(UNFINISHED).is_file()
}

/// Best effort, and in both directions: a marker that could not be written
/// costs the next run its announcement, and one that could not be removed costs
/// it a sweep that finds nothing. Neither is worth failing a plugin run over.
fn mark(app: &AppHandle) {
    let dir = profile_dir(app);
    // No profile yet — dsh creates it on the run that is about to start, and
    // there is nothing in it for a killed pnpm to leave half-written.
    if !dir.is_dir() {
        return;
    }

    let path = dir.join(UNFINISHED);
    if let Err(error) = std::fs::write(&path, b"") {
        eprintln!("dsh-desktop: could not write {}: {error}", path.display());
    }
}

fn unmark(app: &AppHandle) {
    let path = profile_dir(app).join(UNFINISHED);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("dsh-desktop: could not remove {}: {error}", path.display()),
    }
}

/// Whether a hand-typed spec is something this app is willing to install.
///
/// The panel's other field is a list of ids looked up in the preset manifest, so
/// a name that is not on it is refused before anything runs. This one is free
/// text and goes straight into the argument list of `dsh plugin add`, where pnpm
/// takes a great deal more than a package name: a tarball URL, a `file:` path,
/// `git+ssh://`, a local directory. Each of those installs code from somewhere
/// that never passed through a registry, and each is reachable from any script
/// running in the window — `dsh-window://` is recognised on every top-level
/// navigation, whoever made it, so the payload is the only thing there is to be
/// strict about. See [`crate::controls::is_web_link`], which is the same
/// argument about the other sharp verb on that channel.
///
/// What is left through is what the panel actually offers: a registry spec, and
/// the `github:owner/repo` its placeholder shows. That is a deliberate hole —
/// a repository is not a registry — and it is here because installing a plugin
/// straight from GitHub is a feature of this box rather than an oversight in it.
/// What it does buy is the two forms that are only ever an attack: a payload
/// already sitting on the disk, which needs no network and no publishing at all,
/// and any other scheme's idea of where to fetch from.
///
/// The leading `-` goes with them for a second reason: these are `args`, so
/// `--registry=…` would be read as a flag to pnpm rather than as a package.
fn is_package_spec(spec: &str) -> bool {
    if spec.is_empty() || spec.starts_with('-') || spec.contains(['\\', ' ', '\t']) {
        return false;
    }

    match spec.split_once(':') {
        // A scheme, and only one of them is allowed. This is also what turns
        // away `C:/…`, whose drive letter parses as one.
        Some((scheme, rest)) => scheme == "github" && is_repository(rest),
        None => is_registry_spec(spec),
    }
}

/// `[@scope/]name[@range]`.
fn is_registry_spec(spec: &str) -> bool {
    // The range separator, if one was typed. A scoped name opens with `@`, which
    // is why it is the *last* one and why position zero is not it.
    let (name, range) = match spec.rfind('@') {
        Some(at) if at > 0 => (&spec[..at], Some(&spec[at + 1..])),
        _ => (spec, None),
    };

    let ranged = match range {
        None => true,
        // `1.2.3`, `latest`, `^1.0.0`, `~2.1`, `1.x`, `*`. Not a `/`, which is
        // what every path and URL form needs to say where it points.
        Some(range) => {
            !range.is_empty()
                && range.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '.' | '-' | '+' | '^' | '~' | '>' | '<' | '=' | '*' | '|')
                })
        }
    };

    ranged
        && match name.strip_prefix('@') {
            // The one `/` a package name may contain, and only after a scope.
            Some(scoped) => match scoped.split_once('/') {
                Some((scope, bare)) => is_name_part(scope) && is_name_part(bare),
                None => false,
            },
            None => is_name_part(name),
        }
}

/// What follows `github:` — `owner/repo`, optionally pinned with `#<ref>`.
fn is_repository(rest: &str) -> bool {
    let (path, reference) = match rest.split_once('#') {
        Some((path, reference)) => (path, Some(reference)),
        None => (rest, None),
    };

    let Some((owner, repo)) = path.split_once('/') else {
        return false;
    };

    is_name_part(owner)
        && is_name_part(repo)
        && match reference {
            None => true,
            // A branch, a tag or a commit. Slashes are ordinary in branch names.
            Some(reference) => {
                !reference.is_empty()
                    && reference
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/'))
            }
        }
}

/// One segment of a name — a scope, a package, a repository owner. npm's own
/// rule, minus anything that could be read as a path or, in the leading
/// position, as a flag.
fn is_name_part(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with(['.', '_', '-'])
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// The package name a pnpm spec installs under, as far as it can be known
/// without fetching anything.
///
/// A registry spec is its own name once the version range is cut off. Anything
/// exotic — `github:owner/repo`, a tarball URL, a path — resolves to whatever
/// the fetched manifest declares, which nothing here can work out, so those
/// answer `None` and are treated as "not known to be ours".
fn spec_name(spec: &str) -> Option<String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(['/', '\\', ':']) && !spec.starts_with('@') {
        return None;
    }
    without_range(spec)
}

/// A `name@version` with the version range cut off, or `None` when what is
/// left is not usable as a name.
///
/// A scoped name keeps its leading `@`, so the separator is the *last* one and
/// only when something precedes it. Shared by [`spec_name`] and
/// [`pnpm_blamed`]: one reads a spec the user typed and the other a spec pnpm
/// printed, but `@scope/pkg@1.2.3` has to come apart the same way in both, and
/// it came apart in two places here before it came apart in one.
fn without_range(spec: &str) -> Option<String> {
    let name = match spec.rfind('@') {
        Some(at) if at > 0 => &spec[..at],
        _ => spec,
    };
    let name = name.trim();
    (!name.is_empty() && !name.contains(' ')).then(|| name.to_string())
}

/// Turn a failed run into something the user can act on.
///
/// Every other failure in this module names a cause and a next step — a broken
/// pnpm shim, an unwritable npm prefix, the `allowBuilds` key to add. The
/// fallback did not: an exit code and "the output is above" leaves a user who
/// clicked a button in a panel to work out a pnpm policy from its log. The
/// codes pnpm names are the reliable part of that log, so they are what this
/// switches on.
fn diagnose(app: &AppHandle, outcome: &Outcome, removing: bool) -> String {
    if outcome.flagged(RELEASE_AGE) {
        let workspace = profile_dir(app).join("pnpm-workspace.yaml");
        let path = workspace.display();

        // Removal reaches here only after the retry with the policy lifted has
        // *also* failed, so the advice cannot be "turn the policy off" — that
        // was just tried. Naming the attempt is what stops the user from being
        // sent to do it again by hand.
        //
        // Both are kept to a couple of lines. This lands in the panel's footer
        // note, beside the buttons and directly under pnpm's own output — the
        // detail is already on screen, so a paragraph restating it only
        // crowds the row. What the note owes the user is the one thing the log
        // does not say: what to do next.
        return if removing {
            t!(
                "卸载仍被 pnpm 的 minimumReleaseAge 拦着——跳过这项检查重试过一次，还是失败。这项设置来自这台机器，可能在 {}，也可能在全局配置里。",
                "The removal is still blocked by pnpm's minimumReleaseAge — it was retried once with the check skipped and failed again. The setting comes from this machine: look in {}, or in a global pnpm config.",
                path
            )
        } else {
            // Not so on install: here the policy is doing its job, so this says
            // what it is before saying how to relax it.
            t!(
                "要装的包比 pnpm 的 minimumReleaseAge 冷却期新——这项检查用来挡住刚被投毒的版本。可以过一会儿再装，或在确认可信后往 {} 加一行 minimumReleaseAge: 0。",
                "Something being installed is newer than pnpm's minimumReleaseAge cooldown — the check that keeps a freshly compromised version out. Try again later, or, if you trust it, add minimumReleaseAge: 0 to {}.",
                path
            )
        };
    }

    // Not split by `removing`, unlike the refusal above: what this says is
    // about the state of a directory, and that is the same state whichever verb
    // walked into it.
    if outcome.stuck {
        return t!(
            "pnpm 清不掉 {} 里的一个路径——装到一半留下的断链会这样，这次已经替你清过一遍了。如果还是失败：完全退出 dsh（含托盘图标）后删掉整个 node_modules 再装一次，里面的插件都能从 package.json 装回来。",
            "pnpm could not clear a path in {} — dangling links from an install that did not finish do this, and this run already swept them once. If it keeps failing: quit dsh completely, tray icon included, then delete the whole node_modules and install again. Everything in it comes back from package.json.",
            profile_dir(app).join("node_modules").display()
        );
    }

    t!(
        "dsh plugin 退出码 {}。上面是它的完整输出。",
        "dsh plugin exited with code {}. Its full output is above.",
        outcome.code
    )
}

/// Put pnpm where the dsh we are about to run will find it.
///
/// `npm install -g pnpm`, into the same global prefix the app's dsh lives in, so
/// that [`crate::dsh::apply_path`] puts it on the child's PATH along with
/// everything else. Downloading a standalone pnpm would mean a second installer
/// in this app — a fetch, a checksum, an archive to unpack, a mirror list to
/// walk — to arrive at a binary npm can place in one command.
fn ensure_pnpm(app: &AppHandle, log: &Log) -> Result<(), String> {
    // A pnpm that is there and runs is the whole check. A pnpm that is there and
    // does *not* run has to be named: reinstalling over a dangling symlink is
    // what npm is about to be asked to do, and if that fails the user needs to
    // know it was already broken rather than merely absent.
    //
    // Both arms are built into a `String` before logging. `t!` hands back a
    // `&'static str` with no arguments and a `String` with them, so taking the
    // owned form in both keeps this a single `log` call instead of two that
    // differ only by an `&`.
    let announce = match crate::dsh::tool(app, PNPM) {
        Tool::Ready => return Ok(()),
        Tool::Missing => t!(
            "没有找到 pnpm，先安装它（dsh 的插件安装是转发给 pnpm 的）…",
            "No pnpm found; installing it first (dsh forwards plugin installs to pnpm)…"
        )
        .to_string(),
        Tool::Broken(why) => t!(
            "已有的 pnpm 无法运行。{}正在重新安装…",
            "The pnpm already here cannot run. {}Reinstalling it now…",
            why
        ),
    };
    log(&announce);

    let mut npm = crate::dsh::npm(app).ok_or_else(|| {
        t!(
            "找不到 npm，无法安装 pnpm。",
            "no npm to install pnpm with."
        )
        .to_string()
    })?;
    // The major dsh is developed against, and a single JS package; 12 is a
    // wrapper plus a 54 MB native binary. See `$PnpmSpec` in the bootstrap
    // scripts, which install the same one.
    npm.args(["install", "-g", "pnpm@11"]);

    // Where it goes is chosen rather than left to npm; see `tool_prefix`. Two
    // failures come from letting npm decide: an `EACCES` on a prefix under
    // `/usr` or `/usr/local` that the user cannot write to, and a success into
    // some prefix that is not the one `search_path` looks in — a pnpm that
    // exists and cannot be found.
    //
    // `--prefix` rather than a `PATH` trick, because it is npm's own answer to
    // this question and it is what `install-deps.sh` already passes for dsh.
    let prefix = crate::dsh::tool_prefix(app);
    if let Some(prefix) = prefix.as_deref() {
        npm.arg("--prefix").arg(prefix);
        log(&t!(
            "把 pnpm 装到 {}",
            "Installing pnpm into {}",
            prefix.display()
        ));
    }

    // Only the exit code matters here: this runs npm, not pnpm, so there are no
    // `ERR_PNPM_*` codes to switch on.
    match run(npm, log)?.code {
        // npm exiting 0 is not the same as pnpm being runnable: it will report
        // success having written a shim whose target the next step cannot
        // execute, or into a prefix nothing on the search path looks at. The
        // claim this function makes is that pnpm runs, so it is checked.
        0 => match crate::dsh::tool(app, PNPM) {
            Tool::Ready => {
                if let Some(prefix) = prefix.as_deref() {
                    claim_pnpm(prefix);
                }
                log(t!("pnpm 安装完成。", "pnpm installed."));
                Ok(())
            }
            Tool::Broken(why) => Err(t!(
                "npm 报告 pnpm 安装成功，但它仍然无法运行。{}",
                "npm reported pnpm installed, but it still cannot run. {}",
                why
            )),
            Tool::Missing => Err(t!(
                "npm 报告 pnpm 安装成功，但在 dsh 会搜索的目录里找不到它。",
                "npm reported pnpm installed, but it is not in any directory dsh searches."
            )
            .to_string()),
        },
        // A prefix was chosen above precisely so that the permission failure
        // cannot happen, so this is no longer assumed to be one. It is still
        // *checked*, and both halves of the answer matter: which directory npm
        // was aimed at, and whether the machine's own global prefix is one the
        // user cannot write to.
        //
        // The unwritable prefix is reported whenever there is one, including
        // when a `--prefix` of our own was passed. Those coexist: `tool_prefix`
        // falls back to the app's own directory exactly because the machine's
        // prefix was unwritable, so on the `/usr` Node this is all about, the
        // install is aimed somewhere writable *and* the standing problem is
        // still worth naming — it is why dsh and pnpm are not on the user's own
        // PATH, and moving npm's prefix is what fixes that for good.
        code => Err(match (prefix, crate::dsh::unwritable_prefix(app)) {
            // Aimed at a directory of ours, and the machine's global prefix is
            // also unwritable: say both, so neither the target nor the advice
            // has to be guessed at.
            (Some(target), Some(blocked)) => t!(
                "安装 pnpm 失败（npm 退出码 {}），目标目录是 {}。另外，npm 的全局目录 {} 不可写——把它换到你自己拥有的位置可以一并解决终端里找不到 dsh 的问题：npm config set prefix ~/.npm-global（并把 ~/.npm-global/bin 加进 PATH）。上面是 npm 的完整输出。",
                "Installing pnpm failed (npm exit code {}) with {} as the target. Separately, npm's global directory {} is not writable — pointing it at a prefix you own also fixes dsh not being found in your terminal: npm config set prefix ~/.npm-global (and add ~/.npm-global/bin to your PATH). npm's full output is above.",
                code,
                target.display(),
                blocked.display()
            ),
            // Installed into a directory this app picked and can write to, and
            // nothing else is known to be blocked — so permissions are not it.
            (Some(target), None) => t!(
                "安装 pnpm 失败（npm 退出码 {}），目标目录是 {}。这不是权限问题——上面是 npm 的完整输出，通常是网络或注册表访问失败。",
                "Installing pnpm failed (npm exit code {}) with {} as the target. This is not a permission problem — npm's full output is above, and it is usually a network or registry failure.",
                code,
                target.display()
            ),
            // No prefix of our own to aim at, so npm chose, and it chose one the
            // user cannot write to: the plain permission case.
            (None, Some(blocked)) => t!(
                "安装 pnpm 失败（npm 退出码 {}）：全局目录 {} 不可写，需要管理员权限。可以把 npm 的全局目录换到你自己拥有的位置再重试：npm config set prefix ~/.npm-global（并把 ~/.npm-global/bin 加进 PATH）。",
                "Installing pnpm failed (npm exit code {}): the global directory {} is not writable and needs administrator rights. Point npm at a prefix you own and retry: npm config set prefix ~/.npm-global (and add ~/.npm-global/bin to your PATH).",
                code,
                blocked.display()
            ),
            (None, None) => t!(
                "安装 pnpm 失败，npm 退出码 {}。上面是它的完整输出。",
                "installing pnpm failed; npm exited with code {}. Its full output is above.",
                code
            ),
        }),
    }
}

/// The file [`ensure_pnpm`] drops in a prefix to say that the pnpm in it is
/// ours.
///
/// Nothing else writes one, which is the whole point: a pnpm without it was
/// installed by the user, and `uninstall-dsh` leaves it alone. Kept as a file
/// beside the install rather than as a field in the bootstrap marker because
/// pnpm is per-prefix — a machine with three Nodes can end up with three, and
/// the marker records one of everything — and because the scripts are what read
/// it, in a mode that is handed a Node rather than the marker's.
///
/// The name is spelled again in `install-deps.sh` and `install-deps.ps1`, which
/// are the readers. Changing it here means changing it there.
const PNPM_MARK: &str = ".dsh-owns-pnpm";

/// Record that the pnpm now in `prefix` is one this app installed.
///
/// Best effort. A prefix that cannot be written to is not a failure of the
/// install that just succeeded — npm had to write there for it to succeed at all
/// — and the only cost of a missing file is a pnpm that outlives the dsh it came
/// for, which is exactly where this app was before the file existed.
fn claim_pnpm(prefix: &std::path::Path) {
    let mark = prefix.join(PNPM_MARK);
    if let Err(error) = std::fs::write(&mark, b"") {
        eprintln!(
            "dsh-desktop: could not record that {} is ours: {error}",
            mark.display()
        );
    }
}

/// What a finished child left behind: its exit code, the pnpm error codes its
/// output named, and the packages those errors named.
///
/// The output itself is not kept. A failing pnpm run can be thousands of lines
/// and all of them have already gone to the panel; what the callers need is the
/// much smaller question of *which* known failure this was, so only the
/// `ERR_PNPM_*` tokens are retained — see [`Outcome::flagged`] — along with the
/// package names a supply-chain refusal listed, which decide whether the
/// refusal is about this install at all. See [`Outcome::blamed`].
struct Outcome {
    code: i32,
    codes: HashSet<String>,
    blamed: HashSet<String>,
    /// Whether the run died on a path it could not delete or replace. Not an
    /// `ERR_PNPM_*` code, which is why it is a field of its own rather than one
    /// more entry in `codes`: this failure comes out of pnpm's Rust half, which
    /// reports an OS error and no code at all. See [`pnpm_stuck`].
    stuck: bool,
}

impl Outcome {
    /// Whether pnpm named this error code, e.g.
    /// `ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION`.
    fn flagged(&self, code: &str) -> bool {
        self.codes.contains(code)
    }

    /// The packages a supply-chain refusal named, without their versions.
    fn blamed(&self) -> &HashSet<String> {
        &self.blamed
    }
}

/// pnpm prints its error codes as bare `ERR_PNPM_…` tokens, one per failure, in
/// a line that also carries prose. Matching the token rather than the whole
/// line keeps this working across pnpm's phrasing changes, and bounds what is
/// held from a run whose output is otherwise unbounded.
fn pnpm_codes(line: &str) -> impl Iterator<Item = String> + '_ {
    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| word.starts_with("ERR_PNPM_"))
        .map(str::to_string)
}

/// The package a supply-chain refusal blames, if this line is one.
///
/// pnpm lists each rejected entry on its own indented line, in the shape
/// `name@version was published at <date>, within the minimumReleaseAge cutoff
/// (<date>)`. Only the name is taken: the question these answer is *which
/// package* is holding the install up, not which version of it.
///
/// Anchored on the ` was published at ` phrase rather than on indentation,
/// because indentation is shared with every other list pnpm prints. A line
/// that does not carry the phrase is not one of these.
fn pnpm_blamed(line: &str) -> Option<String> {
    let spec = line.trim().split(" was published at ").next()?.trim();
    if spec == line.trim() {
        return None;
    }

    without_range(spec)
}

/// Whether this line is pnpm failing to delete or replace a path.
///
/// The one failure in this module that pnpm reports with no error code to
/// switch on, and the one the panel used to hand over as a bare exit code — a
/// user who clicked a button being shown `os error 5` and left to work out that
/// the fix is a directory this app put there.
///
/// The first mark is the exact wording of the Windows failure [`repair`]
/// exists for, and it is the one that carries the case: pnpm wraps the failing
/// path across several lines, so `os error 5` can arrive split down the middle
/// — `(os error` on one line and `5)` on the next — while the phrase itself
/// stays whole. The rest are the same event in the words other parts of pnpm
/// use: a path that will not go away, whether because it is a directory link on
/// Windows, because something holds it open, or because the account cannot
/// write there. All four end at the same advice, which is what makes them one
/// case rather than four.
///
/// `EACCES` is deliberately not among them. It is the store or the npm prefix
/// being unwritable — a different directory, with a different fix, and
/// [`crate::dsh::unwritable_prefix`] already names it where it happens.
fn pnpm_stuck(line: &str) -> bool {
    const MARKS: [&str; 4] = [
        "failed to clear non-directory dirent",
        "os error 5",
        "EPERM",
        "EBUSY",
    ];

    MARKS.iter().any(|mark| line.contains(mark))
}

/// Run a child to completion, putting every line either stream produces through
/// `log`, and answer with its exit code and the pnpm error codes it named.
///
/// Both streams, interleaved as they arrive: pnpm writes its progress to one and
/// its warnings — including the `allowBuilds` instruction this module
/// deliberately does not act on — to the other, and a user reading a failure
/// needs them in the order they happened.
fn run(mut command: Command, log: &Log) -> Result<Outcome, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Both npm and pnpm turn colour off for a pipe on their own. This is for
        // the one that decides otherwise: the panel prints what it is given as
        // text, and an escape sequence there is line noise in front of the
        // message the user is trying to read.
        .env("NO_COLOR", "1");

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    // pnpm is a process tree of its own, and this one runs for minutes.
    #[cfg(unix)]
    crate::server::group_leader(&mut command);

    // Claimed before the spawn, so two callers cannot both end up in the slot
    // with one of the children left unowned.
    let mut running = RUNNING.lock().unwrap();
    if running.is_some() {
        return Err(t!(
            "已经有一个插件安装在进行中。",
            "a plugin install is already running."
        )
        .to_string());
    }
    // An update check started before this would re-sync the manifest from
    // what it read before pnpm changed it. See [`captured`].
    stop_checks();

    let mut child = crate::server::tethered(command).map_err(|error| error.to_string())?;
    let stdout = child.stdout.take().ok_or("stdout is piped")?;
    let stderr = child.stderr.take().ok_or("stderr is piped")?;

    #[cfg(windows)]
    let job = crate::server::Job::hold(&child);

    *running = Some(Running {
        child,
        #[cfg(windows)]
        _job: job,
    });
    drop(running);

    // One channel for both streams, so the reader below sees them in the order
    // they were written rather than one after the other. It closes when both
    // sending halves have been dropped, which is both streams at EOF.
    let (tx, rx) = channel();
    pump(stdout, tx.clone());
    pump(stderr, tx);

    let mut codes = HashSet::new();
    let mut blamed = HashSet::new();
    let mut stuck = false;
    for line in rx {
        crate::server::echo("plugin", &line);
        codes.extend(pnpm_codes(&line));
        blamed.extend(pnpm_blamed(&line));
        stuck |= pnpm_stuck(&line);
        log(&line);
    }

    let mut running = RUNNING.lock().unwrap();
    // Taken by `stop`: the app is on its way out and killed this.
    let Some(active) = running.as_mut() else {
        return Err(t!("安装已中断。", "the install was interrupted.").to_string());
    };
    // The pipes are both at EOF, so the child has exited or is a syscall away
    // from it, and this wait is the syscall.
    let status = active.child.wait().map_err(|error| error.to_string());
    *running = None;

    Ok(Outcome {
        code: status?.code().unwrap_or(-1),
        codes,
        blamed,
        stuck,
    })
}

/// How much of one line reaches the panel. Lines are split on newlines only, so
/// a progress display that redraws itself with carriage returns arrives as one
/// line as long as the run takes — and every line becomes a `window.eval`.
const LINE_LIMIT: usize = 400;

fn pump<R: Read + Send + 'static>(stream: R, tx: std::sync::mpsc::Sender<String>) {
    std::thread::spawn(move || {
        for mut line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some((cut, _)) = line.char_indices().nth(LINE_LIMIT) {
                line.truncate(cut);
                line.push('…');
            }
            if tx.send(line).is_err() {
                return;
            }
        }
    });
}

/// Kill an install that is still running. Called on the way out, alongside the
/// bootstrap's own [`crate::dsh::stop`].
pub fn stop() {
    if let Some(mut running) = RUNNING.lock().unwrap().take() {
        crate::server::kill_tree(&mut running.child);
    }
}

/// Whether the panel has ever been shown. It opens once by itself — on a first
/// launch, and once for an existing install on the release that added it —
/// because a panel nobody knows about is a panel nobody opens, and the whole
/// point of it is the user who cannot reach these plugins any other way.
pub fn guided(app: &AppHandle) -> bool {
    remembered(app, GUIDED)
}

pub fn mark_guided(app: &AppHandle) {
    remember(app, GUIDED);
}

/// The panel has been shown. See [`guided`].
const GUIDED: &str = "plugins-guided";

/// [`SIGNAL`] has had its one offer. See [`adopt`].
const ADOPTED: &str = "signal-adopted";

/// Whether a launch has already done the thing `name` stands for.
///
/// Both markers are empty files. What either one records is that something
/// happened once, and a file either is there or is not — there is nothing to
/// put inside it that its own presence does not already say.
fn remembered(app: &AppHandle, name: &str) -> bool {
    marker(app, name).is_some_and(|path| path.exists())
}

/// Record that it happened. Failing to is not worth stopping for: the cost is
/// the same launch doing the same thing once more next time.
fn remember(app: &AppHandle, name: &str) {
    let Some(path) = marker(app, name) else { return };

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&path, b"") {
        eprintln!("dsh-desktop: could not record {name}: {error}");
    }
}

fn marker(app: &AppHandle, name: &str) -> Option<PathBuf> {
    Some(crate::dsh::app_dir(app)?.join(name))
}

/// The ids and free-text spec a `dsh-window://plugins-install` navigation
/// carries. Both may be empty, which the install rejects rather than this.
pub fn requested(url: &tauri::Url) -> (Vec<String>, Option<String>) {
    let mut ids = Vec::new();
    let mut spec = None;

    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "ids" => ids = commas(&value),
            "spec" => {
                let typed = value.trim().to_string();
                spec = (!typed.is_empty()).then_some(typed);
            }
            _ => {}
        }
    }

    (ids, spec)
}

/// Whether a `dsh-window://plugins-install` navigation asks for the folder or
/// `.tgz` [`pick_local`] holds as well. A flag and not a path, which is the
/// point.
pub fn local_asked(url: &tauri::Url) -> bool {
    url.query_pairs().any(|(key, value)| key == "local" && value == "1")
}

/// Ask for a plugin's folder — or, with `tarball`, its packed `.tgz` — with the
/// system's own picker, and remember it for the next install.
///
/// This is the hole [`is_package_spec`] does not leave in the text box, opened
/// somewhere a script cannot reach. Anything in the window can make the
/// navigation that gets here, but all it gets is a dialog on screen: the path
/// comes only from the user choosing one in it, and stays on this side of the
/// channel.
///
/// The two install differently. A folder becomes a `link:` to the folder
/// itself, so an edit there is live after the next restart of dsh — which is
/// what someone installing their own plugin from disk is usually after. A
/// `.tgz` is unpacked into the profile as a copy, but pnpm records it as a
/// `file:` path to the archive and goes back to it on a fresh install, so the
/// file has to stay where it was.
///
/// On the main thread, where every platform wants its dialogs, but not inside
/// the navigation callback this was signalled from: queued behind it, so the
/// webview is not left waiting on a modal.
pub fn pick_local(app: &AppHandle, tarball: bool) {
    use tauri::Manager;

    let handle = app.clone();
    let queued = app.run_on_main_thread(move || {
        let mut dialog = rfd::FileDialog::new();
        if let Some(window) = handle.get_webview_window("main") {
            dialog = dialog.set_parent(&window);
        }
        let picked = if tarball {
            dialog
                .set_title(t!("选择插件的 .tgz 包", "Choose the plugin's .tgz"))
                .add_filter("npm package (.tgz)", &["tgz"])
                .pick_file()
        } else {
            dialog
                .set_title(t!("选择插件所在的文件夹", "Choose the plugin's folder"))
                .pick_folder()
        };
        let Some(path) = picked else {
            return;
        };

        // pnpm would take either wrong and fail a minute later, deep in its own
        // output; this says the same thing straight away. The extension is what
        // pnpm itself goes by to read a path as a tarball rather than a folder.
        let refused = if tarball {
            (!is_tarball(&path)).then(|| {
                t!(
                    "{} 不是 .tgz 文件。",
                    "{} is not a .tgz file.",
                    path.display()
                )
            })
        } else {
            (!path.join("package.json").is_file()).then(|| {
                t!(
                    "{} 里没有 package.json，不像是一个插件。",
                    "{} has no package.json in it, so it is not a plugin.",
                    path.display()
                )
            })
        };
        if let Some(said) = refused {
            crate::controls::eval(
                &handle,
                &format!(
                    "window.__dshPluginPicked && window.__dshPluginPicked(null, {})",
                    serde_json::Value::from(said)
                ),
            );
            return;
        }

        let shown = path.display().to_string();
        if let Ok(mut picked) = PICKED.lock() {
            *picked = Some(path);
        }
        crate::controls::eval(
            &handle,
            &format!(
                "window.__dshPluginPicked && window.__dshPluginPicked({})",
                serde_json::Value::from(shown)
            ),
        );
    });
    if let Err(error) = queued {
        eprintln!("dsh-desktop: could not open the folder picker: {error}");
    }
}

/// A file pnpm will read as a packed package: `.tgz`, or `.tar.gz` spelled out.
fn is_tarball(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    path.is_file() && (name.ends_with(".tgz") || name.ends_with(".tar.gz"))
}

/// The package names a `dsh-window://plugins-remove` navigation carries. What
/// is not installed is dropped by [`remove`], not here.
pub fn wanted_gone(url: &tauri::Url) -> Vec<String> {
    url.query_pairs()
        .find(|(key, _)| key == "names")
        .map(|(_, value)| commas(&value))
        .unwrap_or_default()
}

/// One comma-separated field of a panel navigation.
fn commas(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// Take plugins back out again, under the same two conditions the install runs
/// under: pnpm has to be there, and `dsh web` has to be down while the directory
/// it reads its plugins out of is rewritten.
///
/// No `-w` here. pnpm's refusal to touch a workspace root without one is
/// `add`'s alone — `remove` at the same root is not questioned.
pub fn remove(app: &AppHandle, names: &[String], log: &Log) -> Result<(), String> {
    // Only what the manifest actually lists, and split the way the manifest
    // lists it. The panel builds its cards out of the same two halves, so a
    // name on neither did not come from the panel — and `dsh plugin remove` is
    // not the place to find out what else it would have done with it.
    let holdings = holdings(&profile_manifest(app));
    let wanted = |residue: bool| -> Vec<String> {
        holdings
            .iter()
            .filter(|(_, _, stale)| *stale == residue)
            .filter(|(held, _, _)| names.iter().any(|name| name == held))
            .map(|(held, _, _)| held.clone())
            .collect()
    };

    let stale = wanted(true);
    let names = wanted(false);

    if names.is_empty() && stale.is_empty() {
        return Err(t!(
            "选中的插件不在这个 profile 里，没有可卸载的。",
            "nothing selected is installed in this profile."
        )
        .to_string());
    }

    // Residue first, and without pnpm anywhere near it. There is no dependency
    // for pnpm to take out, so `dsh plugin remove` would hand it a name it does
    // not hold, come back non-zero, and — this being the whole of how the state
    // arose — skip the reconcile that would have cleared the layer stack. See
    // [`audit`]. What is left behind is the package directory, which pnpm prunes
    // on its next successful run and which dsh stops loading the moment its name
    // is off the stack.
    if !stale.is_empty() {
        log(&t!(
            "正在从 profile 的层列表里摘掉残留：{}",
            "Taking residue off the profile's layer stack: {}",
            stale.join(" ")
        ));
        forget_bundles(app, &stale).map_err(|why| {
            t!(
                "无法改写 profile 清单：{}",
                "the profile manifest could not be rewritten: {}",
                why
            )
        })?;
    }

    // Nothing pnpm has to be started for. Which is worth returning early over:
    // everything below this waits on dsh, on pnpm, and on a `repair` walk of
    // `node_modules`, for a removal that is already done.
    if names.is_empty() {
        log(t!("残留已清掉。", "The residue is gone."));
        return Ok(());
    }

    let dsh = crate::dsh::current(app).ok_or_else(|| {
        // The same two cases as in `install`; see the note there.
        match crate::dsh::tool(app, DSH) {
            Tool::Broken(why) => t!(
                "找到了 dsh，但它无法运行。{}请先重新安装 dsh：npm install -g @deepseek-ai/dsh",
                "dsh is here but cannot run. {}Reinstall dsh first: npm install -g @deepseek-ai/dsh",
                why
            ),
            _ => t!(
                "这台机器上还没有装好的 dsh。",
                "there is no working dsh on this machine."
            )
            .to_string(),
        }
    })?;

    ensure_pnpm(app, log)?;
    // A removal rewrites `node_modules` exactly as an install does, so it walks
    // into the same residue and is stopped by it the same way.
    repair(app, log);

    log(&t!("正在卸载：{}", "Removing: {}", names.join(" ")));

    // Built twice, because the retry below needs a `Command` of its own — they
    // are not reusable once run.
    let removal = || {
        let mut command = Command::new(&dsh.bin);
        command.args(["plugin", "--profile", PROFILE, "remove"]);
        command.args(&names);
        crate::dsh::apply_path(app, &mut command);
        command
    };

    // See `install`: held across both runs, cleared only once pnpm has exited.
    mark(app);
    let mut outcome = run(removal(), log)?;

    // A removal stopped by the release-age cooldown is retried once with the
    // policy lifted for this one child, because the policy cannot be protecting
    // anything here: removing a dependency only ever takes installed code away.
    // What it *does* do is fail the removal over unrelated lockfile entries that
    // happen to be too new (pnpm/pnpm#10071), which is a wall the user has no
    // way through from a panel with one button on it.
    //
    // The env var, specifically. `--config.minimumReleaseAge=0` is silently
    // dropped by pnpm 12's Rust CLI while the env overlay is honored
    // (pnpm/pnpm#13929), so the flag would look like a fix and change nothing.
    if outcome.code != 0 && outcome.flagged(RELEASE_AGE) {
        log(t!(
            "卸载被 pnpm 的 minimumReleaseAge 拦下了。卸载不会引入新代码，正在跳过这项检查重试…",
            "The removal was blocked by pnpm's minimumReleaseAge. Removing adds no code, so retrying with that check skipped…"
        ));

        let mut retry = removal();
        retry.env("PNPM_CONFIG_MINIMUM_RELEASE_AGE", "0");
        outcome = run(retry, log)?;
    }

    unmark(app);

    match outcome.code {
        0 => {
            log(t!("插件已卸载。", "Plugins removed."));
            Ok(())
        }
        // As in `install`: a broken shim is a different problem from a missing
        // one, and only one of them is fixed by installing pnpm again.
        127 => Err(match crate::dsh::tool(app, PNPM) {
            Tool::Broken(why) => {
                t!("dsh 无法运行 pnpm。{}", "dsh could not run pnpm. {}", why)
            }
            _ => t!(
                "dsh 找不到 pnpm。卸载插件同样需要它。",
                "dsh could not find pnpm. Removing a plugin needs it too."
            )
            .to_string(),
        }),
        _ => Err(diagnose(app, &outcome, true)),
    }
}

/// Hand the profile directory to the file manager, for the one thing this module
/// will not do on the user's behalf — see the module docs.
pub fn open_directory(app: &AppHandle) {
    use tauri_plugin_opener::OpenerExt;

    let directory = profile_dir(app);
    // It does not exist until dsh has initialized the profile, which the first
    // install does; opening a missing path is an error dialog from the file
    // manager rather than from us.
    if let Err(error) = std::fs::create_dir_all(&directory) {
        eprintln!("dsh-desktop: could not create {}: {error}", directory.display());
    }
    if let Err(error) = app.opener().open_path(directory.to_string_lossy(), None::<&str>) {
        eprintln!("dsh-desktop: could not open the profile directory: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        dependencies_in, holdings, installed_bundles, is_package_spec, local_asked, local_spec, parse,
        parse_outdated, pnpm_blamed, pnpm_codes, pnpm_stuck, requested, spec_name,
        engagement, named_in, stale_bundles, stall_watch, sweep, wanted_gone, with_bundles,
        without_bundles, Outcome, BUNDLED, IN_BOX, PRESETS, RELEASE_AGE, SIGNAL, STALLED,
    };

    /// A repair aimed at one plugin takes that one off and leaves the rest
    /// where they are. This is the whole of what "set aside only the named one"
    /// means to the profile.
    #[test]
    fn a_targeted_repair_takes_off_only_what_it_named() {
        let (taken, record) = engagement(
            names(&["dshmarket", "dsh-web-search-free", "dsh-vendor-login"]),
            Vec::new(),
            &names(&["dsh-web-search-free"]),
        );

        assert_eq!(taken, names(&["dsh-web-search-free"]));
        assert_eq!(record, names(&["dsh-web-search-free"]));
    }

    /// The record holds what was asked for, not what happened to be on the
    /// stack at the time. A name already off it -- a second call, or a profile
    /// caught between a remove and the reconcile that follows -- still has to
    /// be recorded, or nothing will ever put it back.
    #[test]
    fn the_record_keeps_a_name_that_was_already_off_the_stack() {
        let (taken, record) = engagement(
            names(&["dshmarket"]),
            Vec::new(),
            &names(&["dsh-web-search-free"]),
        );

        assert!(taken.is_empty());
        assert_eq!(record, names(&["dsh-web-search-free"]));
    }

    /// Replaying the record is what every start does while safe mode lasts. It
    /// must not widen: a launch that took everything off again would undo a
    /// repair the user aimed at one plugin and hand them the outage they were
    /// spared.
    #[test]
    fn replaying_the_record_does_not_widen_a_targeted_repair() {
        let record = names(&["dsh-web-search-free"]);
        // dsh put the others back when it reconciled after the last pnpm run,
        // which is the state this call exists for.
        let on_stack = names(&["dshmarket", "dsh-web-search-free", "dsh-vendor-login"]);

        let (taken, kept) = engagement(on_stack, record.clone(), &record);

        assert_eq!(taken, names(&["dsh-web-search-free"]));
        assert_eq!(kept, record, "the record grew on a replay");
    }

    /// The record accumulates across repairs rather than being replaced, so a
    /// second plugin set aside later does not free the first.
    #[test]
    fn a_second_repair_keeps_the_first_one_recorded() {
        let (taken, record) = engagement(
            names(&["dshmarket", "dsh-vendor-login"]),
            names(&["dsh-web-search-free"]),
            &names(&["dshmarket"]),
        );

        assert_eq!(taken, names(&["dshmarket"]));
        assert_eq!(record, names(&["dsh-web-search-free", "dshmarket"]));
    }

    fn names(all: &[&str]) -> Vec<String> {
        all.iter().map(|name| (*name).to_string()).collect()
    }

    /// The card's text, read the way the stall report reads it: by looking for
    /// the plugins that are actually installed rather than by parsing dsh's
    /// sentence. Both shapes the boot page produces carry the name.
    #[test]
    fn the_stalled_card_names_the_plugin_that_did_not_come_up() {
        let installed = names(&["dsh-web-search-free", "dshmarket", "dsh-vendor-login"]);

        // What the audit throws, verbatim.
        let thrown = "HARNESSFailed to load pluginsweb boot: 1 entry did not activate
                      dsh-web-search-free: pending (waiting for service: settingsScope)";
        assert_eq!(
            named_in(installed.clone(), thrown),
            names(&["dsh-web-search-free"])
        );

        // The other path: an entry the loader marked failed, which the card
        // lists as a bare name.
        assert_eq!(
            named_in(installed.clone(), "HARNESSFailed to load pluginsdshmarket"),
            names(&["dshmarket"])
        );

        // More than one is a real answer, and so is none: a boot that stopped
        // on dsh's own bundles has nothing here to blame.
        assert_eq!(
            named_in(installed.clone(), "dshmarket dsh-vendor-login").len(),
            2
        );
        assert!(named_in(installed, "Failed to load plugins").is_empty());
    }

    /// The channel is reachable from any page that runs script, so what comes
    /// back off it decides nothing on its own. A name that is not installed is
    /// not a plugin this app will offer to do anything about, however the page
    /// spells it.
    #[test]
    fn a_page_cannot_blame_a_plugin_that_is_not_installed() {
        let installed = names(&["dshmarket"]);

        for said in [
            "dsh-web-search-free: pending",
            "../../etc/passwd",
            "@deepseek-ai/dsh-base",
            "",
        ] {
            assert!(named_in(installed.clone(), said).is_empty(), "for {said:?}");
        }
    }
    use std::path::{Path, PathBuf};
    use tauri::Url;

    /// The watcher is one end of three couplings it cannot check at runtime,
    /// and this is where each of them is written down.
    ///
    /// The two `data-` attributes are dsh's, and the test cannot reach dsh to
    /// confirm them — what it pins is that this side still reads *those two*
    /// and not a class name or a sentence, which is the property that makes the
    /// watcher survive a dsh redesign. The comment above `stall_watch` says
    /// where they come from.
    #[test]
    fn the_watcher_reads_the_attributes_dshs_boot_page_marks_itself_with() {
        let script = stall_watch();

        assert!(script.contains("[data-dsh-boot]"), "the overlay is not looked for");
        assert!(
            script.contains("[data-dsh-boot-spinner]"),
            "the spinner is not looked for, so a boot still running reads as a failed one"
        );

        // Neither of the two things that do not survive a dsh build: the card's
        // classes are rewritten by the bundler, and its text can be reworded or
        // translated.
        assert!(
            !script.contains("Failed to load plugins"),
            "the watcher matches dsh's wording, which is not ours to depend on"
        );
        assert!(!script.contains("className") && !script.contains("classList"));

        // Fired once. A boot page renders more than once on the way down --
        // every `setState` calls `render` -- and a verb sent per render would
        // be a dialog per render.
        assert!(script.contains("told"), "the watcher has no latch");
    }

    /// The other end of the channel: the verb the page sends has to be one the
    /// navigation handler turns into an action. A rename on either side alone
    /// is a report that silently goes nowhere.
    #[test]
    fn the_verb_the_watcher_sends_is_one_the_window_acts_on() {
        let sent = format!("{}://{}", crate::controls::SCHEME, STALLED);
        assert!(stall_watch().contains(&sent), "the script sends something else");

        let url = Url::parse(&sent).expect("a verb that parses");
        assert!(
            matches!(
                crate::controls::action(&url),
                Some(crate::controls::Action::PluginsStalled(_))
            ),
            "{sent} is not a verb the window recognises"
        );
    }

    /// Verbatim from `dsh plugin --profile web outdated --no-table` on a real
    /// profile, trailing line and all: pnpm exits 1 when it found something, so
    /// dsh says pnpm failed on every run that has an answer in it. That line
    /// must not become a plugin, and the answer above it must survive it.
    #[test]
    fn reads_what_pnpm_outdated_actually_prints() {
        let printed = "dshmarket\n1.45.1 => 1.47.0\ndsh: pnpm failed in profile \
                       directory /home/u/.dsh/profiles/web\n";

        assert_eq!(
            parse_outdated(printed),
            vec![(
                "dshmarket".to_string(),
                "1.45.1".to_string(),
                "1.47.0".to_string()
            )]
        );
    }

    /// More than one, which is the shape a blank line separates. The name is
    /// taken from the line above the arrow, so a separator between entries must
    /// not shift the pairing by one.
    #[test]
    fn reads_several_outdated_plugins() {
        let printed = "dshmarket\n1.45.1 => 1.47.0\n\ndsh-vendor-login\n0.2.0 => 0.3.1\n";

        assert_eq!(
            parse_outdated(printed),
            vec![
                (
                    "dshmarket".to_string(),
                    "1.45.1".to_string(),
                    "1.47.0".to_string()
                ),
                (
                    "dsh-vendor-login".to_string(),
                    "0.2.0".to_string(),
                    "0.3.1".to_string()
                ),
            ]
        );
    }

    /// Nothing outdated is the common answer and has to read as an empty list
    /// rather than as anything else; so does output in a shape this has never
    /// seen, which is the only honest reading of it.
    #[test]
    fn an_answer_with_no_entries_is_no_entries() {
        assert!(parse_outdated("").is_empty());
        assert!(parse_outdated("\n\n").is_empty());
        assert!(parse_outdated("dsh: pnpm failed in profile directory /x\n").is_empty());

        // An arrow with nothing above it: not an entry, and not a reason to
        // take the line before the file.
        assert!(parse_outdated("1.0.0 => 2.0.0\n").is_empty());

        // An arrow whose halves are missing.
        assert!(parse_outdated("dshmarket\n=>\n").is_empty());
    }

    /// What pnpm prints that has an arrow in it and is still not an update.
    /// The first is verbatim from pnpm 9 and 10 on a package whose latest
    /// release is deprecated — which it prints even when that release is the
    /// one installed.
    #[test]
    fn an_arrow_to_something_that_is_not_newer_is_not_an_update() {
        assert!(parse_outdated("request\n2.88.2 => Deprecated\n").is_empty());
        assert!(parse_outdated("dshmarket\nmissing => 1.66.22\n").is_empty());
        // A mirror whose `latest` is behind what is installed.
        assert!(parse_outdated("dshmarket\n1.66.22 => 1.66.21\n").is_empty());
        assert!(parse_outdated("dshmarket\n1.66.22 => 1.66.22\n").is_empty());

        // And a real one beside them still comes through.
        assert_eq!(
            parse_outdated("request\n2.88.2 => Deprecated\n\ndsh-agy\n0.4.0 => 0.4.6\n"),
            vec![("dsh-agy".to_string(), "0.4.0".to_string(), "0.4.6".to_string())]
        );
    }

    /// `dependencies_in` reads a parsed manifest now, because `listing` parses
    /// the file once and asks it two questions. What a manifest that will not
    /// parse at all comes out as is `profile_manifest`'s answer — `Value::Null`
    /// — which is what this hands over for the unparseable cases below.
    fn dependencies_of(manifest: &str) -> Vec<(String, String)> {
        dependencies_in(&serde_json::from_str(manifest).unwrap_or(serde_json::Value::Null))
    }

    fn codes(line: &str) -> Vec<String> {
        pnpm_codes(line).collect()
    }

    /// The exact shape pnpm prints under a release-age refusal, taken from a
    /// real failure. Only the name is wanted, and a scoped name must survive
    /// having its version cut off.
    #[test]
    fn reads_the_package_a_refusal_blames() {
        assert_eq!(
            pnpm_blamed(
                "  dshmarket@1.36.0 was published at 2026-08-28T15:38:44.000Z, within the minimumReleaseAge cutoff (2026-08-27T17:12:08.726Z)"
            )
            .as_deref(),
            Some("dshmarket")
        );
        assert_eq!(
            pnpm_blamed("  @scope/pkg@2.0.0 was published at 2026-01-01T00:00:00.000Z").as_deref(),
            Some("@scope/pkg")
        );
        // Every other line pnpm prints, including the headline that carries the
        // error code, is not one of these.
        assert_eq!(pnpm_blamed("Progress: resolved 42, reused 0"), None);
        assert_eq!(
            pnpm_blamed("[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] 2 lockfile entries failed"),
            None
        );
    }

    /// What a spec installs under, so a refusal can be matched against what was
    /// asked for. An exotic spec resolves to a name only the fetched manifest
    /// knows, so it must not guess.
    #[test]
    fn reads_the_name_a_spec_installs_under() {
        assert_eq!(spec_name("dshmarket").as_deref(), Some("dshmarket"));
        assert_eq!(spec_name("dshmarket@1.36.0").as_deref(), Some("dshmarket"));
        assert_eq!(spec_name("@scope/pkg@^2").as_deref(), Some("@scope/pkg"));
        assert_eq!(spec_name("@scope/pkg").as_deref(), Some("@scope/pkg"));
        assert_eq!(spec_name("github:owner/repo"), None);
        assert_eq!(spec_name(""), None);
    }

    /// The distinction the install retry turns on: a refusal naming only
    /// packages nobody asked for is stale lockfile baggage, while one naming a
    /// package on the command line is the check doing its job.
    #[test]
    fn tells_stale_lockfile_entries_from_the_install() {
        let blamed: std::collections::HashSet<String> =
            ["dshmarket".to_string()].into_iter().collect();

        let installing_something_else: std::collections::HashSet<String> =
            [spec_name("dsh-web-search-free").unwrap()].into_iter().collect();
        assert!(blamed.iter().all(|n| !installing_something_else.contains(n)));

        let installing_the_blamed: std::collections::HashSet<String> =
            [spec_name("dshmarket@1.36.0").unwrap()].into_iter().collect();
        assert!(blamed.iter().all(|n| installing_the_blamed.contains(n)));
    }

    /// The line from the failure this was written for, verbatim: pnpm puts the
    /// code in brackets alongside prose, so the token has to come out of a line
    /// that is not just the token.
    #[test]
    fn a_release_age_failure_is_recognised() {
        let outcome = Outcome {
            code: 1,
            codes: codes("[ERR_PNPM_MINIMUM_RELEASE_AGE_VIOLATION] 2 lockfile entries failed verification:")
                .into_iter()
                .collect(),
            blamed: Default::default(),
            stuck: false,
        };

        assert!(outcome.flagged(RELEASE_AGE));
    }

    /// Only `ERR_PNPM_*` tokens are kept, and punctuation around them is not
    /// part of the token — otherwise the bracketed form above would never match
    /// the bare constant.
    #[test]
    fn only_pnpm_error_codes_are_kept() {
        assert_eq!(codes("Progress: resolved 42, reused 0"), Vec::<String>::new());
        assert_eq!(
            codes(" ERR_PNPM_FETCH_404  ERR_OTHER_THING error"),
            vec!["ERR_PNPM_FETCH_404"]
        );
    }

    /// The retry in [`super::remove`] lifts the cooldown through the
    /// environment, not through `--config.minimumReleaseAge=0`, because pnpm
    /// 12's Rust CLI silently ignores that flag while honoring the env overlay
    /// (pnpm/pnpm#13929). A flag would look like a fix and change nothing, so
    /// the spelling of the variable is worth pinning.
    #[test]
    fn the_cooldown_is_lifted_through_the_environment() {
        let source = include_str!("plugins.rs");

        assert!(source.contains(r#".env("PNPM_CONFIG_MINIMUM_RELEASE_AGE", "0")"#));

        // Built rather than written out, because a literal spelling the flag
        // out would appear in this file and match itself. The flag does appear
        // in prose above, explaining why it is not used; what must not appear
        // is the flag being passed as an argument.
        let flag = format!("{}{}", "--config.minimum", "-release-age");
        assert!(!source.contains(&format!("arg(\"{flag}")));
        assert!(!source.contains(&format!("\"{flag}=0\"")));
    }

    /// A run that named a different pnpm failure must not be reported as the
    /// release-age one — the whole point of switching on the code.
    #[test]
    fn an_unrelated_failure_is_not_release_age() {
        let outcome = Outcome {
            code: 1,
            codes: codes("[ERR_PNPM_NO_MATCHING_VERSION] no matching version")
                .into_iter()
                .collect(),
            blamed: Default::default(),
            stuck: false,
        };

        assert!(!outcome.flagged(RELEASE_AGE));
    }

    /// The list that actually ships, read the way the app reads it. Every entry
    /// has to survive [`parse`] — one that does not is silently missing from the
    /// panel — and only the entries that say so are ticked.
    #[test]
    fn the_shipped_list_parses() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join(PRESETS);
        let raw = std::fs::read_to_string(&path).expect("the shipped preset list");
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&raw).expect("the preset list is a JSON array");

        let presets = parse(&raw);
        assert_eq!(presets.len(), entries.len(), "an entry was dropped by parse");

        for (preset, entry) in presets.iter().zip(&entries) {
            assert_eq!(
                preset.checked,
                entry.get("checked").and_then(serde_json::Value::as_bool) == Some(true),
                "{} is ticked when the file does not say so",
                preset.id
            );
            assert!(!preset.spec.is_empty(), "{} has no spec", preset.id);
            // A section is never empty, so the panel always has a group to put
            // an entry in — including one written before sections existed.
            assert!(
                !preset.section.is_empty(),
                "{} has an empty section",
                preset.id
            );
        }
    }

    /// A preset is drawn in the language the app is in.
    ///
    /// Reads the language rather than setting it, the way [`crate::i18n`]'s own
    /// test does: the switch is one atomic for the whole process, and a test
    /// that moved it would move it under every other test running beside it.
    #[test]
    fn a_preset_reads_in_the_language_the_app_is_in() {
        let raw = r#"[{
            "id": "x", "spec": "x",
            "name": "中文名", "nameEn": "English name",
            "description": "中文说明", "descriptionEn": "English description"
        }]"#;

        let mut parsed = parse(raw);
        let preset = parsed.pop().expect("the entry survives parse");

        let (name, description) = if crate::i18n::chinese() {
            ("中文名", "中文说明")
        } else {
            ("English name", "English description")
        };
        assert_eq!(preset.name, name);
        assert_eq!(preset.description, description);
    }

    /// And one with no English half is still offered, in Chinese. That is the
    /// point of the fallback: a plugin worth suggesting should not wait on a
    /// translation to appear in the panel at all.
    #[test]
    fn an_untranslated_preset_is_still_offered() {
        let raw = r#"[{"id": "x", "spec": "x", "name": "中文名", "description": "中文说明"}]"#;

        let mut parsed = parse(raw);
        let preset = parsed.pop().expect("the entry survives parse");

        assert_eq!(preset.name, "中文名");
        assert_eq!(preset.description, "中文说明");
    }

    /// A shipped string that is really Chinese has an English half.
    ///
    /// [`parse`] falls back to the Chinese one where there is no other, so
    /// that an entry can be offered before it has been translated. That
    /// fallback is also how Chinese text gets into an English panel: nothing
    /// fails, the row simply reads in the wrong language, and the only person
    /// who would notice is running the app in English. Which is what shipped
    /// — the bundled plugin was `会话信号` in both.
    ///
    /// Keyed off the Chinese half rather than a list of fields that must be
    /// translated: a name that is the same in both languages — a bare product
    /// name — would otherwise need a second field that only ever repeats its
    /// neighbour. Every entry shipping today happens to be translated; the
    /// rule is what lets one that does not need to be skip it.
    #[test]
    fn a_preset_string_written_in_chinese_has_an_english_half() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join(PRESETS);
        let raw = std::fs::read_to_string(&path).expect("the shipped preset list");
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&raw).expect("the preset list is a JSON array");

        for entry in &entries {
            let id = entry
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("an entry with no id");

            for (zh, en) in [("name", "nameEn"), ("description", "descriptionEn")] {
                let chinese = entry
                    .get(zh)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if chinese.is_ascii() {
                    continue;
                }

                let english = entry.get(en).and_then(serde_json::Value::as_str);
                assert!(
                    english.is_some_and(|value| !value.trim().is_empty()),
                    "{id} has a Chinese `{zh}` and no `{en}`, so it reads in Chinese \
                     in an English panel"
                );
            }
        }
    }

    /// The plugin this app ships inside itself, checked against the plugin
    /// itself.
    ///
    /// Three things have to line up and none is checked anywhere else. The
    /// spec has to name a directory that is really there — `bundled:` is
    /// resolved at install time, so a rename shows up as an install that
    /// cannot find itself. And the preset's `package` has to be the name that
    /// directory installs under, because that name is what "already
    /// installed" is decided against: get it wrong and the panel offers the
    /// plugin forever, to a user who already has it. And the preset's `id` has
    /// to be that name too, because `adopt` asks for this one preset by id and
    /// `install` looks ids up in the list — a drift there breaks only the
    /// automatic install, which is the one nobody is watching.
    #[test]
    fn the_plugin_that_ships_inside_the_app_is_the_one_the_list_names() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the repository root");
        let raw = std::fs::read_to_string(root.join("src-tauri/resources").join(PRESETS))
            .expect("the shipped preset list");

        let mut found = 0;
        for preset in parse(&raw) {
            let Some(name) = preset.spec.strip_prefix(BUNDLED) else {
                continue;
            };
            found += 1;

            let manifest = root.join(name).join("package.json");
            let manifest = std::fs::read_to_string(&manifest)
                .unwrap_or_else(|_| panic!("{} names {}, which is not here", preset.id, name));
            let manifest: serde_json::Value =
                serde_json::from_str(&manifest).expect("the plugin manifest is JSON");

            assert_eq!(
                manifest.get("name").and_then(serde_json::Value::as_str),
                Some(preset.package.as_str()),
                "{} would install under a different name than the list expects",
                preset.id
            );
            assert_eq!(
                preset.package, SIGNAL,
                "the gate in `signalling` names a different plugin than the list ships"
            );
            // And the id, because `adopt` installs this preset by naming it —
            // `install` looks its `ids` up in the list, so an id that drifted
            // off the package name would leave the first-launch install
            // failing with "no preset called dsh-desktop-signal" while
            // everything a user can reach by hand kept working.
            assert_eq!(
                preset.id, SIGNAL,
                "`adopt` asks for this preset by id and would not find it"
            );
        }

        assert_eq!(found, 1, "the signal plugin should be on the shipped list");
    }

    /// The gate every notification passes: the plugin is there, or it is not.
    ///
    /// Read out of the same set the panel calls "already installed", so the
    /// two cannot disagree — a panel saying the plugin is in while the menu
    /// says notifications are unavailable would be unanswerable.
    #[test]
    fn notifications_wait_on_the_plugin_that_feeds_them() {
        let holding = |manifest: &str| {
            let manifest: serde_json::Value = serde_json::from_str(manifest).expect("a manifest");
            super::installed_in(&manifest).contains(SIGNAL)
        };

        assert!(holding(
            r#"{"dependencies":{"dsh-desktop-signal":"link:/somewhere"}}"#
        ));
        // Listed as a profile layer but not as a dependency, which is what a
        // hand-edited profile looks like. Still installed.
        assert!(holding(
            r#"{"dsh":{"profile":{"bundles":["@deepseek-ai/dsh-base","dsh-desktop-signal"]}}}"#
        ));

        assert!(!holding(r#"{"dependencies":{"dshmarket":"^1.40.0"}}"#));
        assert!(!holding("{}"), "an empty profile signals nothing");
        assert!(!holding("null"), "no profile at all signals nothing");
    }

    /// A path with a space handed to pnpm on Windows arrives quoted, and
    /// nowhere else does.
    ///
    /// The reasoning is in [`super::local_spec`]; this is the part that would
    /// silently stop being true. An unquoted path through Program Files does
    /// not fail the install — it installs two dependencies named after the halves
    /// of the path and exits 0.
    #[test]
    fn a_local_path_survives_the_shell_dsh_forwards_through() {
        let path = ["C:", "Program Files", "dsh-desktop", "resources", "plugin"]
            .join(std::path::MAIN_SEPARATOR_STR);
        let quoted = local_spec(Path::new(&path));

        if cfg!(windows) {
            assert!(quoted.starts_with('"') && quoted.ends_with('"'), "{quoted}");
            assert!(quoted.contains("Program Files"));
        } else {
            assert!(!quoted.contains('"'), "{quoted}");
        }
    }

    /// Without a space there is nothing to protect, and a quote would reach a
    /// dsh that runs pnpm without a shell as part of the path.
    #[test]
    fn a_local_path_without_a_space_goes_bare() {
        let path = [
            "C:",
            "Users",
            "me",
            ".dsh",
            ".dsh-desktop",
            "bundled",
            "plugin",
        ]
        .join(std::path::MAIN_SEPARATOR_STR);
        assert_eq!(local_spec(Path::new(&path)), path);
    }

    /// [`super::copy_tree`] is what `stage_bundled` walks a plugin directory
    /// out with. Nested files have to come along, and a name that is already
    /// at the destination is replaced rather than skipped.
    #[test]
    fn copy_tree_takes_nested_files_and_replaces_what_is_there() {
        let root = std::env::temp_dir().join(format!(
            "dsh-desktop-copy-tree-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let from = root.join("from");
        let to = root.join("to");
        std::fs::create_dir_all(from.join("lib")).unwrap();
        std::fs::write(from.join("package.json"), b"{\"name\":\"x\"}").unwrap();
        std::fs::write(from.join("lib").join("index.js"), b"export default 1").unwrap();

        std::fs::create_dir_all(to.join("lib")).unwrap();
        std::fs::write(to.join("lib").join("index.js"), b"stale").unwrap();
        std::fs::write(to.join("gone.txt"), b"should not survive stage_bundled").unwrap();

        super::copy_tree(&from, &to).unwrap();

        assert_eq!(
            std::fs::read_to_string(to.join("lib").join("index.js")).unwrap(),
            "export default 1"
        );
        assert!(to.join("package.json").is_file());
        // `copy_tree` itself merges; `stage_bundled` is what removes the old
        // directory first, which is why a stale sibling is still here.
        assert!(to.join("gone.txt").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Only a `link:` range names a path. A registry range, which is what
    /// every non-bundled plugin records, is not one — and must not be read as
    /// a path, or a version like `1.2.3` would look like a relative directory.
    #[test]
    fn only_a_link_range_names_a_path() {
        assert_eq!(
            super::link_target("link:C:\\somewhere\\plugin"),
            Some(PathBuf::from("C:\\somewhere\\plugin"))
        );
        assert_eq!(
            super::link_target("link:/home/user/.dsh/.dsh-desktop/bundled/plugin"),
            Some(PathBuf::from("/home/user/.dsh/.dsh-desktop/bundled/plugin"))
        );
        assert_eq!(super::link_target("^1.0.0"), None);
        assert_eq!(super::link_target("1.2.3"), None);
        assert_eq!(super::link_target("github:owner/repo"), None);
        assert_eq!(super::link_target(""), None);
    }

    /// Everything that is not [`BUNDLED`] is passed through untouched, quotes
    /// included — a registry spec never goes near a filesystem path.
    #[test]
    fn an_ordinary_preset_spec_is_left_alone() {
        // `spec_for` needs an `AppHandle` for the bundled arm only, so the
        // pass-through is what is readable here: the prefix is the whole test.
        assert!(!"dshmarket".starts_with(BUNDLED));
        assert!("bundled:plugin".starts_with(BUNDLED));
        assert_eq!("bundled:plugin".strip_prefix(BUNDLED), Some("plugin"));
    }

    /// The two groups the panel draws, both actually present in the shipped
    /// list. A typo in one of these names is a heading the panel renders empty
    /// and a plugin that quietly falls to the end of the list.
    #[test]
    fn the_shipped_list_is_grouped() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join(PRESETS);
        let raw = std::fs::read_to_string(&path).expect("the shipped preset list");
        let presets = parse(&raw);

        for group in ["recommended", "authored"] {
            assert!(
                presets.iter().any(|preset| preset.section == group),
                "nothing is in the {group} group"
            );
        }
    }

    /// An entry from before sections existed still lands in a group.
    #[test]
    fn an_entry_without_a_section_is_recommended() {
        let presets = parse(
            r#"[{"id":"a","spec":"a","name":"A","description":"d"},
                {"id":"b","spec":"b","name":"B","description":"d","section":"  "}]"#,
        );

        assert_eq!(presets.len(), 2);
        assert!(presets.iter().all(|preset| preset.section == "recommended"));
    }

    #[test]
    fn reads_what_the_profile_holds() {
        let manifest = r#"{
            "dependencies": { "dshmarket": "^1.14.1", "dsh-better-sidebar": "^0.3.0" },
            "dsh": { "profile": { "bundles": ["@deepseek-ai/dsh-base", "dshmarket"] } }
        }"#;

        let held = dependencies_of(manifest);

        assert_eq!(held.len(), 2);
        assert!(held
            .iter()
            .any(|(name, range)| name == "dshmarket" && range == "^1.14.1"));
        // The layer stack is not a list of things to offer removing: the two
        // `@deepseek-ai` entries on it are the profile itself.
        assert!(!held.iter().any(|(name, _): &(String, String)| name.starts_with("@deepseek-ai")));
    }

    #[test]
    fn a_profile_holding_nothing_offers_nothing() {
        // dsh drops the key entirely when the last dependency goes.
        assert!(dependencies_of(r#"{"name":"dsh-profile-web"}"#).is_empty());
        assert!(dependencies_of("{}").is_empty());
        assert!(dependencies_of("not json at all").is_empty());
    }

    #[test]
    fn reads_a_list_of_names() {
        let url = Url::parse("dsh-window://plugins-remove?names=dshmarket,,%20dsh-better-sidebar%20")
            .expect("a URL");

        assert_eq!(
            wanted_gone(&url),
            vec!["dshmarket".to_string(), "dsh-better-sidebar".to_string()]
        );
    }

    /// A `plugins-install` navigation, as the panel builds one.
    fn asked(query: &str) -> (Vec<String>, Option<String>) {
        requested(&Url::parse(&format!("dsh-window://plugins-install?{query}")).expect("a URL"))
    }

    #[test]
    fn reads_a_list_of_ids() {
        let (ids, spec) = asked("ids=dshmarket,dsh-notification");

        assert_eq!(ids, ["dshmarket", "dsh-notification"]);
        assert!(spec.is_none());
    }

    #[test]
    fn reads_a_typed_spec() {
        let (ids, spec) = asked("ids=&spec=github%3Aowner%2Frepo");

        assert!(ids.is_empty());
        assert_eq!(spec.as_deref(), Some("github:owner/repo"));
    }

    /// An empty box is not a spec, and a trailing comma is not an id.
    #[test]
    fn drops_the_empty_parts() {
        let (ids, spec) = asked("ids=a,,b,&spec=%20%20");

        assert_eq!(ids, ["a", "b"]);
        assert!(spec.is_none());
    }

    /// The picked folder is asked for by a flag, and nothing else turns it on —
    /// least of all a path where the flag should be.
    #[test]
    fn asks_for_the_picked_folder_only_by_flag() {
        let url = |query: &str| {
            Url::parse(&format!("dsh-window://plugins-install?{query}")).expect("a URL")
        };

        assert!(local_asked(&url("ids=&spec=&local=1")));
        assert!(!local_asked(&url("ids=&spec=")));
        assert!(!local_asked(&url("local=0")));
        assert!(!local_asked(&url("local=C%3A%5Cplugin")));
    }
    /// What a user actually types into the panel's box.
    #[test]
    fn takes_the_package_names_a_plugin_is_published_under() {
        for spec in [
            "dsh-plugin-thing",
            "@dsh/plugin-thing",
            "@dsh/plugin-thing@1.2.3",
            "@dsh/plugin-thing@latest",
            "dsh-plugin-thing@^1.0.0",
            "dsh-plugin-thing@~2.1",
            "dsh-plugin-thing@1.x",
            "dsh-plugin-thing@*",
            "a.b_c-d",
            "github:owner/repo",
            "github:owner/repo#main",
            "github:owner/repo#feature/x",
            "github:owner/repo#0b1f2e3",
        ] {
            assert!(is_package_spec(spec), "{spec} is a package name");
        }
    }

    /// Every shape pnpm would also accept, each of which fetches code from
    /// somewhere no registry ever saw. See [`is_package_spec`].
    #[test]
    fn refuses_everything_that_is_not_a_package_name() {
        for spec in [
            "",
            "https://example.com/payload.tgz",
            "http://example.com/payload.tgz",
            "file:../payload",
            "file:///C:/payload",
            "git+ssh://git@example.com/o/r.git",
            "gitlab:owner/repo",
            "github:owner",
            "github:owner/repo#",
            "github:../../evil",
            "owner/repo",
            "../payload",
            "./payload",
            "/abs/payload",
            "C:\\payload",
            ".hidden",
            "-g",
            "--registry=http://example.com",
            "two words",
            "@dsh",
            "@dsh/",
            "@/name",
            "name@",
            "name@1.2.3/../..",
            "name@file:../payload",
        ] {
            assert!(!is_package_spec(spec), "{spec} is not a package name");
        }
    }

    /// The failure this module could not previously say anything about, in the
    /// words it arrived in — from a Windows machine whose profile still held
    /// the links of an install that had been killed partway through.
    #[test]
    fn a_path_that_will_not_go_away_is_recognised() {
        assert!(pnpm_stuck(
            "  ╰─▶ failed to clear non-directory dirent at \"C:\\Users\\me\\.dsh\\profiles\\web\\node_modules\\dsh-web-search-free\": 拒绝访问。 (os error 5)"
        ));
        assert!(pnpm_stuck("EPERM: operation not permitted, unlink"));
        assert!(pnpm_stuck("EBUSY: resource busy or locked, rmdir"));

        // The ordinary output of a run that is going fine, and the one failure
        // that is explicitly somebody else's: see the note on `pnpm_stuck`.
        assert!(!pnpm_stuck("Progress: resolved 8, reused 1, downloaded 0, added 0"));
        assert!(!pnpm_stuck(
            "Packages are hard linked from the content-addressable store to the virtual store."
        ));
        assert!(!pnpm_stuck("EACCES: permission denied, mkdir '/usr/lib/node_modules'"));
    }

    /// What the sweep is allowed to touch. The dangling link is the residue an
    /// interrupted install leaves; everything else in a `node_modules` is
    /// either working or none of its business, and deleting a working link
    /// would take a plugin out from under the user.
    #[test]
    fn clears_only_the_links_whose_target_is_gone() {
        let scratch = Scratch::new("sweep");
        let modules = scratch.dir("node_modules");

        // A package linked in the way pnpm links one, with its store entry
        // still where the link says it is.
        link_dir(&scratch.dir("store/live"), &modules.join("live"));

        // The same, with the store entry gone: what a killed pnpm leaves.
        let gone = scratch.dir("store/gone");
        link_dir(&gone, &modules.join("dangling"));
        std::fs::remove_dir_all(&gone).expect("the store entry goes");

        // And the scoped shape, which is one level further down.
        let scoped = scratch.dir("store/scoped");
        scratch.dir("node_modules/@scope");
        link_dir(&scoped, &modules.join("@scope").join("dangling"));
        std::fs::remove_dir_all(&scoped).expect("the store entry goes");

        // Real directories and files, which are not links at all.
        scratch.dir("node_modules/.pnpm");
        std::fs::write(modules.join(".modules.yaml"), b"").expect("the state file");

        let mut cleared = sweep(&modules);
        cleared.sort();
        assert_eq!(cleared, vec!["@scope/dangling", "dangling"]);

        assert!(std::fs::symlink_metadata(modules.join("dangling")).is_err());
        assert!(
            std::fs::symlink_metadata(modules.join("@scope").join("dangling")).is_err(),
            "the scoped link is still there"
        );
        assert!(modules.join("live").is_dir(), "a working link was deleted");
        assert!(modules.join(".pnpm").is_dir());
        assert!(modules.join(".modules.yaml").is_file());
    }

    /// Link a directory the way pnpm links a package into `node_modules`.
    ///
    /// A junction on Windows, and not by preference: `symlink_dir` there needs
    /// a privilege a test runner does not have, `mklink /J` needs none — and a
    /// junction is what pnpm actually creates, so it is also the case worth
    /// testing. It is the one `remove_file` cannot delete.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("the link");

        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .expect("mklink runs");
            assert!(
                made.status.success(),
                "mklink /J {} {}: {}{}",
                link.display(),
                target.display(),
                String::from_utf8_lossy(&made.stdout),
                String::from_utf8_lossy(&made.stderr)
            );
        }
    }

    /// The two halves the panel draws, told apart. A dependency is a plugin; a
    /// name left on the layer stack without one is residue, and the profile's
    /// own foundation is neither and must never be offered for removal.
    #[test]
    fn holdings_tells_a_plugin_from_what_is_left_on_the_stack() {
        let manifest = serde_json::json!({
            "dependencies": { "dshmarket": "^1.41.0" },
            "dsh": { "profile": { "bundles": [
                "@deepseek-ai/dsh-base",
                "@deepseek-ai/dsh-web-app",
                "dshmarket",
                "dsh-antigravity",
            ] } }
        });

        let held = holdings(&manifest);

        assert_eq!(
            held,
            vec![
                ("dshmarket".to_string(), "^1.41.0".to_string(), false),
                ("dsh-antigravity".to_string(), String::new(), true),
            ],
        );
        for (name, _, _) in &held {
            assert!(
                !name.starts_with(IN_BOX),
                "{name} is dsh's own and is not this panel's to offer"
            );
        }
    }

    /// What [`super::audit`] deletes out of the user's manifest, and the three
    /// things that have to be true before it does. Each guard is given an entry
    /// that only it rejects, so a guard quietly dropped fails this.
    #[test]
    fn stale_bundles_needs_every_guard_to_agree() {
        let scratch = Scratch::new("stale-bundles");
        let modules = scratch.dir("node_modules");
        // Not a dependency, but installed — dsh resolves it, so it loads, and
        // taking it off the stack would be this app removing a working plugin.
        std::fs::write(
            scratch.dir("node_modules/still-here").join("package.json"),
            b"{\"name\":\"still-here\"}",
        )
        .expect("the installed package");

        let manifest = serde_json::json!({
            "dependencies": { "dshmarket": "^1.41.0" },
            "dsh": { "profile": { "bundles": [
                // In-box: not dependencies and not under this node_modules,
                // because dsh resolves them out of its own installation. The
                // third is the one no list of names would have had in it — a
                // bundle a later dsh puts on the stack by itself.
                "@deepseek-ai/dsh-base",
                "@deepseek-ai/dsh-web-app",
                "@deepseek-ai/dsh-not-shipped-yet",
                // A dependency, so pnpm owns it.
                "dshmarket",
                "still-here",
                // Nothing holds this one and nothing can load it.
                "dsh-antigravity",
            ] } }
        });

        assert_eq!(
            stale_bundles(&manifest, &modules),
            vec!["dsh-antigravity".to_string()]
        );
    }

    /// The repair, against the file it repairs. Only the named entry goes, and
    /// what comes back is byte-for-byte what dsh would have written — same key
    /// order, same two-space indent, same trailing newline — so a repair does
    /// not show up as a reformat the next time dsh writes the file.
    #[test]
    fn without_bundles_takes_one_line_and_leaves_the_file_alone() {
        let before = concat!(
            "{\n",
            "  \"name\": \"dsh-profile-web\",\n",
            "  \"private\": true,\n",
            "  \"dependencies\": {\n",
            "    \"dshmarket\": \"^1.41.0\"\n",
            "  },\n",
            "  \"dependenciesMeta\": {},\n",
            "  \"dsh\": {\n",
            "    \"profile\": {\n",
            "      \"bundles\": [\n",
            "        \"@deepseek-ai/dsh-base\",\n",
            "        \"dshmarket\",\n",
            "        \"dsh-antigravity\"\n",
            "      ]\n",
            "    }\n",
            "  }\n",
            "}\n",
        );

        let after = without_bundles(before, &["dsh-antigravity".to_string()]).expect("a rewrite");

        assert_eq!(after, before.replace(",\n        \"dsh-antigravity\"", ""));
    }

    /// A manifest with no layer stack at all, and one that will not parse. The
    /// first is a profile dsh has not written yet and is not an error; the
    /// second must not be overwritten with a guess at what it meant.
    #[test]
    fn without_bundles_leaves_what_it_does_not_understand() {
        let plain = "{\n  \"name\": \"dsh-profile-web\"\n}\n";
        assert_eq!(
            without_bundles(plain, &["anything".to_string()]).expect("a rewrite"),
            plain
        );

        assert!(without_bundles("{ not json", &[]).is_err());
    }

    /// What a safe launch takes off, against a stack with all three kinds of
    /// name on it. dsh's own stay, whether or not this app has heard of them.
    #[test]
    fn installed_bundles_leaves_dshs_own_alone() {
        let manifest = serde_json::json!({
            "dsh": { "profile": { "bundles": [
                "@deepseek-ai/dsh-base",
                "@deepseek-ai/dsh-web-app",
                "@deepseek-ai/dsh-not-shipped-yet",
                "dsh-web-search-free",
                "dshmarket",
            ] } }
        });

        assert_eq!(
            installed_bundles(&manifest),
            vec!["dsh-web-search-free".to_string(), "dshmarket".to_string()]
        );
    }

    /// Out and back again. What the round trip has to preserve is the order the
    /// plugins had among themselves — the stack is a layer order, and two
    /// plugins that swapped places are a different composition.
    #[test]
    fn safe_mode_puts_the_stack_back_as_it_found_it() {
        let before = concat!(
            "{\n",
            "  \"dsh\": {\n",
            "    \"profile\": {\n",
            "      \"bundles\": [\n",
            "        \"@deepseek-ai/dsh-base\",\n",
            "        \"dsh-web-search-free\",\n",
            "        \"dshmarket\",\n",
            "        \"dsh-desktop-signal\"\n",
            "      ]\n",
            "    }\n",
            "  }\n",
            "}\n",
        );

        let manifest: serde_json::Value = serde_json::from_str(before).expect("a manifest");
        let taken = installed_bundles(&manifest);

        let safe = without_bundles(before, &taken).expect("a rewrite");
        assert_eq!(
            installed_bundles(&serde_json::from_str(&safe).expect("a manifest")),
            Vec::<String>::new(),
            "a safe launch composes dsh's own bundles and nothing else"
        );

        assert_eq!(with_bundles(&safe, &taken).expect("a rewrite"), before);
    }

    /// The reconcile this has to survive: removing one plugin in safe mode puts
    /// the others back on the stack, so leaving safe mode must not then list
    /// them twice. And a plugin pnpm has actually removed never goes back —
    /// that is the caller's rule, so what is checked here is only that a name
    /// already present is left alone.
    #[test]
    fn with_bundles_adds_nothing_that_is_already_there() {
        let raw = concat!(
            "{\n",
            "  \"dsh\": {\n",
            "    \"profile\": {\n",
            "      \"bundles\": [\n",
            "        \"@deepseek-ai/dsh-base\",\n",
            "        \"dshmarket\"\n",
            "      ]\n",
            "    }\n",
            "  }\n",
            "}\n",
        );

        let names = ["dshmarket".to_string(), "dsh-web-search-free".to_string()];
        let after = with_bundles(raw, &names).expect("a rewrite");

        assert_eq!(
            after,
            raw.replace(
                "        \"dshmarket\"\n",
                "        \"dshmarket\",\n        \"dsh-web-search-free\"\n"
            )
        );
    }

    /// A profile with no layer stack is one safe mode cannot have taken these
    /// names off, so it is not one to write a stack onto. Same for a manifest
    /// that will not parse.
    #[test]
    fn with_bundles_refuses_a_manifest_it_did_not_come_from() {
        assert!(with_bundles("{\n  \"name\": \"x\"\n}\n", &["a".to_string()]).is_err());
        assert!(with_bundles("{ not json", &[]).is_err());
    }

    /// A plugin off the shipped list is drawn with the name, description and
    /// icon its own package gives, rather than as its bare package name.
    #[test]
    fn a_plugin_speaks_for_itself_out_of_its_package() {
        let scratch = Scratch::new("own");
        let dir = scratch.dir("node_modules/dsh-ghost-prompt");
        // One locale only, so the answer is the same whichever language the
        // test process happens to be in.
        std::fs::create_dir_all(dir.join("locale")).unwrap();
        std::fs::write(
            dir.join("locale").join("zh.json"),
            r#"{"meta":{"title":"输入预测","description":"预测下一句"}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("icon.svg"), "<svg/>").unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"dsh-ghost-prompt","icon":"./icon.svg"}"#,
        )
        .unwrap();

        let own = super::own(&dir);

        assert_eq!(own.title.as_deref(), Some("输入预测"));
        assert_eq!(own.description.as_deref(), Some("预测下一句"));
        assert_eq!(own.icon.as_deref(), Some("data:image/svg+xml;base64,PHN2Zy8+"));
    }

    /// The icon path is the plugin's to write, and is only followed as far as
    /// the plugin's own directory, only to an image, and only to a small one.
    #[test]
    fn an_icon_is_only_read_from_inside_the_package() {
        let scratch = Scratch::new("icon");
        let dir = scratch.dir("node_modules/p");
        std::fs::write(scratch.0.join("secret.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("icon.js"), "alert(1)").unwrap();
        std::fs::write(dir.join("big.png"), vec![0u8; super::ICON_LIMIT as usize + 1]).unwrap();

        assert_eq!(super::icon(&dir, "../../secret.svg"), None);
        assert_eq!(super::icon(&dir, "icon.js"), None);
        assert_eq!(super::icon(&dir, "big.png"), None);
        assert_eq!(super::icon(&dir, "missing.svg"), None);
    }

    /// A fetched icon is held to the same rules as one read off the disk: one
    /// of the four picture types, and no bigger than the limit.
    #[test]
    fn a_fetched_icon_is_held_to_the_same_rules() {
        assert_eq!(
            super::data_url("assets/logo.svg", b"<svg/>").as_deref(),
            Some("data:image/svg+xml;base64,PHN2Zy8+")
        );
        assert_eq!(super::data_url("icon.js", b"alert(1)"), None);
        assert_eq!(
            super::data_url("big.png", &vec![0u8; super::ICON_LIMIT as usize + 1]),
            None
        );
    }

    /// A directory of this test's own, gone again when it ends. Built on disk,
    /// because what [`sweep`] answers is a question about links, and a link
    /// only exists on one.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let unique = format!("dsh-plugins-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a scratch directory under the temp dir");
            Self(dir)
        }

        /// One component at a time, because these paths are handed to `mklink`
        /// below and cmd refuses a forward slash in one — which `join` would
        /// otherwise leave in the middle of the path on Windows.
        fn dir(&self, path: &str) -> PathBuf {
            let dir = path
                .split('/')
                .fold(self.0.clone(), |dir, part| dir.join(part));
            std::fs::create_dir_all(&dir).expect("the directory");
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
