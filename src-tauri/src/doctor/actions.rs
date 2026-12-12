//! The repairs the doctor may propose, as buttons the user presses.
//!
//! The model never runs anything. It may end its answer with an `<actions>`
//! line naming entries from a fixed list; what it names is checked against
//! what this failure allows, drawn as buttons, and checked again when one is
//! pressed. Every action is one this app already performs from its own
//! loading-page buttons or menu.

use serde_json::{json, Value};
use tauri::AppHandle;

/// At most this many buttons under one answer.
const MAX_PROPOSED: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repair {
    /// Start dsh again as it is: for a fix the user made by hand.
    Restart,
    /// Start with every installed plugin set aside.
    SafeStart,
    /// Start with this one plugin set aside.
    DisablePlugin(String),
    /// Replace a wildcard webserver host with loopback and start again.
    FixHost,
    /// Open the bootstrap log's folder.
    OpenLogs,
    /// Let the doctor change files under DSH_HOME itself, backed up; see
    /// [`crate::doctor::repair`]. Not performed here.
    AutoFix,
}

impl Repair {
    pub fn parse(id: &str, plugin: Option<&str>) -> Option<Self> {
        match id {
            "restart" => Some(Self::Restart),
            "safe-start" => Some(Self::SafeStart),
            "disable-plugin" => plugin
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| Self::DisablePlugin(name.to_string())),
            "fix-host" => Some(Self::FixHost),
            "open-logs" => Some(Self::OpenLogs),
            "auto-fix" => Some(Self::AutoFix),
            _ => None,
        }
    }

    pub fn id(&self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::SafeStart => "safe-start",
            Self::DisablePlugin(_) => "disable-plugin",
            Self::FixHost => "fix-host",
            Self::OpenLogs => "open-logs",
            Self::AutoFix => "auto-fix",
        }
    }

    /// Whether pressing it takes the page back to a starting dsh, after which
    /// either dsh comes up or a new failure is recorded.
    pub fn restarts(&self) -> bool {
        !matches!(self, Self::OpenLogs | Self::AutoFix)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Restart => t!("重启 dsh", "Restart dsh").to_string(),
            Self::SafeStart => t!("不加载插件启动", "Start without plugins").to_string(),
            Self::DisablePlugin(name) => t!("停用 {} 后启动", "Start without {}", name),
            Self::FixHost => t!("改为仅本机并重启", "Bind to this machine and restart").to_string(),
            Self::OpenLogs => t!("打开日志", "Open logs").to_string(),
            Self::AutoFix => t!("让 AI 动手修复", "Let the AI fix it").to_string(),
        }
    }

    pub fn to_json(&self) -> Value {
        let plugin = match self {
            Self::DisablePlugin(name) => Some(name.as_str()),
            _ => None,
        };
        json!({
            "id": self.id(),
            "plugin": plugin,
            "label": self.label(),
            "restarts": self.restarts(),
        })
    }

    /// Do it. The caller has checked it against [`Offer::allows`].
    pub fn perform(&self, app: &AppHandle) {
        match self {
            Self::Restart => crate::restart_dsh(app, false),
            Self::SafeStart => crate::safe_start(app),
            Self::DisablePlugin(name) => crate::safe_start_only(app, std::slice::from_ref(name)),
            Self::FixHost => crate::fix_host(app),
            Self::OpenLogs => crate::dsh::open_logs(app),
            Self::AutoFix => {}
        }
    }
}

/// What one failure allows: the plugins that may be set aside — none where the
/// loading page does not offer the rescue — and whether the wildcard-host fix
/// applies.
pub struct Offer {
    pub plugins: Vec<String>,
    pub fix: bool,
    /// Whether the doctor may repair by itself: only from a diagnosis, never
    /// from a repair run's own answer, so it does not loop on itself.
    pub auto_fix: bool,
}

impl Offer {
    pub fn allows(&self, repair: &Repair) -> bool {
        match repair {
            Repair::Restart | Repair::OpenLogs => true,
            Repair::SafeStart => !self.plugins.is_empty(),
            Repair::DisablePlugin(name) => self.plugins.contains(name),
            Repair::FixHost => self.fix,
            Repair::AutoFix => self.auto_fix,
        }
    }

    /// The list the model chooses from, in its own terms.
    pub fn describe(&self) -> Value {
        let mut list = Vec::new();
        if self.auto_fix {
            list.push(json!({
                "id": "auto-fix",
                "when": "you found the cause and it can be fixed by changing files under DSH_HOME (a config line, a corrupt state or lock file) or by reinstalling, updating or removing a third-party plugin; the user presses it and you then make the change yourself, backed up and undoable. Put it first.",
            }));
        }
        list.push(json!({
            "id": "restart",
            "when": "the user has changed something by hand and dsh should be started again as it is",
        }));
        if !self.plugins.is_empty() {
            list.push(json!({
                "id": "safe-start",
                "when": "a plugin is a likely cause but it is unclear which; starts dsh with every installed plugin set aside (reversible from the menu)",
            }));
            list.push(json!({
                "id": "disable-plugin",
                "plugin": self.plugins,
                "when": "the output names one of these plugins; starts dsh with that one set aside (reversible)",
            }));
        }
        if self.fix {
            list.push(json!({
                "id": "fix-host",
                "when": "the profile asks the webserver to listen on a wildcard host; replaces it with loopback after a backup",
            }));
        }
        list.push(json!({
            "id": "open-logs",
            "when": "the user needs to read or send the bootstrap log",
        }));
        Value::Array(list)
    }
}

/// Split an answer into the prose shown to the user and the repairs it
/// proposes. The `<actions>` block is removed whether or not it parses: a
/// broken one is noise to the user either way.
pub fn split(text: &str, offer: &Offer) -> (String, Vec<Repair>) {
    let Some(open) = text.rfind("<actions>") else {
        return (text.trim().to_string(), Vec::new());
    };
    let inner_start = open + "<actions>".len();
    let (inner, after) = match text[inner_start..].find("</actions>") {
        Some(close) => (
            &text[inner_start..inner_start + close],
            &text[inner_start + close + "</actions>".len()..],
        ),
        None => (&text[inner_start..], ""),
    };
    let prose = without_trailing_fences(&format!("{}{}", &text[..open], after));

    let mut repairs: Vec<Repair> = Vec::new();
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(inner.trim()) {
        for item in items {
            let repair = match &item {
                Value::String(id) => Repair::parse(id, None),
                Value::Object(_) => Repair::parse(
                    item.get("id").and_then(Value::as_str).unwrap_or_default(),
                    item.get("plugin").and_then(Value::as_str),
                ),
                _ => None,
            };
            if let Some(repair) = repair.filter(|repair| offer.allows(repair)) {
                if !repairs.contains(&repair) {
                    repairs.push(repair);
                }
            }
        }
    }
    repairs.truncate(MAX_PROPOSED);
    (prose, repairs)
}

/// The code fence a model wraps the block in is left behind empty once the
/// block is gone; take those bare fence lines off the end.
fn without_trailing_fences(text: &str) -> String {
    let mut text = text.trim();
    loop {
        let last = text.rsplit('\n').next().unwrap_or_default().trim();
        let fence = last.starts_with("```")
            && last[3..].chars().all(|c| c.is_ascii_alphanumeric());
        if !fence || last.is_empty() {
            break;
        }
        text = text[..text.len() - last.len()].trim_end();
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> Offer {
        Offer {
            plugins: vec!["dsh-plugin-a".into()],
            fix: false,
            auto_fix: true,
        }
    }

    #[test]
    fn takes_the_block_off_and_keeps_what_is_allowed() {
        let (prose, repairs) = split(
            "Plugin a throws on load.\n\n<actions>[{\"id\":\"disable-plugin\",\"plugin\":\"dsh-plugin-a\"},{\"id\":\"fix-host\"},\"open-logs\"]</actions>",
            &offer(),
        );
        assert_eq!(prose, "Plugin a throws on load.");
        assert_eq!(
            repairs,
            [Repair::DisablePlugin("dsh-plugin-a".into()), Repair::OpenLogs]
        );
    }

    #[test]
    fn a_plugin_not_on_the_profile_is_not_offered() {
        let (_, repairs) = split(
            "x <actions>[{\"id\":\"disable-plugin\",\"plugin\":\"../../evil\"}]</actions>",
            &offer(),
        );
        assert!(repairs.is_empty());
    }

    #[test]
    fn a_broken_block_is_still_hidden() {
        let (prose, repairs) = split("Answer.\n```\n<actions>[oops", &offer());
        assert_eq!(prose, "Answer.");
        assert!(repairs.is_empty());
    }

    #[test]
    fn the_fence_around_the_block_goes_with_it() {
        let (prose, repairs) = split(
            "Cause.\n\n```json\n<actions>[\"open-logs\"]</actions>\n```\n",
            &offer(),
        );
        assert_eq!(prose, "Cause.");
        assert_eq!(repairs, [Repair::OpenLogs]);
    }

    #[test]
    fn no_block_is_plain_prose() {
        let (prose, repairs) = split("  just text \n", &offer());
        assert_eq!(prose, "just text");
        assert!(repairs.is_empty());
    }

    #[test]
    fn safe_start_needs_a_plugin_to_set_aside() {
        let none = Offer {
            plugins: Vec::new(),
            fix: true,
            auto_fix: false,
        };
        assert!(!none.allows(&Repair::SafeStart));
        assert!(none.allows(&Repair::FixHost));
        assert!(!offer().allows(&Repair::FixHost));
    }

    #[test]
    fn auto_fix_is_offered_only_from_a_diagnosis() {
        let (_, repairs) = split("x <actions>[\"auto-fix\"]</actions>", &offer());
        assert_eq!(repairs, [Repair::AutoFix]);
        let after_repair = Offer {
            auto_fix: false,
            ..offer()
        };
        assert!(split("x <actions>[\"auto-fix\"]</actions>", &after_repair)
            .1
            .is_empty());
        assert!(!Repair::AutoFix.restarts());
    }
}
