// Preferences: delivered ONLY in the start frame, under exact kebab-case keys.
use serde_json::Value;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct TerminalApp {
    pub name: String,
    /// Where to send `open` (an .app path, or a bundle id for the defaults).
    pub path: String,
    #[allow(dead_code)]
    pub bundle_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Prefs {
    pub proxy_url: String,
    pub api_key: String,
    pub pc_ssh: Option<String>,
    pub strata_cli: String,
    pub terminal: Option<TerminalApp>,
}

const GHOSTTY_BUNDLE: &str = "com.mitchellh.ghostty";

fn text(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_owned()
}

impl Prefs {
    /// Parse the start frame's `preferences` object (tolerant: missing → defaults).
    pub fn from_values(raw: &Value) -> Prefs {
        let g = |k: &str| raw.get(k);
        let mut proxy_url = text(g("proxy-url"));
        // Port of api.ts prefs(): trim, strip trailing slashes.
        while proxy_url.ends_with('/') {
            proxy_url.pop();
        }
        let strata_cli = {
            let t = text(g("strata-cli"));
            if t.is_empty() { "~/.local/bin/strata".to_owned() } else { t }
        };
        let pc_ssh = {
            let t = text(g("pc-ssh"));
            if t.is_empty() { None } else { Some(t) }
        };
        Prefs {
            proxy_url,
            api_key: text(g("api-key")),
            pc_ssh,
            strata_cli,
            terminal: terminal_app(g("terminal")),
        }
    }
}

/// The app picked in the settings; unset: Ghostty when installed, else Terminal
/// (port of pc.ts terminalApp(), minus the Raycast getApplications() lookup).
fn terminal_app(v: Option<&Value>) -> Option<TerminalApp> {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(from_path(s.trim())),
        Some(Value::Object(m)) => {
            let path = m.get("path").and_then(Value::as_str).unwrap_or("").trim();
            if path.is_empty() {
                return None;
            }
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| default_name(path));
            Some(TerminalApp {
                name,
                path: path.to_owned(),
                bundle_id: m.get("bundleId").and_then(Value::as_str).map(str::to_owned),
            })
        }
        _ => None,
    }
}

fn default_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).trim_end_matches(".app").to_owned()
}

fn from_path(path: &str) -> TerminalApp {
    let bundle_id = if path.contains("Ghostty") {
        Some(GHOSTTY_BUNDLE.to_owned())
    } else {
        None
    };
    TerminalApp {
        name: default_name(path),
        path: path.to_owned(),
        bundle_id,
    }
}

/// Unset terminal preference: Ghostty if installed (checked by app bundle location),
/// else Terminal ( addressed by bundle id, as pc.ts does).
pub fn default_terminal() -> TerminalApp {
    for dir in [PathBuf::from("/Applications"), dirs_home().join("Applications")] {
        let p = dir.join("Ghostty.app");
        if p.exists() {
            return TerminalApp {
                name: "Ghostty".into(),
                path: p.to_string_lossy().into_owned(),
                bundle_id: Some(GHOSTTY_BUNDLE.into()),
            };
        }
    }
    TerminalApp {
        name: "Terminal".into(),
        path: "com.apple.Terminal".into(),
        bundle_id: Some("com.apple.Terminal".into()),
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/var/empty"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pinned_kebab_keys_and_defaults() {
        let p = Prefs::from_values(&json!({
            "proxy-url": "  http://127.0.0.1:11434/// ",
            "api-key": " secret ",
            "pc-ssh": "you@192.168.1.50",
        }));
        assert_eq!(p.proxy_url, "http://127.0.0.1:11434");
        assert_eq!(p.api_key, "secret");
        assert_eq!(p.pc_ssh.as_deref(), Some("you@192.168.1.50"));
        assert_eq!(p.strata_cli, "~/.local/bin/strata"); // default
        assert!(p.terminal.is_none()); // unset → resolved at use time
    }

    #[test]
    fn empty_values_fall_back_to_defaults() {
        let p = Prefs::from_values(&json!({"proxy-url": "", "strata-cli": "  ", "pc-ssh": " "}));
        assert_eq!(p.proxy_url, "");
        assert_eq!(p.strata_cli, "~/.local/bin/strata");
        assert_eq!(p.pc_ssh, None);
    }

    #[test]
    fn terminal_object_and_string_values() {
        let p = Prefs::from_values(&json!({"terminal": {"name": "MyTerm", "path": "/Applications/MyTerm.app", "bundleId": "com.x.myterm"}}));
        let t = p.terminal.clone().unwrap();
        assert_eq!((t.name.as_str(), t.path.as_str()), ("MyTerm", "/Applications/MyTerm.app"));
        assert_eq!(t.bundle_id.as_deref(), Some("com.x.myterm"));

        let p2 = Prefs::from_values(&json!({"terminal": "/Applications/iTerm.app"}));
        let t2 = p2.terminal.unwrap();
        assert_eq!(t2.name, "iTerm"); // name derived from path
        assert_eq!(t2.bundle_id, None);
    }

    #[test]
    fn terminal_without_path_is_unset() {
        let p = Prefs::from_values(&json!({"terminal": {"name": ""}}));
        assert!(p.terminal.is_none());
    }
}
