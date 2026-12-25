// The Basalt Stats view: Basalt's own monitor through the proxy — a
// Single-stream section (one line per request: decode rate, TTFT, wallclock,
// token counts, draft acceptance) and a Parallel section (in-flight vs
// capacity, total decode throughput, and the live slot matrix). Event-driven,
// NOT polled: render once per event — a Refresh action re-fetches and
// re-renders; no timers, no background threads. Side effects run first
// (errors ignored — the fresh re-fetch below is the feedback), then status is
// fetched, then — only when Basalt is up — the monitor, and the UI renders
// from the fresh data. Load shape mirrors basalt_monitor_view.
//
// Declared parity gap: the design's navigationTitle ("Basalt Stats") is
// DROPPED — render.rs's Detail builder has no title field and render.rs is
// out of this wave's scope (same ruling as the basalt-monitor wave).
use crate::api::{self, Status};
use crate::handlers::{Ctx, ViewOutcome};
use crate::monitor_view::host_up_note;
use crate::protocol::action_id;
use crate::render::{Action, Detail};
use serde_json::Value;

/// A note as page markdown: the note's FIRST LINE becomes the `##` heading,
/// the rest of the note follows (same composition basalt_monitor_view uses).
fn note_markdown(note: &str) -> String {
    let mut lines = note.split('\n');
    let head = lines.next().unwrap_or("");
    format!("## {head}\n\n{}", lines.collect::<Vec<&str>>().join("\n"))
}

/// The number law (same as basalt_monitor_view): round to 1 decimal; whole
/// numbers print WITHOUT ".0" (Rust's f64 Display already does: 20.0 →
/// "20"); missing or non-numeric → None.
fn num(v: Option<&Value>) -> Option<String> {
    let n = v?.as_f64()?;
    if !n.is_finite() {
        return None;
    }
    Some(format!("{}", (n * 10.0).round() / 10.0))
}

/// A plain object: objects only — arrays and every other non-object are
/// excluded (lenient reads never panic on missing/odd keys).
fn obj(v: Option<&Value>) -> Option<&Value> {
    match v {
        Some(v) if v.is_object() => Some(v),
        _ => None,
    }
}

/// A numeric slot: the number law, or "—" when missing/non-numeric — the
/// line still renders.
fn slot(v: Option<&Value>) -> String {
    num(v).unwrap_or_else(|| "—".to_owned())
}

/// A string slot: the value when a non-empty string, else "—".
fn str_slot(v: Option<&Value>) -> String {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("—")
        .to_owned()
}

/// One request line, lenient: completed (finished_at present and non-null) →
/// the stats line; in-flight → state since started_at. EVERY missing or
/// non-numeric piece renders as "—" in its slot.
fn request_line(r: &Value) -> String {
    let model = str_slot(r.get("model"));
    let timings = obj(r.get("timings"));
    let usage = obj(r.get("usage"));
    let finished = matches!(r.get("finished_at"), Some(v) if !v.is_null());
    if finished {
        format!(
            "- {model}: {} tok/s decode, TTFT {} s, {} s wallclock, {}+{} tokens, draft {}/{}",
            slot(timings.and_then(|t| t.get("predicted_per_second"))),
            slot(r.get("first_token_s")),
            slot(r.get("wallclock_s")),
            slot(usage.and_then(|u| u.get("completion_tokens"))),
            slot(usage.and_then(|u| u.get("prompt_tokens"))),
            slot(timings.and_then(|t| t.get("draft_n_accepted"))),
            slot(timings.and_then(|t| t.get("draft_n"))),
        )
    } else {
        let state = str_slot(r.get("state"));
        let started = str_slot(r.get("started_at"));
        format!("- {model}: {state} since {started}")
    }
}

/// The Single-stream lines: one per request, in body order; requests
/// missing/empty → the single `(no requests yet)` line. Joined with single
/// newlines (the section is fenced by blank lines above and below).
fn single_stream(monitor: Option<&Value>) -> String {
    let requests = monitor.and_then(|m| m.get("requests")).and_then(Value::as_array);
    match requests {
        Some(reqs) if !reqs.is_empty() => reqs.iter().map(request_line).collect::<Vec<String>>().join("\n"),
        _ => "(no requests yet)".to_owned(),
    }
}

/// The Parallel lines: aggregate first (in flight, total decode), then one
/// line per slot, 1-based. Processing → full stats; idle → slot + state.
/// slots missing/not-an-array/empty → the single `(no slots reported)` line.
fn parallel(monitor: Option<&Value>, slots_raw: Option<&Value>) -> String {
    let slots = slots_raw.and_then(Value::as_array);
    let Some(slots) = slots.filter(|s| !s.is_empty()) else {
        return "(no slots reported)".to_owned();
    };
    let mut lines: Vec<String> = Vec::new();
    // In flight: {in_flight}/{capacity} — each missing piece its own "—".
    let in_flight = monitor.and_then(|m| m.get("in_flight"));
    let capacity = monitor.and_then(|m| m.get("capacity"));
    lines.push(format!("- In flight: {}/{}", slot(in_flight), slot(capacity)));
    // Total decode: the sum of tok_s over processing slots, per the number
    // law; zero processing slots (or none numeric) → the sum prints 0.
    let total: f64 = slots
        .iter()
        .filter(|s| s.get("is_processing").and_then(Value::as_bool) == Some(true))
        .filter_map(|s| s.get("tok_s").and_then(Value::as_f64))
        .filter(|n| n.is_finite())
        .sum();
    // An empty f64 sum is -0.0 in this toolchain; normalize negative zero so
    // Display prints `0`, not `-0`.
    let shown = (total * 10.0).round() / 10.0;
    let shown = if shown == 0.0 { 0.0 } else { shown };
    lines.push(format!("- Total decode: {} tok/s", shown));
    for (i, s) in slots.iter().enumerate() {
        let idx = i + 1;
        if s.get("is_processing").and_then(Value::as_bool) == Some(true) {
            let state = str_slot(s.get("state"));
            lines.push(format!(
                "- Slot {idx} ({state}): {} tok/s, TTFT {} s, ctx {}, draft {}",
                slot(s.get("tok_s")),
                slot(s.get("ttft_s")),
                slot(s.get("ctx_used")),
                slot(s.get("draft_len")),
            ));
        } else {
            lines.push(format!("- Slot {idx}: {}", str_slot(s.get("state"))));
        }
    }
    lines.join("\n")
}

/// The body: the settled composition — Single-stream section, then Parallel;
/// sections separated by blank lines, lines within a section by single
/// newlines (mirroring the landed views' blank-line discipline).
fn render_stats(body: &Value) -> String {
    let monitor = obj(body.get("monitor"));
    let single = single_stream(monitor);
    let parallel = parallel(monitor, body.get("slots"));
    format!("# Basalt Stats\n\n## Single-stream\n\n{single}\n\n## Parallel\n\n{parallel}")
}

pub fn basalt_stats_view(ctx: &Ctx, input: Option<&Value>) -> ViewOutcome {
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
            // Refresh: no side effect and no hud call; the get_status below IS
            // the re-fetch.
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
    // Load shape mirrors basalt_monitor_view, in order: host down → shared
    // note; Basalt down → preheat note and NO monitor fetch (exactly one
    // request); else the monitor through the proxy — a failed reply (!ok) or
    // a transport error becomes the note.
    let markdown = match &status {
        Err(err) => format!("## Can't read the proxy\n\n{err}"),
        Ok(st) => {
            if !st.host_up {
                note_markdown(&host_up_note(&host, &st.phase))
            } else if !st.basalt_up {
                note_markdown("Basalt isn't running.\nPreheat it (⌘⇧P) to start it.")
            } else {
                match api::get_basalt_monitor(&client) {
                    Ok(reply) if reply.ok => render_stats(&reply.body),
                    Ok(reply) => note_markdown(&format!(
                        "Couldn't read Basalt's stats through the proxy:\n\n```\n{}\n```",
                        reply.message
                    )),
                    Err(why) => note_markdown(&format!(
                        "Couldn't read Basalt's stats through the proxy:\n\n```\n{why}\n```"
                    )),
                }
            }
        }
    };
    let mut detail = Detail::new(&markdown);
    // Actions: ids/shortcuts mirror the landed views (refresh cmd+r; preheat
    // cmd+shift+p; wake cmd+w only when the host is down; open settings last).
    detail = detail.action(Action::new("refresh", "Refresh").shortcut("r", &["command"]));
    if s.map_or(true, |st| !st.basalt_up) {
        // Preheat Basalt: visible when Basalt is down (or no status at all).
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