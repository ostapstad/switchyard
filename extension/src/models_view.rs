// The models view: every Strata preset, Basalt model and Ollama model the proxy
// lists, with load-state tags and preheat/eject actions (port of models.tsx).
// Stateless: the side effect runs first (errors ignored), then the lists and
// status are fetched and the UI rendered from the fresh data. Toast parity
// (models.tsx withToast): one-shot fixed-text HUD calls — Preheat/Eject texts
// carry the model label, resolved from the fetched list below (id fallback on
// the error page).
// Declared parity gaps vs models.tsx: navigationTitle (statusLine) dropped —
// the List wire has no title field; tag tooltips (models.tsx:19-21, e.g.
// "Answers right away") dropped — the wire carries no tooltip field; the
// EmptyView "Refresh Model Lists" action
// (models.tsx:79) dropped — the emptyState wire is {kind, title, message} with
// no actions; toasts are one-shot (the animated -> waiting -> ready lifecycle
// of preheatAndWait, run.ts:50-73, is not representable).
use crate::api::{self, Status};
use crate::handlers::{Ctx, ViewOutcome};
use crate::protocol::action_id;
use crate::render::{acc_tag, empty_state, filter, section, Action, Item, List};
use serde_json::Value;

/// "verb:backend:model" — the model keeps any colons (splitn(3)).
fn split3(a: &str) -> Option<(&str, &str, &str)> {
    let mut it = a.splitn(3, ':');
    Some((it.next()?, it.next()?, it.next()?))
}

pub fn models_view(ctx: &Ctx, input: Option<&Value>) -> ViewOutcome {
    let client = ctx.client();
    // Side effects first; errors ignored — the fresh fetch below is the feedback.
    let mut calls: Vec<Value> = Vec::new();
    // Pending toast (verb, model id): label resolves after the fetch below.
    let mut toast: Option<(&'static str, String)> = None;
    if let Some(a) = action_id(input.unwrap_or(&Value::Null)) {
        if a == "open-settings" {
            // Open Extension Settings: the handoff closes the list — no side
            // effect, no re-fetch; the call rides a bare Finish.
            return ViewOutcome::Done {
                finish_json: None,
                calls: vec![serde_json::json!({ "type": "openSettings" })],
            };
        }
        match a.as_str() {
            "refresh" => {}
            "refresh-lists" => {
                let _ = api::purge(&client);
                calls.push(serde_json::json!({ "type": "hud", "text": "Refreshing model lists…" }));
            }
            _ => {
                if let Some((verb, backend, model)) = split3(&a) {
                    // "any" = single-list model: the TS both-law omits the backend
                    // (models.tsx:137); a known backend pins it; anything else is
                    // no side effect (as before).
                    let pinned: Option<Option<&str>> = if backend == "any" {
                        Some(None)
                    } else if matches!(backend, "strata" | "basalt" | "ollama") {
                        Some(Some(backend))
                    } else {
                        None
                    };
                    if let Some(pinned) = pinned {
                        match verb {
                            "preheat" => {
                                let _ = api::wake(&client, Some(model), pinned, None);
                                toast = Some(("preheat", model.to_owned()));
                            }
                            "preheat-and-wait" => {
                                let _ = api::wake(&client, Some(model), pinned, None);
                                let _ = api::wait_ready(
                                    &client,
                                    model,
                                    &mut |_s: &Status| {},
                                    &mut || {},
                                    ctx.wake_limit,
                                );
                                toast = Some(("preheat", model.to_owned()));
                            }
                            "eject" => {
                                let _ = api::eject(&client, pinned, Some(model));
                                toast = Some(("eject", model.to_owned()));
                            }
                            "copy-model" => {
                                // Copy Model ID: no side effect — the raw id
                                // rides a copy call on the re-render (no toast).
                                calls.push(serde_json::json!({ "type": "copy", "text": model }));
                            }
                            v => {
                                if let Some(size) = v.strip_prefix("preheat-context-") {
                                    let num_ctx = match size {
                                        "8k" => "8192",
                                        "16k" => "16384",
                                        "32k" => "32768",
                                        "64k" => "65536",
                                        "128k" => "131072",
                                        _ => "",
                                    };
                                    if !num_ctx.is_empty() {
                                        let _ =
                                            api::wake(&client, Some(model), pinned, Some(num_ctx));
                                        toast = Some(("preheat", model.to_owned()));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let models = api::get_models(&client)
        .and_then(|r| if r.ok { Ok(r.body) } else { Err(r.message) });
    let body = match models {
        Ok(body) => {
            if let Some((verb, model)) = &toast {
                let label = preset_name(&body, model);
                calls.push(hud_toast(verb, &label));
            }
            body
        }
        Err(err) => {
            // Error page: the label falls back to the raw id (TS title()
            // fallback); the hud still fires — the side effect happened.
            if let Some((verb, model)) = &toast {
                calls.push(hud_toast(verb, model));
            }
            // Error page: the lists are unreadable; offer a retry and settings.
            let ui = List::new()
                .section(section(
                    Some("Can't read the proxy"),
                    Some(&err),
                    vec![Item::new("view-refresh", "Try Again")
                        .action(Action::new("refresh", "Try Again"))
                        .action(Action::new("open-settings", "Open Extension Settings"))
                        .build()],
                ))
                .build();
            return ViewOutcome::Rerender { ui, calls };
        }
    };
    let status = api::get_status(&client);
    render_list(input, &body, status, calls)
}

fn render_list(input: Option<&Value>, body: &Value, status: Result<Status, String>, calls: Vec<Value>) -> ViewOutcome {
    let mut sections: Vec<Value> = Vec::new();
    if let Err(err) = &status {
        sections.push(section(
            Some("Can't read the proxy right now"),
            None,
            vec![Item::new("degraded-refresh", "Showing the last list")
                .subtitle(err)
                .action(Action::new("refresh", "Try Again"))
                .action(Action::new("open-settings", "Open Extension Settings"))
                .build()],
        ));
    }
    let s: Option<&Status> = status.as_ref().ok();
    let flt = read_filter(input);
    let query = read_query(input);
    let mut model_items = 0usize;
    for (backend, name) in [("strata", "Strata"), ("basalt", "Basalt"), ("ollama", "Ollama")] {
        if flt != "all" && flt.as_str() != backend {
            continue;
        }
        let items: Vec<Value> = id_list(body, backend)
            .iter()
            .filter_map(|id| model_item(body, s, backend, id, &query))
            .collect();
        if items.is_empty() {
            continue;
        }
        model_items += items.len();
        sections.push(section(Some(name), Some(&items.len().to_string()), items));
    }
    if model_items > 0 {
        sections.push(section(
            Some("Switchyard"),
            None,
            vec![
                Item::new("view-refresh", "Refresh")
                    .action(Action::new("refresh", "Refresh").shortcut("r", &["command"]))
                    .build(),
                Item::new("view-refresh-lists", "Refresh Model Lists")
                    .action(Action::new("refresh-lists", "Refresh Model Lists").shortcut("r", &["command", "shift"]))
                    .build(),
            ],
        ));
    }
    let mut list = List::new()
        .placeholder("Search models")
        .filter(filter("Backend", vec![
            ("all".to_owned(), "All Models".to_owned()),
            ("strata".to_owned(), "Strata".to_owned()),
            ("basalt".to_owned(), "Basalt".to_owned()),
            ("ollama".to_owned(), "Ollama".to_owned()),
        ]));
    if model_items == 0 && status.is_ok() {
        let title = match flt.as_str() {
            "strata" => "No Strata models yet",
            "basalt" => "No Basalt models yet",
            "ollama" => "No Ollama models yet",
            _ => "No models yet",
        };
        list = list.empty_state(empty_state(
            "no-data",
            title,
            Some("The proxy lists Strata presets and Basalt models after the PC's first wake, and Ollama models after Ollama first runs."),
        ));
    }
    for sec in sections {
        list = list.section(sec);
    }
    ViewOutcome::Rerender { ui: list.build(), calls }
}

/// One model row; None when the search query filtered it out.
fn model_item(body: &Value, s: Option<&Status>, backend: &str, id: &str, query: &str) -> Option<Value> {
    let label = preset_name(body, id);
    // TS both-law (models.tsx:133-137): a name more than one list has needs the
    // rendered section's backend said; wake-family ids carry it, single-list
    // ids carry "any" (the arm omits the backend). Eject/copy keep the real
    // backend (TS eject has no both-law; copy ignores the backend).
    let both = ["strata", "basalt", "ollama"]
        .iter()
        .filter(|b| id_list(body, b).iter().any(|x| x == id))
        .count()
        > 1;
    let seg = if both { backend } else { "any" };
    if !query.is_empty() {
        let hay = format!("{} {} {}", label.to_lowercase(), id.to_lowercase(), backend);
        if !hay.contains(query) {
            return None;
        }
    }
    let state = s.map(|st| model_state(st, id, backend)).unwrap_or("idle");
    let mut item = Item::new(&format!("{backend}:{id}"), &label);
    if label != id {
        item = item.subtitle(id);
    }
    item = item.keywords(&[id, backend]);
    if let Some(tag) = state_tag(state) {
        item = item.accessory(tag);
    }
    item = item.action(Action::new(&format!("preheat:{seg}:{id}"), "Preheat"));
    item = item.action(
        Action::new(&format!("preheat-and-wait:{seg}:{id}"), "Preheat and Wait Until Ready")
            .shortcut("return", &["command"]),
    );
    if backend == "ollama" {
        let contexts = [("8K", "8k"), ("16K", "16k"), ("32K", "32k"), ("64K", "64k"), ("128K", "128k")];
        let children: Vec<Action> = contexts
            .iter()
            .map(|(t, k)| Action::new(&format!("preheat-context-{k}:{seg}:{id}"), *t))
            .collect();
        item = item.action(
            Action::new(&format!("preheat-context:{seg}:{id}"), "Preheat with Context")
                .shortcut("k", &["command"])
                .submenu(children),
        );
    }
    if state != "idle" {
        item = item.action(
            Action::new(&format!("eject:{backend}:{id}"), "Eject").shortcut("e", &["command"]),
        );
    }
    // Copy Model ID: raw id to the clipboard, cmd+shift-c, no toast.
    item = item.action(
        Action::new(&format!("copy-model:{backend}:{id}"), "Copy Model ID")
            .shortcut("c", &["command", "shift"]),
    );
    Some(item.build())
}

/// What a model is doing right now, from the status (port of modelState).
fn model_state(s: &Status, id: &str, backend: &str) -> &'static str {
    if s.ready_models.iter().any(|m| m == id) {
        return "ready";
    }
    match backend {
        "strata" => {
            if s.strata_loading_model.as_deref() == Some(id)
                || (s.strata_loading && s.strata_running.as_deref() == Some(id))
            {
                "loading"
            } else if s.strata_running.as_deref() == Some(id) {
                "running"
            } else {
                "idle"
            }
        }
        "basalt" => {
            if s.basalt_loading_model.as_deref() == Some(id) {
                "loading"
            } else {
                "idle"
            }
        }
        _ => {
            if s.ollama_loaded.iter().any(|m| m == id) {
                "ready"
            } else {
                "idle"
            }
        }
    }
}

fn state_tag(state: &str) -> Option<Value> {
    match state {
        "ready" => Some(acc_tag("Loaded", "green")),
        "loading" => Some(acc_tag("Loading…", "orange")),
        "running" => Some(acc_tag("Running", "blue")),
        _ => None,
    }
}

/// The backend filter: first non-null of filterID/filter/value as a string;
/// known {all, strata, basalt, ollama}; anything else → "all".
fn read_filter(input: Option<&Value>) -> String {
    let raw = input.and_then(|i| {
        ["filterID", "filter", "value"]
            .iter()
            .filter_map(|k| i.get(*k))
            .find(|v| !v.is_null())
            .and_then(Value::as_str)
    });
    match raw {
        Some("strata") => "strata".into(),
        Some("basalt") => "basalt".into(),
        Some("ollama") => "ollama".into(),
        _ => "all".into(),
    }
}

/// The search query from a `search` event input ("text"), lowercased and trimmed.
fn read_query(input: Option<&Value>) -> String {
    input
        .and_then(|i| i.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// One backend's id list, leniently (missing/non-array → empty).
fn id_list(body: &Value, key: &str) -> Vec<String> {
    body.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The preset's display name where it differs from its id.
fn preset_name(body: &Value, id: &str) -> String {
    body.get("names")
        .and_then(|n| n.get(id))
        .and_then(Value::as_str)
        .unwrap_or(id)
        .to_owned()
}

/// One-shot toast text (models.tsx withToast titles; U+2026 ellipsis).
fn hud_toast(verb: &str, label: &str) -> Value {
    let text = if verb == "eject" {
        format!("Ejecting {label}\u{2026}")
    } else {
        format!("Preheating {label}\u{2026}")
    };
    serde_json::json!({ "type": "hud", "text": text })
}