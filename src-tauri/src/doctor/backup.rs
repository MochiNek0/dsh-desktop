//! Put back what one repair run changed.
//!
//! The agent backs up every file before it touches it, into one folder per
//! run under `$DSH_HOME/doctor-backups`, and lists them in `manifest.json`:
//! `restore` entries name the copy to put back, `create` entries a file that
//! did not exist before and is removed again. Only paths under DSH_HOME are
//! ever written here, whatever the manifest says.

use std::path::{Path, PathBuf};

use serde_json::Value;

const MANIFEST: &str = "manifest.json";
/// The manifest's name once undone, so the same run is not undone twice.
const UNDONE: &str = "manifest.undone.json";

/// A new folder for one repair run.
pub fn folder(dsh_home: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    dsh_home.join("doctor-backups").join(stamp.to_string())
}

fn manifest(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join(MANIFEST)).ok()?;
    serde_json::from_str(&text).ok()
}

/// What the run says it changed, in the user's language; empty when it
/// changed nothing.
pub fn changes(dir: &Path) -> Vec<String> {
    let Some(manifest) = manifest(dir) else {
        return Vec::new();
    };
    let mut changes: Vec<String> = manifest["changes"]
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    // A plugin command that failed half way still backed files up.
    if changes.is_empty() && manifest["entries"].as_array().is_some_and(|e| !e.is_empty()) {
        changes.push(t!("修改了 profile 的插件文件", "Changed the profile's plugin files").to_string());
    }
    changes
}

pub struct Undone {
    pub files: usize,
    /// The profile's plugin list was changed, so its packages need installing
    /// again from the restored lock file.
    pub reinstall: bool,
}

pub fn undo(dir: &Path, dsh_home: &Path) -> Result<Undone, String> {
    let manifest = manifest(dir).ok_or(t!(
        "找不到这次修复的备份记录。",
        "The record of this repair's backup was not found."
    ))?;
    let home = dsh_home
        .canonicalize()
        .map_err(|error| t!("找不到 DSH 目录：{}", "The DSH folder was not found: {}", error))?;
    let entries = manifest["entries"].as_array().cloned().unwrap_or_default();
    let mut files = 0;
    for entry in entries.iter().rev() {
        let Some(path) = entry["path"].as_str().map(PathBuf::from) else {
            continue;
        };
        if !inside(&home, &path) {
            continue;
        }
        match entry["action"].as_str() {
            Some("restore") => {
                let Some(saved) = entry["saved"].as_str() else { continue };
                // A bare file name: the copy lives in this run's folder.
                if saved.contains(['/', '\\']) || saved.contains("..") {
                    continue;
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| {
                        t!(
                            "无法恢复 {}：{}",
                            "Could not restore {}: {}",
                            path.display(),
                            error
                        )
                    })?;
                }
                std::fs::copy(dir.join(saved), &path).map_err(|error| {
                    t!(
                        "无法恢复 {}：{}",
                        "Could not restore {}: {}",
                        path.display(),
                        error
                    )
                })?;
                files += 1;
            }
            Some("create") => {
                match std::fs::remove_file(&path) {
                    Ok(()) => files += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(t!(
                            "无法删除 {}：{}",
                            "Could not remove {}: {}",
                            path.display(),
                            error
                        ))
                    }
                }
            }
            _ => {}
        }
    }
    let _ = std::fs::rename(dir.join(MANIFEST), dir.join(UNDONE));
    Ok(Undone {
        files,
        reinstall: manifest["reinstall"].as_bool() == Some(true),
    })
}

/// Whether `path` is under `home`, judged on its real location so a `..` or a
/// link cannot step outside. A path whose folders are gone — removed since the
/// repair — is judged on the nearest folder that is still there, so that undo
/// can make them again rather than skip the file.
fn inside(home: &Path, path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return false;
    }
    let mut existing = path;
    let mut missing = Vec::new();
    let real = loop {
        match existing.canonicalize() {
            Ok(real) => break real,
            Err(_) => {
                let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
                    return false;
                };
                missing.push(name);
                existing = parent;
            }
        }
    };
    let real = missing.iter().rev().fold(real, |path, name| path.join(name));
    real.starts_with(home)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsh-doctor-backup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn puts_back_edits_and_removes_what_was_created() {
        let home = scratch("home");
        let run = home.join("doctor-backups").join("1");
        std::fs::create_dir_all(&run).unwrap();
        let config = home.join("cordis.patch.yml");
        let created = home.join("new.yml");
        std::fs::write(&config, "after").unwrap();
        std::fs::write(&created, "new").unwrap();
        std::fs::write(run.join("1-cordis.patch.yml"), "before").unwrap();
        let outside = std::env::temp_dir().join(format!("dsh-doctor-outside-{}", std::process::id()));
        std::fs::write(&outside, "keep").unwrap();
        std::fs::write(
            run.join(MANIFEST),
            serde_json::json!({
                "reinstall": true,
                "changes": ["edited"],
                "entries": [
                    {"path": config, "action": "restore", "saved": "1-cordis.patch.yml"},
                    {"path": created, "action": "create"},
                    {"path": outside, "action": "create"},
                    {"path": config, "action": "restore", "saved": "../../escape"},
                ],
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(changes(&run), ["edited"]);
        let undone = undo(&run, &home).unwrap();
        assert_eq!(undone.files, 2);
        assert!(undone.reinstall);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "before");
        assert!(!created.exists());
        assert!(outside.exists(), "a path outside DSH_HOME is never touched");
        assert!(changes(&run).is_empty(), "undone once");
        assert!(undo(&run, &home).is_err());
        let _ = std::fs::remove_file(outside);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn puts_back_a_file_whose_folder_was_removed() {
        let home = scratch("gone");
        let run = home.join("doctor-backups").join("1");
        std::fs::create_dir_all(&run).unwrap();
        let config = home.join("profiles").join("web").join("cordis.yml");
        std::fs::write(run.join("1-cordis.yml"), "before").unwrap();
        std::fs::write(
            run.join(MANIFEST),
            serde_json::json!({
                "entries": [{"path": config, "action": "restore", "saved": "1-cordis.yml"}],
            })
            .to_string(),
        )
        .unwrap();

        let undone = undo(&run, &home).unwrap();
        assert_eq!(undone.files, 1);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "before");
        let _ = std::fs::remove_dir_all(home);
    }
}
