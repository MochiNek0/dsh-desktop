//! The small status list shown before an AI diagnosis starts, and whether a
//! diagnosis can run at all.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tauri::AppHandle;

use super::command;
use super::proxy;

pub struct Check {
    status: &'static str,
    name: String,
    detail: String,
}

impl Check {
    pub fn into_json(self) -> Value {
        json!({
            "status": self.status,
            "name": self.name,
            "detail": self.detail,
        })
    }
}

pub fn check(status: &'static str, name: impl Into<String>, detail: impl Into<String>) -> Check {
    Check {
        status,
        name: name.into(),
        detail: detail.into(),
    }
}

/// The checks, and — when the doctor's own Node agent cannot run here — why,
/// in words for the card. The agent runs on the user's Node out of the user's
/// dsh, so a machine missing either has nothing to ask the model with.
pub struct Collected {
    pub checks: Vec<Value>,
    pub blocked: Option<String>,
}

pub fn collect(app: &AppHandle) -> Collected {
    let mut blocked: Option<String> = None;
    let mut block = |why: String| {
        blocked.get_or_insert(why);
    };

    let runtime_name = t!("运行环境", "Runtime");
    let runtime = match crate::dsh::active_node(app) {
        None => {
            let why = t!(
                "找不到 Node，Doctor 也无法调用 AI。",
                "Node was not found, so Doctor cannot call an AI."
            );
            block(why.to_string());
            check("warn", runtime_name, why)
        }
        Some(node) => {
            let version = command::output(&node, &["--version"]).unwrap_or_default();
            match crate::dsh::meets_floor(&node) {
                Some(false) => {
                    let why = t!(
                        "Node {} 低于 dsh 要求的 {}。dsh 和 Doctor 都无法在它上面运行。",
                        "Node {} is older than the {} dsh needs. Neither dsh nor Doctor can run on it.",
                        version,
                        crate::dsh::NODE_MINIMUM
                    );
                    block(why.clone());
                    check("warn", runtime_name, why)
                }
                _ => check("ok", runtime_name, format!("Node {version}")),
            }
        }
    };

    let dsh = match crate::dsh::current(app) {
        Some(installed) => {
            if find_pi_ai(&installed.package_dir()).is_none() {
                block(
                    t!(
                        "这个 DSH 里找不到 pi-ai，Doctor 无法调用它配置的 AI。",
                        "This DSH has no pi-ai, so Doctor cannot call the AI it configures."
                    )
                    .to_string(),
                );
            }
            check("ok", "DSH", format!("v{}", installed.version))
        }
        None => {
            let why = t!("找不到已安装的 DSH。", "No installed DSH was found.");
            block(why.to_string());
            check("warn", "DSH", why)
        }
    };

    let profile = crate::plugins::profile_dir(app);
    let profile_check = if profile.join("cordis.patch.yml").is_file() {
        check(
            "ok",
            t!("用户配置", "Profile"),
            t!("配置文件存在。", "The profile configuration exists."),
        )
    } else {
        check(
            "warn",
            t!("用户配置", "Profile"),
            t!(
                "找不到 cordis.patch.yml。",
                "cordis.patch.yml was not found."
            ),
        )
    };

    let plugins = crate::plugins::inventory(app).len();
    let plugin_check = if crate::plugins::safe(app) {
        check(
            "info",
            t!("插件", "Plugins"),
            t!(
                "安全模式已开启，部分插件没有加载。",
                "Safe mode is on; some plugins are not loaded."
            ),
        )
    } else {
        check(
            "info",
            t!("插件", "Plugins"),
            t!("已安装 {} 个插件。", "{} plugins installed.", plugins),
        )
    };

    let mut checks = vec![
        runtime.into_json(),
        dsh.into_json(),
        profile_check.into_json(),
        plugin_check.into_json(),
    ];
    checks.extend(proxy::checks(&crate::plugins::dsh_home()));
    Collected { checks, blocked }
}

/// Where the dsh at `package_dir` gets pi-ai from, looking the way Node would:
/// its own `node_modules`, then each one above it.
pub fn find_pi_ai(package_dir: &Path) -> Option<PathBuf> {
    package_dir
        .ancestors()
        .take(6)
        .map(|dir| {
            dir.join("node_modules")
                .join("@earendil-works")
                .join("pi-ai")
        })
        .find(|dir| dir.join("package.json").is_file())
}
