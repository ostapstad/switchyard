// The monitor view: Strata's monitor text fetched over SSH from the host,
// with the host's sleep state as a note when there is nothing to watch
// (port of monitor.tsx). Event-driven, NOT polled: render once per event —
// a Refresh action re-fetches and re-renders; no timers, no background
// threads. Side effects run first (errors ignored — the fresh re-fetch below
// is the feedback), then status is fetched and the UI rendered from the
// fresh data.
//
// Declared parity gap: the TSX navigationTitle (monitor.tsx :44 — the dynamic
// "Strata Monitor · <first message line>") is DROPPED — the Tinycast wire
// has no title field.
use crate::api::{self, Status};
use crate::handlers::{Ctx, ViewOutcome};
use crate::pc;
use crate::protocol::action_id;
use crate::render::{Action, Detail};
use serde_json::Value;

/// The host-down note — waking vs asleep — shared with the basalt-monitor and
/// menu-bar waves (R2b-i shared-note law). Exact strings pinned from
/// monitor.tsx :18.
pub(crate) fn host_up_note(host: &str, phase: &str) -> String {
    if phase == "waking" {
        format!("⏰ {host} is waking up…")
    } else {
        format!("💤 {host} is asleep.")
    }
}

/// The Ok snapshot as a fenced code block (monitor.tsx :36). pub(crate): the
/// handlers test module pins the composition directly (no SSH spawn in tests).
pub(crate) fn fenced_screen(screen: &str) -> String {
    format!("```\n{screen}\n```")
}

/// A note as page markdown: the note's FIRST LINE becomes the `##` heading,
/// the rest of the note follows (monitor.tsx :38 composition, exactly).
fn note_markdown(note: &str) -> String {
    let mut lines = note.split('\n');
    let head = lines.next().unwrap_or("");
    format!("## {head}\n\n{}", lines.collect::<Vec<&str>>().join("\n"))
}

pub fn monitor_view(ctx: &Ctx, input: Option<&Value>) -> ViewOutcome {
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
            "preheat-strata" => {
                let _ = api::wake(&client, None, Some("strata"), None);
                calls.push(serde_json::json!({ "type": "hud", "text": "Preheating Strata…" }));
            }
            "wake" => {
                let _ = api::wake(&client, None, Some("none"), None);
                calls.push(serde_json::json!({ "type": "hud", "text": "Waking…" }));
            }
            "open-terminal" => {
                // The TSX calls openMonitorInTerminal directly (no ensure-up):
                // fire-and-forget the landed launcher, toast, then re-render.
                let _ = pc::open_monitor_in_terminal(ctx.prefs);
                calls.push(serde_json::json!({ "type": "hud", "text": "Opening the monitor…" }));
            }
            // Unknown ids: re-render as-is.
            _ => {}
        }
    }
    let host = api::host_name(client.cache_dir);
    let status = api::get_status(&client);
    let s: Option<&Status> = status.as_ref().ok();
    // Load shape (monitor.tsx :16-27), in order: host down → note only;
    // strata down with nothing loading → note only (no SSH — Strata's monitor
    // needs a running server); else the one-shot snapshot over SSH.
    let markdown = match &status {
        // Error page (monitor.tsx :34): pinned text. With no status the TSX
        // action set keeps Preheat (!s?.strata_up is true) and hides Wake
        // (the s && guard) — computed below from Option<&Status>.
        Err(err) => format!("## Can't read the proxy\n\n{err}"),
        Ok(st) => {
            if !st.host_up {
                note_markdown(&host_up_note(&host, &st.phase))
            } else if !st.strata_up && st.strata_loading_model.as_deref().unwrap_or("").is_empty() {
                note_markdown("Strata isn't running.\nPreheat it (⌘P) to watch it load.")
            } else {
                match pc::monitor_snapshot(ctx.prefs.pc_ssh.as_deref(), &ctx.prefs.strata_cli) {
                    Ok(screen) => fenced_screen(&screen),
                    Err(why) => note_markdown(&format!(
                        "Couldn't read Strata's monitor over SSH:\n\n```\n{why}\n```"
                    )),
                }
            }
        }
    };
    let mut detail = Detail::new(&markdown);
    // Actions (monitor.tsx :48-71): ids/shortcuts/visibility from the TSX;
    // toasts ride as hud calls on the outcome (law 2).
    detail = detail.action(Action::new("refresh", "Refresh").shortcut("r", &["command"]));
    detail = detail.action(
        Action::new("open-terminal", "Open Full Monitor in Terminal").shortcut("t", &["command"]),
    );
    if s.map_or(true, |st| !st.strata_up) {
        // Preheat Strata: visible ONLY when !strata_up (or no status at all —
        // the TSX's !s?.strata_up).
        detail = detail.action(
            Action::new("preheat-strata", "Preheat Strata").shortcut("p", &["command"]),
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
