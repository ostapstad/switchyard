// The Basalt Monitor view: Basalt's own /metrics fetched through the proxy
// (port of basalt-monitor.tsx). Event-driven, NOT polled: render once per
// event — a Refresh action re-fetches and re-renders; no timers, no
// background threads. Side effects run first (errors ignored — the fresh
// re-fetch below is the feedback), then status is fetched, then — only when
// Basalt is up — the metrics, and the UI renders from the fresh data.
//
// Declared parity gap: the TSX navigationTitle (basalt-monitor.tsx :66) is
// DROPPED — render.rs's Detail builder has no title field and render.rs is
// out of this wave's scope.
use crate::api::{self, Status};
use crate::handlers::{Ctx, ViewOutcome};
use crate::monitor_view::host_up_note;
use crate::protocol::action_id;
use crate::render::{Action, Detail};
use serde_json::Value;

/// A note as page markdown: the note's FIRST LINE becomes the `##` heading,
/// the rest of the note follows (basalt-monitor.tsx :60 composition — the
/// same shape monitor_view uses for its notes).
fn note_markdown(note: &str) -> String {
    let mut lines = note.split('\n');
    let head = lines.next().unwrap_or("");
    format!("## {head}\n\n{}", lines.collect::<Vec<&str>>().join("\n"))
}

/// The number law (basalt-monitor.tsx :15-17): round to 1 decimal; whole
/// numbers print WITHOUT ".0" (Rust's f64 Display already does: 20.0 →
/// "20"); missing or non-numeric → None (TS's undefined → the line is
/// skipped).
fn num(v: Option<&Value>) -> Option<String> {
    let n = v?.as_f64()?;
    if !n.is_finite() {
        return None;
    }
    Some(format!("{}", (n * 10.0).round() / 10.0))
}

/// A plain object (basalt-monitor.tsx :19-21): objects only — arrays and
/// every other non-object are excluded.
fn obj(v: Option<&Value>) -> Option<&Value> {
    match v {
        Some(v) if v.is_object() => Some(v),
        _ => None,
    }
}

/// The metrics object (lib/api.ts getBasaltMetrics :207-212): body.metrics
/// when it is an object OR an array (JS `typeof m === "object"` admits
/// arrays), else the whole body.
fn metrics_of(body: &Value) -> &Value {
    match body.get("metrics") {
        Some(v) if v.is_object() || v.is_array() => v,
        _ => body,
    }
}

/// The summary lines (basalt-monitor.tsx :23-37), in TSX order, joined with
/// blank lines. tok = live.tok_s ?? m.tok_s; num never yields "" so the
/// TSX's `if (tok)` truthiness ≡ Some(...) here. Swap/Queue limits ride as
/// compact JSON (serde_json's Display matches JSON.stringify; key ORDER is
/// an accepted deviation).
fn summary(m: &Value, st: &Status) -> String {
    let mut lines: Vec<String> = Vec::new();
    let loaded = &st.basalt_loaded;
    lines.push(format!(
        "**Loaded:** {}",
        if loaded.is_empty() { "—".to_owned() } else { loaded.join(", ") }
    ));
    let live = obj(m.get("live"));
    let tok = live
        .and_then(|l| num(l.get("tok_s")))
        .or_else(|| num(m.get("tok_s")));
    if let Some(tok) = tok {
        lines.push(format!("**Decode:** {tok} tok/s"));
    }
    if let Some(gen) = live.and_then(|l| num(l.get("generated"))) {
        lines.push(format!("**Generated:** {gen}"));
    }
    if let Some(swap) = obj(m.get("swap")) {
        lines.push(format!("**Swap:** {swap}"));
    }
    if let Some(queue) = obj(m.get("queue_limits")) {
        lines.push(format!("**Queue limits:** {queue}"));
    }
    lines.join("\n\n")
}

/// The raw metrics as a fenced ```json block (basalt-monitor.tsx :58):
/// compact JSON truncated at 4000 CHARS (never a byte slice).
fn raw_metrics(m: &Value) -> String {
    m.to_string().chars().take(4000).collect()
}

pub fn basalt_monitor_view(ctx: &Ctx, input: Option<&Value>) -> ViewOutcome {
    let client = ctx.client();
    // Side effects first; errors ignored — the fresh fetch below is the feedback.
    let mut calls: Vec<Value> = Vec::new();
    if let Some(a) = action_id(input.unwrap_or(&Value::Null)) {
        match a.as_str() {
            // Open Extension Settings: the handoff closes the view — no side
            // effect, no re-fetch; the call rides a bare Finish.
            "open-settings" => {
                return ViewOutcome::Done {
                    finish_json: None,
                    calls: vec![serde_json::json!({ "type": "openSettings" })],
                };
            }
            // Refresh: no side effect and no TS toast → no hud call; the
            // get_status below IS the re-fetch.
            "refresh" => {}
            "preheat-basalt" => {
                let _ = api::wake(&client, None, Some("basalt"), None);
                calls.push(serde_json::json!({ "type": "hud", "text": "Preheating Basalt…" }));
            }
            "wake" => {
                let _ = api::wake(&client, None, Some("none"), None);
                calls.push(serde_json::json!({ "type": "hud", "text": "Waking…" }));
            }
            // Unknown ids: re-render as-is.
            _ => {}
        }
    }
    let host = api::host_name(client.cache_dir);
    let status = api::get_status(&client);
    let s: Option<&Status> = status.as_ref().ok();
    // Load shape (basalt-monitor.tsx :39-49), in order: host down → shared
    // note; Basalt down → preheat note and NO metrics fetch (exactly one
    // request); else Basalt's /metrics through the proxy — a failed reply
    // (TS throws ProxyError on !ok) or a transport error becomes the note.
    let markdown = match &status {
        Err(err) => format!("## Can't read the proxy\n\n{err}"),
        Ok(st) => {
            if !st.host_up {
                note_markdown(&host_up_note(&host, &st.phase))
            } else if !st.basalt_up {
                note_markdown("Basalt isn't running.\nPreheat it (⌘⇧P) to start it.")
            } else {
                match api::get_basalt_metrics(&client) {
                    Ok(reply) if reply.ok => {
                        let m = metrics_of(&reply.body);
                        format!("# Basalt\n\n{}\n\n```json\n{}\n```", summary(m, st), raw_metrics(m))
                    }
                    Ok(reply) => note_markdown(&format!(
                        "Couldn't read Basalt's metrics through the proxy:\n\n```\n{}\n```",
                        reply.message
                    )),
                    Err(why) => note_markdown(&format!(
                        "Couldn't read Basalt's metrics through the proxy:\n\n```\n{why}\n```"
                    )),
                }
            }
        }
    };
    let mut detail = Detail::new(&markdown);
    // Actions (basalt-monitor.tsx :68-88): ids/shortcuts/visibility from the
    // TSX; toasts ride as hud calls on the outcome (law 2).
    detail = detail.action(Action::new("refresh", "Refresh").shortcut("r", &["command"]));
    if s.map_or(true, |st| !st.basalt_up || st.basalt_loaded.is_empty()) {
        // Preheat Basalt: visible when Basalt is down OR nothing is loaded
        // (or no status at all — the TSX's !s?.basalt_up). cmd+shift+P.
        detail = detail.action(
            Action::new("preheat-basalt", "Preheat Basalt").shortcut("p", &["command", "shift"]),
        );
    }
    if let Some(st) = s {
        if !st.host_up {
            // Wake {host}: visible ONLY when the host is down.
            detail = detail.action(
                Action::new("wake", &format!("Wake {host}")).shortcut("w", &["command"]),
            );
        }
    }
    detail = detail.action(Action::new("open-settings", "Open Extension Settings"));
    ViewOutcome::Rerender {
        ui: detail.build(),
        calls,
    }
}