// Port of menu-bar.tsx: the PC's state in the menu bar, with its models and actions.
// Side effects fire first, then the serial status→models fetches, then the
// sections in TSX order.
// Declared parity gaps:
// - The tooltip (`s?.message ?? "Switchyard"`) and the menubar.png light/dark
//   icons are dropped: render.rs has no counterpart fields.
// - Item icons (Icon.Warning/Gear/Bolt/…) are likewise dropped — the menu
//   helpers carry no icon field.
// - `isLoading` is always false: the Rust view fetches synchronously before
//   rendering, so there is no loading phase.
// - Assumption: a get_models reply with ok=false is treated as the TS
//   getModels throwing a ProxyError, i.e. it switches the view to error mode.
use crate::api::{self, Status};
use crate::handlers::Ctx;
use crate::handlers::ViewOutcome;
use crate::pc;
use crate::protocol::action_id;
use crate::render::{menu_action, menu_label, menu_section, menu_submenu, MenuBar};
use serde_json::Value;

fn first_line(m: &str) -> &str {
    m.split('\n').next().unwrap_or("")
}

fn hud_call(text: String) -> Value {
    serde_json::json!({ "type": "hud", "text": text })
}

/// The reply's first line: ok → bare first line; !ok → "❌ " + first line;
/// Err(m) → "❌ " + m WHOLE (the TS catch does not split — no truncation).
fn hud_of(result: Result<api::Reply, String>) -> Value {
    let text = match result {
        Ok(r) => {
            let line = first_line(&r.message);
            if r.ok {
                line.to_string()
            } else {
                format!("❌ {}", line)
            }
        }
        Err(m) => format!("❌ {}", m),
    };
    hud_call(text)
}

/// monitor-terminal's Result<String, String>: Ok(m) → first line of m;
/// Err(e) → "❌ " + e whole.
fn hud_str_of(result: Result<String, String>) -> Value {
    let text = match result {
        Ok(m) => first_line(&m).to_string(),
        Err(e) => format!("❌ {}", e),
    };
    hud_call(text)
}

fn human_secs(s: i64) -> String {
    if s < 60 {
        format!("{} s", s)
    } else if s < 3600 {
        format!("{} min", (s as f64 / 60.0).ceil() as i64)
    } else {
        format!("{} h {} min", s / 3600, (s % 3600) / 60)
    }
}

fn cap(t: &str) -> String {
    let mut chars = t.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Faithful port of headline(): the one-line summary for the menu bar title.
fn headline(s: &Status) -> String {
    if !s.host_up {
        return if s.phase == "waking" {
            "Waking…".to_string()
        } else if s.phase == "suspending" {
            "Going to sleep…".to_string()
        } else {
            "Asleep".to_string()
        };
    }
    if let Some(model) = &s.strata_loading_model {
        return format!("Loading {}", model);
    }
    if !s.phase.is_empty() && s.phase != "idle" {
        return cap(&s.phase);
    }
    if let Some(loaded) = s.strata_loaded.as_deref().filter(|l| !l.is_empty()) {
        return loaded.to_string();
    }
    if !s.basalt_loaded.is_empty() {
        return s.basalt_loaded.join(", ");
    }
    if !s.ollama_loaded.is_empty() {
        return s.ollama_loaded.join(", ");
    }
    "Awake".to_string()
}

/// Char-based shortening (TS .length is UTF-16; chars() is the sanctioned
/// approximation): longer than n → first (n - 1) chars + "…".
fn short(t: &str, n: usize) -> String {
    if t.chars().count() > n {
        let head: String = t.chars().take(n - 1).collect();
        format!("{}…", head)
    } else {
        t.to_string()
    }
}

/// The status message's lines BEFORE the first line starting "⚠️"
/// (exclusive); none → all lines.
fn status_lines(message: &str) -> Vec<&str> {
    let lines: Vec<&str> = message.split('\n').collect();
    match lines.iter().position(|l| l.starts_with("⚠️")) {
        Some(i) => lines[..i].to_vec(),
        None => lines,
    }
}

/// Lenient read of the get_models body: missing / non-array key → empty list.
fn id_list(body: &Value, key: &str) -> Vec<String> {
    match body.get(key).and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        None => Vec::new(),
    }
}

/// The model's preset name where it has one: names[id] ?? id.
fn preset_name(body: &Value, id: &str) -> String {
    body.get("names")
        .and_then(|n| n.get(id))
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| id.to_string())
}

fn model_state(s: Option<&Status>, id: &str, backend: &str) -> &'static str {
    let s = match s {
        Some(s) => s,
        None => return "idle",
    };
    if s.ready_models.iter().any(|m| m == id) {
        return "ready";
    }
    if backend == "strata" {
        if s.strata_loading_model.as_deref() == Some(id)
            || (s.strata_loading && s.strata_running.as_deref() == Some(id))
        {
            return "loading";
        }
        if s.strata_running.as_deref() == Some(id) {
            return "running";
        }
    } else if backend == "basalt" {
        if s.basalt_loading_model.as_deref() == Some(id) {
            return "loading";
        }
    } else if s.ollama_loaded.iter().any(|m| m == id) {
        return "ready";
    }
    "idle"
}
pub fn menu_bar_view(ctx: &Ctx, input: Option<&Value>) -> ViewOutcome {
    let client = ctx.client();
    let mut calls: Vec<Value> = Vec::new();

    // 1. Side effects first: fire the action's HUD call, then re-render.
    //    Unknown ids fall through to a plain re-render.
    if let Some(a) = action_id(input.unwrap_or(&Value::Null)) {
        if a == "open-settings" {
            return ViewOutcome::Done {
                finish_json: None,
                calls: vec![serde_json::json!({ "type": "openSettings" })],
            };
        }
        if let Some(id) = a.strip_prefix("preheat-model-any:") {
            // Single-list model: no backend pinned — the proxy's lists hold one candidate.
            calls.push(hud_of(api::wake(&client, Some(id), None, None)));
        } else if let Some(rest) = a.strip_prefix("preheat-model:") {
            // Dual-list model: the rendered section's backend rides the id. Colon-safe:
            // the backend is the first segment, the id is the rest
            // (model ids may contain colons).
            let mut segs = rest.splitn(2, ':');
            if let (Some(backend), Some(id)) = (segs.next(), segs.next()) {
                calls.push(hud_of(api::wake(&client, Some(id), Some(backend), None)));
            }
        } else {
            match a.as_str() {
                "preheat-strata" => {
                    calls.push(hud_of(api::wake(&client, None, Some("strata"), None)))
                }
                "preheat-basalt" => {
                    calls.push(hud_of(api::wake(&client, None, Some("basalt"), None)))
                }
                "wake" => calls.push(hud_of(api::wake(&client, None, Some("none"), None))),
                "eject-all" => calls.push(hud_of(api::eject_all(&client))),
                "keep-awake-on" => calls.push(hud_of(api::keep_awake(&client, true))),
                "keep-awake-off" => calls.push(hud_of(api::keep_awake(&client, false))),
                "sleep" => calls.push(hud_of(api::sleep(&client))),
                "monitor-terminal" => {
                    calls.push(hud_str_of(pc::open_monitor_in_terminal(ctx.prefs)))
                }
                "refresh-lists" => calls.push(hud_of(api::purge(&client))),
                _ => {}
            }
        }
    }

    // 2. Fetch: status, then models — the serial mirror of the TS Promise.all.
    let mut error: Option<String> = None;
    let status = match api::get_status(&client) {
        Ok(s) => Some(s),
        Err(e) => {
            error = Some(e);
            None
        }
    };
    let models = match error {
        Some(_) => None,
        None => match api::get_models(&client) {
            Ok(r) if r.ok => Some(r.body),
            Ok(r) => {
                error = Some(r.message);
                None
            }
            Err(e) => {
                error = Some(e);
                None
            }
        },
    };

    // 3. Title: error → "⚠️"; host up → headline; waking → "Waking…";
    //    otherwise no title at all.
    let title = match &error {
        Some(_) => Some("⚠️".to_string()),
        None => match &status {
            Some(s) if s.host_up => Some(headline(s)),
            Some(s) if s.phase == "waking" => Some("Waking…".to_string()),
            _ => None,
        },
    };

    // 4. Sections in TSX order: error?, Switchyard?, Preheat?, controls
    //    (always), bottom (always).
    let host = api::host_name(client.cache_dir);
    let mut sections: Vec<Value> = Vec::new();

    if let Some(e) = &error {
        sections.push(menu_section(
            None,
            vec![
                menu_label("Can't read the proxy"),
                menu_label(&e.chars().take(80).collect::<String>()),
                menu_action("open-settings", "Open Extension Settings…", None, false),
            ],
        ));
        // The controls section renders empty: its items are all status-guarded.
        sections.push(menu_section(None, Vec::new()));
    } else if let (Some(s), Some(m)) = (&status, &models) {
        // Switchyard: the status lines, then the last error as a label.
        let mut items: Vec<Value> = status_lines(&s.message).into_iter().map(menu_label).collect();
        if let Some(err) = &s.last_error {
            items.push(menu_label(&format!(
                "Last error: {}",
                short(first_line(err), 70)
            )));
        }
        sections.push(menu_section(Some("Switchyard"), items));

        // Preheat: the submenu plus the two preheat actions in one section.
        let strata = id_list(m, "strata");
        let basalt = id_list(m, "basalt");
        let ollama = id_list(m, "ollama");
        if !strata.is_empty() || !basalt.is_empty() || !ollama.is_empty() {
            let mut sub: Vec<Value> = Vec::new();
            for (name, backend, ids) in [
                ("Strata", "strata", &strata),
                ("Basalt", "basalt", &basalt),
                ("Ollama", "ollama", &ollama),
            ] {
                if ids.is_empty() {
                    continue;
                }
                let items: Vec<Value> = ids
                    .iter()
                    .map(|id| {
                        let state = model_state(Some(s), id, backend);
                        let mark = if state == "ready" {
                            "● "
                        } else if state == "loading" {
                            "◐ "
                        } else if state == "running" {
                            "○ "
                        } else {
                            ""
                        };
                        let both = [&strata, &basalt, &ollama]
                            .iter()
                            .filter(|l| l.iter().any(|x| x == id))
                            .count()
                            > 1;
                        // TS law (menu-bar.tsx:152): a name more than one list
                        // has needs the rendered section's backend said, or the
                        // proxy picks one; a single-list name sends none.
                        let item_id = if both {
                            format!("preheat-model:{}:{}", backend, id)
                        } else {
                            format!("preheat-model-any:{}", id)
                        };
                        menu_action(
                            &item_id,
                            &format!("{}{}", mark, preset_name(m, id)),
                            None,
                            false,
                        )
                    })
                    .collect();
                sub.push(menu_submenu(name, items));
            }
            sections.push(menu_section(
                None,
                vec![
                    menu_submenu("Preheat", sub),
                    menu_action("preheat-strata", "Preheat Strata", None, false),
                    menu_action("preheat-basalt", "Preheat Basalt", None, false),
                ],
            ));
        }

        // Controls (always): wake / eject / keep-awake / sleep.
        let sleep_in = s.eject_suspend_in_secs.or(s.suspend_in_secs);
        let mut ctrl: Vec<Value> = Vec::new();
        if !s.host_up {
            ctrl.push(menu_action("wake", &format!("Wake {}", host), None, false));
        }
        if s.strata_loaded.is_some()
            || !s.basalt_loaded.is_empty()
            || !s.ollama_loaded.is_empty()
        {
            ctrl.push(menu_action("eject-all", "Eject All Models", None, false));
        }
        if s.host_up && (s.keep_awake.unwrap_or(false) || sleep_in.is_some()) {
            let (item_id, item_title) = if s.keep_awake == Some(true) {
                (
                    "keep-awake-off",
                    "Resume sleep countdown — the PC stays awake until you sleep it",
                )
            } else {
                ("keep-awake-on", "Cancel sleep countdown")
            };
            ctrl.push(menu_action(item_id, item_title, None, false));
        }
        if s.host_up {
            let item_title = match sleep_in {
                Some(secs) => format!("Sleep {} (sleeps in {} anyway)", host, human_secs(secs)),
                None => format!("Sleep {}", host),
            };
            ctrl.push(menu_action("sleep", &item_title, None, false));
        }
        sections.push(menu_section(None, ctrl));
    }

    // Bottom (always): the terminal launcher and the model-list refresh.
    sections.push(menu_section(
        None,
        vec![
            menu_action("monitor-terminal", "Strata Monitor in Terminal", None, false),
            menu_action("refresh-lists", "Refresh Model Lists", None, false),
        ],
    ));

    // 5. Build. isLoading is always false (synchronous fetch); never hidden.
    let mut bar = MenuBar::new().loading(false).hidden(false);
    if let Some(t) = &title {
        bar = bar.title(t);
    }
    for sec in sections {
        bar = bar.section(sec);
    }
    ViewOutcome::Rerender {
        ui: bar.build(),
        calls,
    }
}
