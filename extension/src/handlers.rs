// Command handlers: one path per no-view command, all sharing the start
// frame's Prefs, dataFolder cache, and proxy transport. The terminal launcher
// is injected so tests never spawn processes.
//
// Error convention: every Err returned from here is a bare user-facing
// message; main.rs prepends "❌ " uniformly (matching the pinned HUD strings).
use crate::api::{self, Client, Transport};
use crate::basalt_monitor_view::basalt_monitor_view;
use crate::basalt_stats_view::basalt_stats_view;
use crate::framing::write_frame;
use crate::menu_bar_view::menu_bar_view;
use crate::models_view::models_view;
use crate::monitor_view::monitor_view;
use crate::prefs::Prefs;
use crate::protocol::{action_id, ExtFrame, HostFrame, StartFrame};
use crate::render::{meta_tags, meta_text, Action, Detail};
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// Everything a handler needs, assembled once from the start frame.
pub struct Ctx<'a> {
    pub prefs: &'a Prefs,
    /// The start frame's dataFolder (cache lives at <dataFolder>/cache/<key>).
    pub data_folder: Option<&'a Path>,
    pub transport: &'a dyn Transport,
    /// How long monitor-terminal waits for the host to wake (default 180 s).
    pub wake_limit: Duration,
    /// How often monitor-terminal re-polls status (default 2 s).
    pub wake_poll: Duration,
}

impl<'a> Ctx<'a> {
    pub fn client(&self) -> Client<'a> {
        Client::new(&self.prefs.proxy_url, &self.prefs.api_key, self.transport, self.data_folder)
    }
}

/// The default terminal launcher (overridden in tests).
pub fn default_launch(ctx: &Ctx) -> Result<String, String> {
    crate::pc::open_monitor_in_terminal(ctx.prefs)
}

/// First line of a message, verbatim (HUDs are single-line; run.ts firstLine
/// splits on "\n" with NO trim — parity law).
fn first_line(m: &str) -> String {
    m.lines().next().unwrap_or("").to_owned()
}

/// Reply → HUD text: ok → first line; !ok or Err → error message (main adds ❌).
fn with_hud(result: Result<api::Reply, String>) -> Result<String, String> {
    match result {
        Ok(r) if r.ok => Ok(first_line(&r.message)),
        Ok(r) => Err(first_line(&r.message)),
        Err(m) => Err(m),
    }
}

/// Parse the optional `context` argument: "64k" → 65536, "1.5k" → 1536, plain
/// digit counts pass through; ""/None → Ok(None); anything else → Err(()).
pub fn parse_context(raw: Option<&str>) -> Result<Option<u64>, ()> {
    let s = raw.map(str::trim).unwrap_or("");
    if s.is_empty() {
        return Ok(None);
    }
    let bytes: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut int_part = String::new();
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        int_part.push(bytes[i]);
        i += 1;
    }
    let mut frac_part = String::new();
    if i < bytes.len() && bytes[i] == '.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            frac_part.push(bytes[i]);
            i += 1;
        }
    }
    while i < bytes.len() && (bytes[i] == ' ' || bytes[i] == '\t') {
        i += 1;
    }
    let mut kilo = false;
    if i < bytes.len() && (bytes[i] == 'k' || bytes[i] == 'K') {
        kilo = true;
        i += 1;
    }
    if i != bytes.len() || (int_part.is_empty() && frac_part.is_empty()) {
        return Err(());
    }
    let digits = if frac_part.is_empty() {
        int_part
    } else {
        format!("{int_part}.{frac_part}")
    };
    let value: f64 = digits.parse().map_err(|_| ())?;
    let scaled = if kilo { value * 1024.0 } else { value };
    let rounded = scaled.round() as u64;
    if rounded == 0 {
        return Err(());
    }
    Ok(Some(rounded))
}

/// Run the command named by the start frame. Unknown commands fail (no panic).
pub fn dispatch_with<'a, L>(
    ctx: &Ctx<'a>,
    launch: L,
    start: &StartFrame,
) -> Result<String, String>
where
    L: Fn(&Ctx<'a>) -> Result<String, String>,
{
    let cmd = start.command.trim();
    match cmd {
        "wake" => with_hud(api::wake(&ctx.client(), None, Some("none"), None)),
        "sleep" => with_hud(api::sleep(&ctx.client())),
        "eject" => with_hud(api::eject_all(&ctx.client())),
        "refresh" => with_hud(api::purge(&ctx.client())),
        "preheat-strata" => with_hud(api::wake(&ctx.client(), None, Some("strata"), None)),
        "preheat-basalt" => with_hud(api::wake(&ctx.client(), None, Some("basalt"), None)),
        "preheat-named" => preheat_named(ctx, start),
        "monitor-terminal" => monitor_terminal(ctx, launch),
        other => Err(format!("Unknown command: {other}")),
    }
}

/// Run the command with the real terminal launcher.
pub fn dispatch(ctx: &Ctx, start: &StartFrame) -> Result<String, String> {
    dispatch_with(ctx, default_launch, start)
}

/// The six view/menu-bar commands: they open a persistent screen and run the
/// view loop instead of dispatch's run-once-and-finish path.
pub fn is_view_command(name: &str) -> bool {
    matches!(
        name.trim(),
        "models" | "status" | "monitor" | "basalt-monitor" | "menu-bar" | "basalt-stats"
    )
}

/// What a view render pass decides. The loop assigns revisions itself; the
/// render fn only says "keep rendering this UI" or "the view is done".
/// `calls` are fire-and-forget host calls (spec §15) riding on the outcome;
/// the loop emits them as request frames BEFORE the render/finish they
/// accompany, each wrapped with a unique session id.
#[derive(Debug)]
pub enum ViewOutcome {
    /// Keep the view open: the loop emits a Render frame carrying `ui` at the
    /// next strictly-rising revision, preceded by any `calls`.
    Rerender { ui: Value, calls: Vec<Value> },
    /// The view is done: the loop emits exactly ONE Finish frame and exits.
    /// `finish_json`, when present, is written as the finish frame's JSON
    /// verbatim; `None` emits the default `{"type":"finish"}`. Any `calls`
    /// are emitted as request frames before the finish.
    Done { finish_json: Option<Value>, calls: Vec<Value> },
}

/// Route view commands to their render pass. "status" renders the live status
/// Detail, "models" the model list, "monitor" the Strata monitor; every other
/// view command still renders the stage-3 empty-state stub (R2b replaces that).
pub fn view_dispatch(ctx: &Ctx, start: &StartFrame, input: Option<&Value>) -> ViewOutcome {
    match start.command.trim() {
        "status" => status_view(ctx, start, input),
        "models" => models_view(ctx, input),
        "monitor" => monitor_view(ctx, input),
        "basalt-monitor" => basalt_monitor_view(ctx, input),
        "menu-bar" => menu_bar_view(ctx, input),
        "basalt-stats" => basalt_stats_view(ctx, input),
        _ => ViewOutcome::Rerender {
            ui: serde_json::json!({"ui": "list", "items": [{"title": "Not implemented yet"}]}),
            calls: vec![],
        },
    }
}

/// The status view: run the side effect pinned to the triggered action, then
/// re-fetch the proxy status and render it. Stateless — every render is
/// (ctx, start, input) → ViewOutcome. Side-effect errors are ignored: the
/// action's fixed-text HUD call (status.tsx withToast parity) rides the
/// re-render frame, and the re-rendered status is the feedback.
fn status_view(ctx: &Ctx, _start: &StartFrame, input: Option<&Value>) -> ViewOutcome {
    let client = ctx.client();
    // "open-settings" (status.tsx:156, sibling precedent): open the settings
    // screen — no side effect, no re-fetch.
    if action_id(input.unwrap_or(&Value::Null)).as_deref() == Some("open-settings") {
        return ViewOutcome::Done {
            finish_json: None,
            calls: vec![serde_json::json!({ "type": "openSettings" })],
        };
    }
    // Side effects first: each action's fixed-text HUD call (status.tsx
    // withToast titles, one-shot — monitor/basalt precedent) rides the frame.
    let mut calls: Vec<Value> = Vec::new();
    match action_id(input.unwrap_or(&Value::Null)).as_deref() {
        // "refresh": no side effect — the get_status below IS the re-fetch.
        Some("wake") => {
            let _ = api::wake(&client, None, Some("none"), None);
            calls.push(serde_json::json!({ "type": "hud", "text": "Waking…" }));
        }
        Some("eject-all") => {
            let _ = api::eject_all(&client);
            calls.push(serde_json::json!({ "type": "hud", "text": "Ejecting…" }));
        }
        Some("preheat-strata") => {
            let _ = api::wake(&client, None, Some("strata"), None);
            calls.push(serde_json::json!({ "type": "hud", "text": "Preheating Strata…" }));
        }
        Some("preheat-basalt") => {
            let _ = api::wake(&client, None, Some("basalt"), None);
            calls.push(serde_json::json!({ "type": "hud", "text": "Preheating Basalt…" }));
        }
        Some("sleep") => {
            let _ = api::sleep(&client);
            calls.push(serde_json::json!({ "type": "hud", "text": "Going to sleep…" }));
        }
        Some("refresh-lists") => {
            let _ = api::purge(&client);
            calls.push(serde_json::json!({ "type": "hud", "text": "Refreshing model lists…" }));
        }
        // monitor / basalt-monitor / unknown ids: re-render as-is (R2b fills them).
        _ => {}
    }
    match api::get_status(&client) {
        // Error page: the sibling convention ("## Can't read the proxy",
        // monitor_view.rs / monitor.tsx:34). Declared gap: status.tsx:22-23
        // keeps the LAST status plus a "⚠️ Can't read the proxy right now"
        // banner — the stateless Rust port renders no stale data.
        Err(err) => ViewOutcome::Rerender {
            ui: Detail::new(&format!("## Can't read the proxy\n\n{err}")).build(),
            calls,
        },
        Ok(s) => {
            let host = api::host_name(client.cache_dir);
            let mut detail = Detail::new(&status_markdown(&s));
            for row in status_metadata(&host, &s) {
                detail = detail.metadata(row);
            }
            for a in status_actions(&host, &s) {
                detail = detail.action(a);
            }
            ViewOutcome::Rerender { ui: detail.build(), calls }
        }
    }
}

/// The status message as page markdown: the lines before the first "⚠️" line,
/// plus a code block for last_error (port of status.tsx statusMarkdown).
fn status_markdown(s: &api::Status) -> String {
    let lines: Vec<&str> = s.message.split('\n').collect();
    let head = match lines.iter().position(|l| l.starts_with("⚠️")) {
        Some(i) => &lines[..i],
        None => lines.as_slice(),
    };
    // A message whose FIRST line starts with "⚠️" leaves head empty: TS
    // renders "## undefined" here (status.tsx:167 — a TS bug the port does
    // not mirror, and head[0] would panic). No heading, body only.
    let mut md = match head.first() {
        Some(first) => format!("## {first}\n\n{}", head[1..].join("  \n")),
        None => String::new(),
    };
    if let Some(e) = s.last_error.as_deref().filter(|e| !e.is_empty()) {
        md.push_str(&format!("\n\n---\n**⚠️ Last error**\n\n```\n{e}\n```"));
    }
    md
}

/// The host's state tag for the metadata tag list (port of status.tsx).
fn pc_tag(s: &api::Status) -> (String, String) {
    if s.host_up {
        ("Awake".to_owned(), "green".to_owned())
    } else if s.phase == "waking" {
        ("Waking…".to_owned(), "orange".to_owned())
    } else {
        ("Asleep".to_owned(), "gray".to_owned())
    }
}

/// Strata row text (port of status.tsx StatusMetadata).
fn strata_text(s: &api::Status) -> String {
    if let Some(m) = s.strata_loading_model.as_deref().filter(|m| !m.is_empty()) {
        return format!("Loading {m}");
    }
    if let Some(m) = s.strata_loaded.as_deref().filter(|m| !m.is_empty()) {
        return format!("{m} (loaded)");
    }
    if let Some(m) = s.strata_running.as_deref().filter(|m| !m.is_empty()) {
        return format!("{m} (running)");
    }
    if s.strata_up {
        "Running".to_owned()
    } else {
        "Stopped".to_owned()
    }
}

/// Ollama row text (port of status.tsx StatusMetadata).
fn ollama_text(s: &api::Status) -> String {
    if !s.ollama_loaded.is_empty() {
        s.ollama_loaded.join(", ")
    } else if s.ollama_up {
        "Running, nothing loaded".to_owned()
    } else {
        "Stopped".to_owned()
    }
}

/// Basalt row text (port of status.tsx StatusMetadata).
fn basalt_text(s: &api::Status) -> String {
    if let Some(m) = s.basalt_loading_model.as_deref().filter(|m| !m.is_empty()) {
        return format!("Loading {m}");
    }
    if !s.basalt_loaded.is_empty() {
        return format!("{} (loaded)", s.basalt_loaded.join(", "));
    }
    if s.basalt_up {
        "Running, no model loaded".to_owned()
    } else {
        "Stopped".to_owned()
    }
}

/// Sleeps row text (port of status.tsx StatusMetadata).
fn sleeps_text(s: &api::Status) -> String {
    if s.keep_awake == Some(true) {
        "Cancelled (keep-awake)".to_owned()
    } else if let Some(secs) = s.eject_suspend_in_secs.or(s.suspend_in_secs) {
        format!("in {}", api::human_secs(secs.max(0) as u64))
    } else if s.host_up && !s.woken_by_proxy {
        "Never on its own (woken manually)".to_owned()
    } else {
        "—".to_owned()
    }
}

/// The action list (port of status.tsx): stable ids in order; sleep carries
/// the busy warning in its title (no wire confirm primitive) and the
/// destructive role. Visibility gates (status.tsx:112/:120/:128): Wake only
/// when the host is down, Eject All only when something is loaded, Sleep only
/// when the host is up; "Open Extension Settings" is always last.
fn status_actions(host: &str, s: &api::Status) -> Vec<Action> {
    let mut actions = vec![
        Action::new("refresh", "Refresh"),
        Action::new("monitor", "Strata Monitor"),
        Action::new("basalt-monitor", "Basalt Monitor"),
        Action::new("preheat-strata", "Preheat Strata"),
        Action::new("preheat-basalt", "Preheat Basalt"),
    ];
    if !s.host_up {
        actions.push(Action::new("wake", &format!("Wake {host}")));
    }
    let something_loaded = !s.strata_loaded.as_deref().unwrap_or("").is_empty()
        || !s.basalt_loaded.is_empty()
        || !s.ollama_loaded.is_empty();
    if something_loaded {
        actions.push(Action::new("eject-all", "Eject All Models"));
    }
    if s.host_up {
        let sleep_title = if s.inflight > 0 {
            format!("Sleep {host} — {} answer(s) are still running and will be cut off.", s.inflight)
        } else {
            format!("Sleep {host}")
        };
        actions.push(Action::new("sleep", &sleep_title).destructive());
    }
    actions.push(Action::new("refresh-lists", "Refresh Model Lists"));
    actions.push(Action::new("open-settings", "Open Extension Settings"));
    actions
}

/// The metadata rows (port of status.tsx StatusMetadata; the "Doing"/phase
/// row and separators have no wire equivalent and are dropped).
fn status_metadata(host: &str, s: &api::Status) -> Vec<Value> {
    let ready = s.ready_models.join(", ");
    let mut rows = vec![
        meta_tags(host, vec![pc_tag(s)]),
        meta_text("Strata", &strata_text(s)),
        meta_text("Basalt", &basalt_text(s)),
        meta_text("Ollama", &ollama_text(s)),
        meta_text("Ready to answer", if ready.is_empty() { "—" } else { &ready }),
        meta_text("Answers running", &s.inflight.to_string()),
        meta_text("Sleeps", &sleeps_text(s)),
    ];
    if let Some(k) = s.strata_keep_alive.as_deref().filter(|k| !k.is_empty()) {
        rows.push(meta_text("Strata keep-alive", k));
    }
    rows
}

/// How a view loop ended.
pub enum ViewEnd {
    /// The render fn returned Done; the Finish frame was already emitted.
    Finished,
    /// The host sent Stop; exit without a finish frame.
    Stopped,
    /// The frame source ended (stdin closed); nothing left to do.
    Closed,
}

/// The stale-revision guard: a Render may only be emitted when its revision
/// strictly exceeds the last emitted one. Stale renders are dropped — the
/// host silently drops them too, so we never send them. Err = dropped.
fn emit_render(
    stdout: &mut impl Write,
    last: u64,
    revision: u64,
    token: Option<&str>,
    ui: Value,
) -> Result<(), String> {
    if revision <= last {
        return Err(format!("stale render dropped: revision {revision} <= last {last}"));
    }
    let frame = ExtFrame::Render { revision, ui, screen_token: token.map(str::to_owned) }
        .to_json()
        .to_string();
    write_frame(stdout, frame.as_bytes()).map_err(|e| format!("could not write render frame: {e}"))
}

/// Emit the calls riding on a view outcome as request frames, BEFORE the
/// render/finish they accompany. Ids are session-unique: the loop's counter
/// owns them (monotonic from 1), each call wrapped in one frame.
fn emit_calls(stdout: &mut impl Write, next_id: &mut u64, calls: Vec<Value>) -> Result<(), String> {
    for call in calls {
        *next_id += 1;
        let frame = ExtFrame::Request { id: *next_id, call }.to_json().to_string();
        write_frame(stdout, frame.as_bytes()).map_err(|e| format!("could not write request frame: {e}"))?;
    }
    Ok(())
}

/// The view loop: consume parsed host frames, keep one screen open, and route
/// events by screenToken. Generic over the frame source (tests feed a plain
/// iterator — no stdin) and the render fn (no network in tests).
///
/// - On the Screen frame: store the token, run the render fn once (initial
///   render, input `None`) and emit its UI at revision 1.
/// - On an Event frame whose screenToken matches (an absent screenToken is
///   treated as belonging to the current screen): re-run the render fn.
///   Rerender → emit at the next revision; Done → emit exactly one Finish
///   frame and return Finished.
/// - Events with a mismatched token are ignored (no render, no emission).
/// - Stop ends the loop without a finish frame; source exhaustion returns
///   Closed. Write errors surface as Err after a stderr note.
///
/// Calls accompany the render/finish they ride on and are emitted first, with
/// unique session ids.
pub fn view_loop<I, R>(frames: &mut I, mut render: R, stdout: &mut impl Write) -> Result<ViewEnd, String>
where
    I: Iterator<Item = HostFrame>,
    R: FnMut(Option<&Value>) -> ViewOutcome,
{
    let mut token: Option<String> = None;
    let mut last_revision: u64 = 0; // 0 = nothing emitted yet; renders start at 1.
    let mut next_call_id: u64 = 0; // request-frame ids are session-unique, monotonic from 1.

    while let Some(frame) = frames.next() {
        match frame {
            HostFrame::Screen { token: t, .. } => {
                token = Some(t);
                match render(None) {
                    ViewOutcome::Rerender { ui, calls } => {
                        emit_calls(&mut *stdout, &mut next_call_id, calls)?;
                        last_revision += 1;
                        emit_render(stdout, last_revision - 1, last_revision, token.as_deref(), ui)?;
                    }
                    ViewOutcome::Done { finish_json, calls } => {
                        emit_calls(&mut *stdout, &mut next_call_id, calls)?;
                        return Ok(finish(&mut *stdout, finish_json)?)
                    }
                }
            }
            HostFrame::Event { input, screen_token, .. } => {
                let matches = match (&token, &screen_token) {
                    (Some(t), Some(st)) => t == st,
                    (Some(_), None) => true, // absent screenToken: current screen.
                    (None, _) => false,     // no screen yet: ignore.
                };
                if !matches {
                    continue;
                }
                match render(Some(&input)) {
                    ViewOutcome::Rerender { ui, calls } => {
                        emit_calls(&mut *stdout, &mut next_call_id, calls)?;
                        last_revision += 1;
                        emit_render(stdout, last_revision - 1, last_revision, token.as_deref(), ui)?;
                    }
                    ViewOutcome::Done { finish_json, calls } => {
                        emit_calls(&mut *stdout, &mut next_call_id, calls)?;
                        return Ok(finish(&mut *stdout, finish_json)?)
                    }
                }
            }
            HostFrame::Stop { reason } => {
                eprintln!("switchyard: stop ({reason})");
                return Ok(ViewEnd::Stopped);
            }
            HostFrame::Other { ty } => eprintln!("switchyard: ignoring frame of type {ty}"),
            // A stray Start inside a view: the run is already established, ignore.
            HostFrame::Start(_) => {}
        }
    }
    Ok(ViewEnd::Closed)
}

/// Emit exactly ONE finish frame and report the end. `finish_json`, when
/// present, is the frame's JSON verbatim; `None` emits `{"type":"finish"}`.
fn finish(stdout: &mut impl Write, finish_json: Option<Value>) -> Result<ViewEnd, String> {
    let frame = finish_json.unwrap_or_else(|| ExtFrame::Finish { hud: None }.to_json());
    write_frame(stdout, frame.to_string().as_bytes())
        .map_err(|e| format!("could not write finish frame: {e}"))?;
    Ok(ViewEnd::Finished)
}

fn preheat_named(ctx: &Ctx, start: &StartFrame) -> Result<String, String> {
    let model = start.arg("model").map(|m| m.trim().to_owned()).unwrap_or_default();
    if model.is_empty() {
        return Err("Type a model name".to_owned());
    }
    let num_ctx = match parse_context(start.arg("context").as_deref()) {
        Ok(None) => None,
        Ok(Some(n)) => Some(n.to_string()),
        Err(()) => return Err("Context: a number of tokens, like 65536 or 64k".to_owned()),
    };
    with_hud(api::wake(&ctx.client(), Some(&model), None, num_ctx.as_deref()))
}

/// Open Strata's monitor in a terminal once the host is up.
fn monitor_terminal<'a, L>(ctx: &Ctx<'a>, launch: L) -> Result<String, String>
where
    L: Fn(&Ctx<'a>) -> Result<String, String>,
{
    ensure_up(ctx)?;
    launch(ctx)
}

/// Wait until the AI PC reports up: wake it, then poll status until the limit.
/// The limit is checked BEFORE the first sleep, so wake_limit = 0 times out
/// immediately (tests use that).
fn ensure_up(ctx: &Ctx) -> Result<(), String> {
    let client = ctx.client();
    if api::get_status(&client)?.host_up {
        return Ok(());
    }
    api::wake(&client, None, Some("none"), None)?;
    let start = Instant::now();
    loop {
        if start.elapsed() >= ctx.wake_limit {
            return Err(format!("{} didn't wake within 3 min", api::host_name(client.cache_dir)));
        }
        std::thread::sleep(ctx.wake_poll);
        if api::get_status(&client)?.host_up {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{HttpResult, Transport};
    use crate::protocol::{action_id, HostFrame, StartFrame};
    use serde_json::{json, Value};
    use std::cell::RefCell;

    /// Mock transport: a queue of canned outcomes + a record of (method, url, bearer).
    struct Mock {
        queue: RefCell<Vec<Result<HttpResult, String>>>,
        calls: RefCell<Vec<(String, String, String)>>,
    }

    impl Mock {
        fn new(results: Vec<Result<HttpResult, String>>) -> Self {
            Mock { queue: RefCell::new(results), calls: RefCell::new(Vec::new()) }
        }
    }

    impl Transport for Mock {
        fn request(&self, method: &str, url: &str, bearer: &str) -> Result<HttpResult, String> {
            self.calls.borrow_mut().push((method.to_owned(), url.to_owned(), bearer.to_owned()));
            if self.queue.borrow_mut().is_empty() {
                panic!("mock transport: queue empty");
            }
            self.queue.borrow_mut().remove(0)
        }
    }

    fn res(status: u16, body: serde_json::Value) -> Result<HttpResult, String> {
        Ok(HttpResult { status, body: body.clone(), text: body.to_string() })
    }

    fn prefs(pc_ssh: Option<&str>) -> Prefs {
        Prefs {
            proxy_url: "http://h:11434".into(),
            api_key: "k".into(),
            pc_ssh: pc_ssh.map(str::to_owned),
            strata_cli: "~/.local/bin/strata".into(),
            terminal: None,
        }
    }

    fn ctx<'a>(p: &'a Prefs, t: &'a dyn Transport) -> Ctx<'a> {
        Ctx {
            prefs: p,
            data_folder: None,
            transport: t,
            wake_limit: Duration::ZERO,
            wake_poll: Duration::from_millis(1),
        }
    }

    fn start(command: &str, args: serde_json::Value) -> StartFrame {
        StartFrame { command: command.into(), arguments: args, preferences: json!(null), data_folder: None, reason: String::new(), menu_bar_last_success: None }
    }

    #[test]
    fn parse_context_pinned_cases() {
        assert_eq!(parse_context(Some("64k")), Ok(Some(65536)));
        assert_eq!(parse_context(Some("1.5k")), Ok(Some(1536)));
        assert_eq!(parse_context(Some("2.5k")), Ok(Some(2560)));
        assert_eq!(parse_context(Some("")), Ok(None));
        assert_eq!(parse_context(None), Ok(None));
        assert!(parse_context(Some("abc")).is_err());
        assert!(parse_context(Some("0")).is_err());
    }

    #[test]
    fn preheat_named_requires_a_model() {
        let p = prefs(None);
        let m = Mock::new(vec![]);
        let c = ctx(&p, &m);
        let s = start("preheat-named", json!({ "model": "   " }));
        let e = dispatch_with(&c, |_| panic!("launcher must not run"), &s).unwrap_err();
        assert_eq!(e, "Type a model name");
    }

    #[test]
    fn preheat_named_rejects_bad_context() {
        let p = prefs(None);
        let m = Mock::new(vec![]);
        let c = ctx(&p, &m);
        let s = start("preheat-named", json!({ "model": "m", "context": "abc" }));
        let e = dispatch_with(&c, |_| Ok("opened".into()), &s).unwrap_err();
        assert_eq!(e, "Context: a number of tokens, like 65536 or 64k");
    }

    #[test]
    fn dispatch_unknown_command_fails_without_panic() {
        let p = prefs(None);
        let m = Mock::new(vec![]);
        let c = ctx(&p, &m);
        let s = start("frobnicate", json!({}));
        let e = dispatch_with(&c, |_| Ok("opened".into()), &s).unwrap_err();
        assert_eq!(e, "Unknown command: frobnicate");
    }

    #[test]
    fn monitor_terminal_without_pc_ssh_is_pinned() {
        let p = prefs(None);
        let m = Mock::new(vec![res(200, json!({ "host_up": true }))]);
        let c = ctx(&p, &m);
        let s = start("monitor-terminal", json!({}));
        let e = dispatch_with(&c, default_launch, &s).unwrap_err();
        assert_eq!(e, "Set “SSH Login on the Host” in the extension's settings (e.g. you@192.168.1.50).");
    }

    #[test]
    fn monitor_terminal_wake_limit_zero_times_out_immediately() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "host_up": false })),
            res(200, json!({ "message": "waking" })),
        ]);
        let c = ctx(&p, &m); // wake_limit = 0 → checked before the first sleep
        let s = start("monitor-terminal", json!({}));
        let e = dispatch_with(&c, |_| Ok("opened".into()), &s).unwrap_err();
        assert_eq!(e, "AI PC didn't wake within 3 min");
    }

    #[test]
    fn monitor_terminal_host_up_calls_launcher() {
        let p = prefs(None);
        let m = Mock::new(vec![res(200, json!({ "host_up": true }))]);
        let c = ctx(&p, &m);
        let s = start("monitor-terminal", json!({}));
        let launched = RefCell::new(false);
        let r = dispatch_with(&c, |_| { *launched.borrow_mut() = true; Ok("opened".into()) }, &s).unwrap();
        assert_eq!(r, "opened");
        assert!(*launched.borrow());
    }

    // ---- Stage 3: view plumbing (zero-network) ----

    /// Parse the length-prefixed frames written by the loop back into JSON.
    fn frames_of(out: &[u8]) -> Vec<serde_json::Value> {
        let mut acc = Vec::new();
        let mut i = 0;
        while i < out.len() {
            let len = u32::from_le_bytes(out[i..i + 4].try_into().unwrap()) as usize;
            acc.push(serde_json::from_slice(&out[i + 4..i + 4 + len]).unwrap());
            i += 4 + len;
        }
        acc
    }

    #[test]
    fn is_view_command_pins_the_six() {
        for c in ["models", "status", "monitor", "basalt-monitor", "menu-bar", "basalt-stats"] {
            assert!(is_view_command(c), "{c} must be a view command");
            assert!(is_view_command(&format!("  {c}  ")), "{c} must trim");
        }
        for c in ["wake", "sleep", "eject", "refresh", "preheat-named", "monitor-terminal", ""] {
            assert!(!is_view_command(c), "{c} must NOT be a view command");
        }
    }

    #[test]
    fn view_stub_renders_the_empty_state_list() {
        let p = prefs(None);
        let m = Mock::new(vec![]); // queue must stay empty: the stub makes no calls
        let c = ctx(&p, &m);
        let s = start("not-a-real-view", json!({}));
        match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => assert_eq!(
                ui,
                json!({"ui": "list", "items": [{"title": "Not implemented yet"}]})
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stale_revision_is_dropped_and_writes_nothing() {
        let mut out: Vec<u8> = Vec::new();
        let ui = json!({"ui": "list"});
        // revision <= last → Err, nothing written.
        assert!(emit_render(&mut out, 3, 3, Some("T"), ui.clone()).is_err());
        assert!(emit_render(&mut out, 3, 2, Some("T"), ui.clone()).is_err());
        assert!(out.is_empty());
        // strictly-rising revision → written.
        emit_render(&mut out, 3, 4, Some("T"), ui).unwrap();
        assert_eq!(frames_of(&out), vec![json!({
            "type": "render", "revision": 4, "ui": {"ui": "list"}, "screenToken": "T"
        })]);
    }

    #[test]
    fn event_with_wrong_screen_token_is_ignored() {
        let mut out: Vec<u8> = Vec::new();
        let frames = vec![
            HostFrame::Screen { token: "A".into(), id: None },
            HostFrame::Event { revision: 2, input: json!({"id": "x"}), screen_token: Some("B".into()) },
        ];
        let mut calls = 0;
        let end = view_loop(&mut frames.into_iter(), |_| { calls += 1; ViewOutcome::Rerender { ui: json!({}), calls: vec![] } }, &mut out).unwrap();
        assert!(matches!(end, ViewEnd::Closed));
        assert_eq!(calls, 1); // only the initial render; the wrong-token event never renders
        let fs = frames_of(&out);
        assert_eq!(fs.len(), 1);
        assert_eq!(fs[0]["revision"], 1);
        assert_eq!(fs[0]["screenToken"], "A");
    }

    #[test]
    fn full_view_sequence_revisions_rise_then_exactly_one_finish() {
        let mut out: Vec<u8> = Vec::new();
        let frames = vec![
            HostFrame::Screen { token: "T".into(), id: Some("settings".into()) },
            HostFrame::Event { revision: 2, input: json!({"id": "act-1"}), screen_token: Some("T".into()) },
            HostFrame::Event { revision: 3, input: json!({"id": "act-2"}), screen_token: Some("T".into()) },
            HostFrame::Event { revision: 4, input: json!({"id": "quit"}), screen_token: Some("T".into()) },
        ];
        let inputs: RefCell<Vec<Option<serde_json::Value>>> = RefCell::new(Vec::new());
        let end = view_loop(
            &mut frames.into_iter(),
            |input| {
                inputs.borrow_mut().push(input.cloned());
                match action_id(input.unwrap_or(&Value::Null)).as_deref() {
                    Some("quit") => ViewOutcome::Done { finish_json: Some(json!({"type": "finish", "hud": "bye"})), calls: vec![] },
                    _ => ViewOutcome::Rerender { ui: json!({"ui": "list"}), calls: vec![] },
                }
            },
            &mut out,
        )
        .unwrap();
        assert!(matches!(end, ViewEnd::Finished));
        // render fn called once for the screen + once per event, in order.
        let seen = inputs.borrow();
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[0], None); // initial render has no event input
        assert_eq!(action_id(seen[1].as_ref().unwrap()).as_deref(), Some("act-1"));
        // exactly one finish frame, last; revisions strictly rise 1..3.
        let fs = frames_of(&out);
        assert_eq!(fs.len(), 4);
        for (i, f) in fs.iter().take(3).enumerate() {
            assert_eq!(f["type"], "render");
            assert_eq!(f["revision"], (i + 1) as u64);
            assert_eq!(f["screenToken"], "T");
        }
        assert_eq!(fs[3], json!({"type": "finish", "hud": "bye"}));
    }

    #[test]
    fn stop_inside_a_view_exits_without_finish() {
        let mut out: Vec<u8> = Vec::new();
        let frames = vec![
            HostFrame::Screen { token: "T".into(), id: None },
            HostFrame::Stop { reason: "time-limit".into() },
        ];
        let end = view_loop(&mut frames.into_iter(), |_| ViewOutcome::Rerender { ui: json!({}), calls: vec![] }, &mut out).unwrap();
        assert!(matches!(end, ViewEnd::Stopped));
        let fs = frames_of(&out);
        assert_eq!(fs.len(), 1); // just the initial render; no finish frame
        assert_eq!(fs[0]["type"], "render");
    }

    #[test]
    fn view_loop_emits_calls_before_the_render() {
        let mut out: Vec<u8> = Vec::new();
        let frames = vec![
            HostFrame::Screen { token: "T".into(), id: None },
            HostFrame::Event { revision: 2, input: json!({"id": "copy-x"}), screen_token: Some("T".into()) },
        ];
        let end = view_loop(
            &mut frames.into_iter(),
            |input| {
                if input.is_none() {
                    ViewOutcome::Rerender { ui: json!({"ui": "list"}), calls: vec![] }
                } else {
                    ViewOutcome::Rerender {
                        ui: json!({"ui": "list"}),
                        calls: vec![json!({"type": "copy", "text": "x"})],
                    }
                }
            },
            &mut out,
        )
        .unwrap();
        assert!(matches!(end, ViewEnd::Closed));
        let fs = frames_of(&out);
        assert_eq!(fs.len(), 3);
        assert_eq!(fs[0]["type"], "render");
        assert_eq!(fs[0]["revision"], 1);
        // The call rides its render: request frame FIRST, then the render.
        assert_eq!(fs[1], json!({"type": "request", "id": 1, "call": {"type": "copy", "text": "x"}}));
        assert_eq!(fs[2]["type"], "render");
        assert_eq!(fs[2]["revision"], 2);
    }

    #[test]
    fn view_loop_emits_calls_before_finish() {
        let mut out: Vec<u8> = Vec::new();
        let frames = vec![
            HostFrame::Screen { token: "T".into(), id: None },
            HostFrame::Event { revision: 2, input: json!({"id": "open-settings"}), screen_token: Some("T".into()) },
        ];
        let end = view_loop(
            &mut frames.into_iter(),
            |input| {
                if action_id(input.unwrap_or(&Value::Null)).as_deref() == Some("open-settings") {
                    ViewOutcome::Done {
                        finish_json: None,
                        calls: vec![json!({"type": "openSettings"})],
                    }
                } else {
                    ViewOutcome::Rerender { ui: json!({"ui": "list"}), calls: vec![] }
                }
            },
            &mut out,
        )
        .unwrap();
        assert!(matches!(end, ViewEnd::Finished));
        let fs = frames_of(&out);
        assert_eq!(fs.len(), 3);
        assert_eq!(fs[0]["type"], "render");
        assert_eq!(fs[0]["revision"], 1);
        assert_eq!(fs[1], json!({"type": "request", "id": 1, "call": {"type": "openSettings"}}));
        // finish_json None → the bare finish frame; no hud key.
        assert_eq!(fs[2], json!({"type": "finish"}));
    }

    // ---- Status view (sub-step B): zero-network render + side-effect pins ----

    /// A rich status payload touching every metadata row and the busy sleep warning.
    fn rich_status() -> serde_json::Value {
        json!({
            "host_up": true,
            "phase": "idle",
            "inflight": 2,
            "ollama_up": true,
            "ollama_loaded": ["qwen"],
            "strata_up": true,
            "strata_loaded": "big",
            "basalt_up": true,
            "basalt_loaded": ["b1", "b2"],
            "basalt_loading_model": "b3",
            "ready_models": ["big"],
            "message": "All good\nline two",
            "last_error": "boom happened"
        })
    }

    #[test]
    fn status_view_renders_the_pinned_detail() {
        let p = prefs(None);
        let m = Mock::new(vec![res(200, rich_status())]);
        let c = ctx(&p, &m);
        let s = start("status", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        assert_eq!(ui["type"], "detail");
        // Nine stable action ids, in the pinned order.
        let ids: Vec<&str> = ui["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["refresh", "monitor", "basalt-monitor", "preheat-strata", "preheat-basalt",
             "eject-all", "sleep", "refresh-lists", "open-settings"]
        );
        // The busy sleep warning rides in the title; destructive role.
        let sleep = &ui["actions"][6];
        assert!(
            sleep["title"].as_str().unwrap().contains("2 answer(s) are still running and will be cut off."),
            "{sleep}"
        );
        assert_eq!(sleep["role"], "destructive");
        // Metadata rows: basalt loading wins over the loaded list.
        let meta = ui["metadata"].as_array().unwrap();
        let basalt = meta.iter().find(|r| r["label"] == "Basalt").unwrap();
        assert_eq!(basalt["value"], "Loading b3");
        // Markdown: head lines joined; last_error appended as a code block.
        let md = ui["markdown"].as_str().unwrap();
        assert!(md.contains("## All good\n\nline two"), "{md}");
        assert!(md.contains("**⚠️ Last error**\n\n```\nboom happened\n```"), "{md}");
        // Exactly one network call: the re-fetch. No side effect for a plain render.
        assert_eq!(m.calls.borrow().len(), 1);
    }

    #[test]
    fn status_view_wake_posts_then_refetches() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "message": "waking" })),
            res(200, json!({ "host_up": true })),
        ]);
        let c = ctx(&p, &m);
        let s = start("status", json!({}));
        let input = json!({ "id": "wake" });
        assert!(matches!(view_dispatch(&c, &s, Some(&input)), ViewOutcome::Rerender { .. }));
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=none".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ]
        );
    }

    #[test]
    fn status_view_eject_all_ejects_then_refetches() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "ollama_loaded": ["m1"], "strata_loaded": "" })),
            res(200, json!({ "message": "m1 ejected." })),
            res(200, json!({ "host_up": true })),
        ]);
        let c = ctx(&p, &m);
        let s = start("status", json!({}));
        let input = json!({ "id": "eject-all" });
        assert!(matches!(view_dispatch(&c, &s, Some(&input)), ViewOutcome::Rerender { .. }));
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/eject?backend=ollama".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ]
        );
    }

    #[test]
    fn status_view_renders_the_error_page_when_status_fails() {
        let p = prefs(None);
        let m = Mock::new(vec![Err("boom".into())]);
        let c = ctx(&p, &m);
        let s = start("status", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap();
        assert!(md.contains("## Can't read the proxy"), "{md}");
        assert!(md.contains("Can't reach the proxy at http://h:11434: boom"), "{md}");
        assert_eq!(m.calls.borrow().len(), 1);
    }

    #[test]
    fn eject_all_covers_three_backends_in_order() {
        // (A) all parts ok: backend-scoped ejects strata -> basalt -> ollama with
        // the model param OMITTED; names come from the STARTING status (strata
        // first, then ALL basalt, then ALL ollama); the tail rides the LAST reply.
        let p = prefs(None);
        let fixture = json!({
            "host_up": true,
            "strata_loaded": "s1",
            "basalt_loaded": ["b1", "b2"],
            "ollama_loaded": ["o1"],
            "message": "All good"
        });
        let m = Mock::new(vec![
            res(200, fixture.clone()),
            res(200, json!({ "ok": true, "message": "s1 ejected." })),
            res(200, json!({ "ok": true, "message": "b1, b2 ejected." })),
            res(200, json!({ "ok": true, "message": "o1 ejected. The PC sleeps in 10 minutes." })),
        ]);
        let c = ctx(&p, &m);
        let reply = api::eject_all(&c.client()).unwrap();
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/eject?backend=strata".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/eject?backend=basalt".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/eject?backend=ollama".to_owned(), "k".to_owned()),
            ],
            "{:?}",
            m.calls.borrow()
        );
        assert!(reply.ok, "{reply:?}");
        assert_eq!(reply.message, "⏏️ s1, b1, b2, o1 ejected. The PC sleeps in 10 minutes.", "{reply:?}");

        // (B) partial failure: the basalt part replies ok:false -> its names drop
        // out of the list, ok = all parts ok; the tail still rides the last reply.
        let m = Mock::new(vec![
            res(200, fixture),
            res(200, json!({ "ok": true, "message": "s1 ejected." })),
            res(200, json!({ "ok": false, "message": "basalt is down" })),
            res(200, json!({ "ok": true, "message": "o1 ejected. The PC sleeps in 10 minutes." })),
        ]);
        let c = ctx(&p, &m);
        let reply = api::eject_all(&c.client()).unwrap();
        assert!(!reply.ok, "{reply:?}");
        assert_eq!(reply.message, "⏏️ s1, o1 ejected. The PC sleeps in 10 minutes.", "{reply:?}");
    }

    #[test]
    fn status_actions_visibility_gated_is_pinned() {
        let pairs = |s: &api::Status| -> Vec<(String, String)> {
            status_actions("pc", s)
                .into_iter()
                .map(|a| {
                    let v = a.build();
                    (v["id"].as_str().unwrap().to_owned(), v["title"].as_str().unwrap().to_owned())
                })
                .collect()
        };
        // (a) host up, nothing loaded: no wake, no eject-all; sleep present.
        let s = api::Status::from_value(&json!({ "host_up": true }));
        let ids: Vec<String> = pairs(&s).into_iter().map(|(i, _)| i).collect();
        assert_eq!(
            ids,
            vec!["refresh", "monitor", "basalt-monitor", "preheat-strata", "preheat-basalt",
                 "sleep", "refresh-lists", "open-settings"],
            "{ids:?}"
        );
        assert!(pairs(&s).iter().any(|(i, t)| i == "sleep" && t == "Sleep pc"), "{:?}", pairs(&s));
        // (b) host down, nothing loaded: wake rides right after preheat-basalt;
        // sleep and eject-all absent.
        let s = api::Status::from_value(&json!({ "host_up": false }));
        let ids: Vec<String> = pairs(&s).into_iter().map(|(i, _)| i).collect();
        assert_eq!(
            ids,
            vec!["refresh", "monitor", "basalt-monitor", "preheat-strata", "preheat-basalt",
                 "wake", "refresh-lists", "open-settings"],
            "{ids:?}"
        );
        assert!(pairs(&s).iter().any(|(i, t)| i == "wake" && t == "Wake pc"), "{:?}", pairs(&s));
        // (c) host up with ollama loaded: eject-all present, wake absent, sleep
        // present.
        let s = api::Status::from_value(&json!({ "host_up": true, "ollama_loaded": ["o1"] }));
        let ids: Vec<String> = pairs(&s).into_iter().map(|(i, _)| i).collect();
        assert_eq!(
            ids,
            vec!["refresh", "monitor", "basalt-monitor", "preheat-strata", "preheat-basalt",
                 "eject-all", "sleep", "refresh-lists", "open-settings"],
            "{ids:?}"
        );
        // open-settings is LAST in all three variants.
        for s in [
            api::Status::from_value(&json!({ "host_up": true })),
            api::Status::from_value(&json!({ "host_up": false })),
            api::Status::from_value(&json!({ "host_up": true, "ollama_loaded": ["o1"] })),
        ] {
            let pairs = pairs(&s);
            assert_eq!(pairs.last().map(|(i, _)| i.as_str()), Some("open-settings"), "{pairs:?}");
        }
    }

    #[test]
    fn status_markdown_warning_first_no_heading_no_panic() {
        // A message whose FIRST line starts with "⚠️" leaves the head empty:
        // no heading (the TS port would render "## undefined" and head[0] would
        // panic), no panic; the last_error code block still rides below.
        let s = api::Status::from_value(&json!({ "message": "⚠️ the proxy hiccuped\nmore body" }));
        let md = status_markdown(&s);
        assert!(!md.contains("##"), "{md}");
        let s = api::Status::from_value(&json!({
            "message": "⚠️ the proxy hiccuped",
            "last_error": "disk full"
        }));
        let md = status_markdown(&s);
        assert!(!md.contains("##"), "{md}");
        assert!(md.contains("**⚠️ Last error**\n\n```\ndisk full\n```"), "{md}");
        // Control: a normal message keeps the "## {first line}" heading.
        let s = api::Status::from_value(&json!({ "message": "All good\nline two" }));
        let md = status_markdown(&s);
        assert!(md.contains("## All good\n\nline two"), "{md}");
    }

    #[test]
    fn status_view_open_settings_done_no_http() {
        // A FRESH EMPTY mock: any HTTP attempt panics the Mock, proving the
        // open-settings arm does no side effect and no re-fetch.
        let p = prefs(None);
        let m = Mock::new(vec![]);
        let c = ctx(&p, &m);
        let s = start("status", json!({}));
        let input = json!({ "id": "open-settings" });
        match status_view(&c, &s, Some(&input)) {
            ViewOutcome::Done { finish_json, calls } => {
                assert_eq!(finish_json, None);
                assert_eq!(calls, vec![json!({ "type": "openSettings" })], "{calls:?}");
            }
            other => panic!("{other:?}"),
        }
        assert!(m.calls.borrow().is_empty(), "{:?}", m.calls.borrow());
    }

    #[test]
    fn models_view_renders_sections_tags_and_the_switchyard_section() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({
                "strata": ["Big-128K"],
                "basalt": [],
                "ollama": ["llama3"],
                "names": {"Big-128K": "Big 128K"},
            })),
            res(200, json!({ "ready_models": ["Big-128K"], "message": "All good" })),
        ]);
        let c = ctx(&p, &m);
        let s = start("models", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        // Strata + Ollama render (Basalt empty → hidden); Switchyard is last.
        let titles: Vec<&str> = ui["sections"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|sec| sec["title"].as_str())
            .collect();
        assert_eq!(titles, vec!["Strata", "Ollama", "Switchyard"]);
        let ids = |item: &Value| -> Vec<String> {
            item["actions"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|a| a["id"].as_str().map(str::to_owned))
                .collect()
        };
        let strata_item = &ui["sections"][0]["items"][0];
        assert_eq!(strata_item["id"], "strata:Big-128K");
        assert_eq!(strata_item["title"], "Big 128K");
        assert_eq!(strata_item["subtitle"], "Big-128K");
        assert_eq!(
            strata_item["accessories"][0],
            json!({"type": "tag", "text": "Loaded", "color": "green"})
        );
        // ready (ready_models) → Eject present; no context submenu off-strata.
        // Copy Model ID rides on every item (after Eject), per models.tsx.
        assert_eq!(
            ids(strata_item),
            vec![
                "preheat:any:Big-128K",
                "preheat-and-wait:any:Big-128K",
                "eject:strata:Big-128K",
                "copy-model:strata:Big-128K"
            ]
        );
        let ollama_item = &ui["sections"][1]["items"][0];
        assert_eq!(ollama_item["title"], "llama3");
        assert!(ollama_item.get("accessories").is_none()); // idle → no tag
        // idle → no Eject; the context submenu stands in for it.
        assert_eq!(
            ids(ollama_item),
            vec![
                "preheat:any:llama3",
                "preheat-and-wait:any:llama3",
                "preheat-context:any:llama3",
                "copy-model:ollama:llama3"
            ]
        );
        assert_eq!(ui["searchPlaceholder"], "Search models");
        assert_eq!(ui["filter"]["groups"][0]["options"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn models_view_preheat_runs_the_side_effect_first_then_refetches() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "message": "waking" })),   // POST /proxy/wake
            res(200, json!({ "ollama": ["llama3"] })),  // GET  /proxy/models
            res(200, json!({ "message": "ok" })),       // GET  /proxy/status
        ]);
        let c = ctx(&p, &m);
        let input = json!({ "id": "preheat:ollama:llama3" });
        let s = start("models", json!({}));
        assert!(matches!(
            view_dispatch(&c, &s, Some(&input)),
            ViewOutcome::Rerender { .. }
        ));
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?model=llama3&backend=ollama".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ]
        );
    }

    #[test]
    fn models_view_renders_the_error_page_when_models_fail() {
        let p = prefs(None);
        let m = Mock::new(vec![Err("boom".into())]);
        let c = ctx(&p, &m);
        let s = start("models", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        assert_eq!(ui["type"], "list");
        assert_eq!(ui["sections"][0]["title"], "Can't read the proxy");
        assert!(ui["sections"][0]["subtitle"].as_str().unwrap().contains("boom"));
        assert_eq!(ui["sections"][0]["items"][0]["actions"][0]["id"], "refresh");
        // Full vector: retry first, then the settings handoff (models.tsx :68).
        let action_ids: Vec<String> = ui["sections"][0]["items"][0]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(action_ids, vec!["refresh", "open-settings"]);
        // Short-circuit: status is never fetched when the lists fail.
        assert_eq!(m.calls.borrow().len(), 1);
    }

    #[test]
    fn copy_model_id_emits_the_pinned_call() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "ollama": ["llama3"] })),  // GET  /proxy/models
            res(200, json!({ "message": "ok" })),       // GET  /proxy/status
        ]);
        let c = ctx(&p, &m);
        let s = start("models", json!({}));
        // models.tsx: Action.CopyToClipboard content={id} — the raw id, no toast.
        // The list stays open after copy → Rerender with the copy call attached.
        let input = json!({ "id": "copy-model:ollama:llama3" });
        let calls = match view_dispatch(&c, &s, Some(&input)) {
            ViewOutcome::Rerender { calls, .. } => calls,
            other => panic!("{other:?}"),
        };
        assert_eq!(calls, vec![json!({ "type": "copy", "text": "llama3" })]);
    }

    #[test]
    fn open_extension_settings_emits_the_call() {
        let p = prefs(None);
        let m = Mock::new(vec![]); // early Done: no side effect, no fetch at all
        let c = ctx(&p, &m);
        let s = start("models", json!({}));
        // models.tsx: openExtensionPreferences, no toast — handoff closes the list.
        let input = json!({ "id": "open-settings" });
        match view_dispatch(&c, &s, Some(&input)) {
            ViewOutcome::Done { finish_json, calls } => {
                assert_eq!(finish_json, None);
                assert_eq!(calls, vec![json!({ "type": "openSettings" })]);
            }
            other => panic!("{other:?}"),
        }
    }

    // ---- monitor view (port of monitor.tsx) ----

    #[test]
    fn monitor_view_notes_sleep_and_waking_host_states() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "host_up": false, "phase": "asleep" })),
            res(200, json!({ "host_up": false, "phase": "waking" })),
        ]);
        let c = ctx(&p, &m);
        let s = start("monitor", json!({}));
        let first = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, calls } => {
                assert!(calls.is_empty(), "no side effect for a plain render: {calls:?}");
                ui["markdown"].as_str().unwrap().to_owned()
            }
            other => panic!("{other:?}"),
        };
        assert!(first.contains("💤 AI PC is asleep."), "{first}");
        let second = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui["markdown"].as_str().unwrap().to_owned(),
            other => panic!("{other:?}"),
        };
        assert!(second.contains("⏰ AI PC is waking up…"), "{second}");
        assert_eq!(m.calls.borrow().len(), 2); // one status fetch per render, no SSH
    }

    #[test]
    fn monitor_view_notes_strata_down_without_touching_ssh() {
        let p = prefs(None); // pc_ssh unset: a snapshot attempt would fail fast and show
        let m = Mock::new(vec![res(200, json!({ "host_up": true, "strata_up": false }))]);
        let c = ctx(&p, &m);
        let s = start("monitor", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap();
        assert!(md.contains("Strata isn't running."), "{md}");
        assert!(!md.contains("Couldn't read"), "snapshot must not be attempted: {md}");
        // strata down → Preheat visible; host up → Wake hidden.
        let ids: Vec<&str> =
            ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "open-terminal", "preheat-strata", "open-settings"]);
    }

    #[test]
    fn monitor_view_pins_fenced_screen_and_the_action_set() {
        assert_eq!(crate::monitor_view::fenced_screen("hello"), "```\nhello\n```");
        let p = prefs(None);
        let m = Mock::new(vec![res(200, json!({ "host_up": false, "phase": "asleep" }))]);
        let c = ctx(&p, &m);
        let s = start("monitor", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        assert_eq!(ui["type"], "detail");
        let acts = ui["actions"].as_array().unwrap();
        // Host down: the full TSX set in order, with the pinned shortcuts.
        let ids: Vec<&str> = acts.iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "open-terminal", "preheat-strata", "wake", "open-settings"]);
        assert_eq!(acts[0]["title"], "Refresh");
        assert_eq!(acts[0]["shortcut"], json!({ "key": "r", "modifiers": ["command"] }));
        assert_eq!(acts[3]["title"], "Wake AI PC");
        assert_eq!(acts[3]["shortcut"], json!({ "key": "w", "modifiers": ["command"] }));
    }

    #[test]
    fn monitor_view_wake_runs_side_effect_first_then_refetches() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "message": "waking" })),
            res(200, json!({ "host_up": true })),
        ]);
        let c = ctx(&p, &m);
        let s = start("monitor", json!({}));
        let input = json!({ "id": "wake" });
        let ui = match view_dispatch(&c, &s, Some(&input)) {
            ViewOutcome::Rerender { ui, calls } => {
                assert_eq!(calls, vec![json!({ "type": "hud", "text": "Waking…" })]);
                ui
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=none".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ]
        );
        // Host up after the re-fetch: the Wake action is gone.
        let ids: Vec<&str> =
            ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert!(!ids.contains(&"wake"), "{ids:?}");
    }

    #[test]
    fn monitor_view_preheat_strata_posts_the_strata_backend_and_toasts() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "message": "waking" })),
            res(200, json!({ "host_up": true, "strata_up": false })),
        ]);
        let c = ctx(&p, &m);
        let s = start("monitor", json!({}));
        let input = json!({ "id": "preheat-strata" });
        match view_dispatch(&c, &s, Some(&input)) {
            ViewOutcome::Rerender { calls, .. } => {
                assert_eq!(calls, vec![json!({ "type": "hud", "text": "Preheating Strata…" })]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=strata".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ]
        );
    }

    #[test]
    fn monitor_view_renders_the_error_page_when_status_fails() {
        let p = prefs(None);
        let m = Mock::new(vec![Err("boom".into())]);
        let c = ctx(&p, &m);
        let s = start("monitor", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap();
        // The view shows the api error verbatim; get_status wraps transport
        // failures as "Can't reach the proxy at {url}: {err}".
        assert!(md.starts_with("## Can't read the proxy\n\nCan't reach the proxy at http://h:11434: boom"), "{md}");
        // No status: TSX keeps Preheat (!s?.strata_up is true), hides Wake (s && guard).
        let ids: Vec<&str> =
            ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "open-terminal", "preheat-strata", "open-settings"]);
    }

    // ---- basalt-monitor view (port of basalt-monitor.tsx) ----

    #[test]
    fn basalt_monitor_notes_basalt_down() {
        let p = prefs(None);
        let m = Mock::new(vec![res(200, json!({ "host_up": true, "basalt_up": false }))]);
        let c = ctx(&p, &m);
        let s = start("basalt-monitor", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, calls } => {
                assert!(calls.is_empty(), "no side effect for a plain render: {calls:?}");
                ui
            }
            other => panic!("{other:?}"),
        };
        // The note (basalt-monitor.tsx :42) as page markdown: first line is the
        // ## heading, the rest follows (:60 composition).
        let md = ui["markdown"].as_str().unwrap();
        assert_eq!(md, "## Basalt isn't running.\n\nPreheat it (⌘⇧P) to start it.", "{md}");
        // Basalt down → no metrics fetch: exactly one request (the status).
        assert_eq!(m.calls.borrow().len(), 1);
        // Preheat Basalt visible (!basalt_up); Wake hidden (host up).
        let ids: Vec<&str> =
            ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "preheat-basalt", "open-settings"], "{ids:?}");
    }

    #[test]
    fn basalt_monitor_pins_the_summary_lines() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "host_up": true, "basalt_up": true, "basalt_loaded": ["qwen4"] })),
            // tests/mock_pc.py's Basalt /metrics fixture, wrapped as the proxy
            // passthrough ({metrics, message}).
            res(200, json!({
                "metrics": {
                    "live": { "tok_s": 41.2, "generated": 123 },
                    "loaded_models": ["qwen4"],
                    "queue_limits": { "waiting": 0 },
                },
                "message": "ok",
            })),
        ]);
        let c = ctx(&p, &m);
        let s = start("basalt-monitor", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap();
        assert!(md.starts_with("# Basalt\n\n"), "{md}");
        // Exact line composition, in TSX order, joined with blank lines.
        assert!(
            md.contains("**Loaded:** qwen4\n\n**Decode:** 41.2 tok/s\n\n**Generated:** 123"),
            "{md}"
        );
        // The fixture HAS queue_limits but NO swap key: Swap is skipped (the
        // obj() guard), Queue limits prints the object's JSON verbatim.
        assert!(!md.contains("**Swap:**"), "{md}");
        assert!(md.contains("**Queue limits:** {\"waiting\":0}"), "{md}");
        // Raw metrics ride fenced as ```json.
        assert!(md.contains("\n```json\n"), "{md}");
        // Basalt up with models loaded: no Preheat Basalt, no Wake (host up).
        let ids: Vec<&str> =
            ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "open-settings"], "{ids:?}");
    }

    #[test]
    fn basalt_monitor_preheat_visibility_and_side_effect_first() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "message": "waking" })), // POST /proxy/wake?backend=basalt
            res(200, json!({ "host_up": true, "basalt_up": true, "basalt_loaded": [] })),
            res(200, json!({ "metrics": {}, "message": "ok" })),
        ]);
        let c = ctx(&p, &m);
        let s = start("basalt-monitor", json!({}));
        let input = json!({ "id": "preheat-basalt" });
        let ui = match view_dispatch(&c, &s, None.or(Some(&input))) {
            ViewOutcome::Rerender { ui, calls } => {
                // The TS toast text verbatim (basalt-monitor.tsx :76).
                assert_eq!(calls, vec![json!({ "type": "hud", "text": "Preheating Basalt…" })]);
                ui
            }
            other => panic!("{other:?}"),
        };
        // Side effect FIRST (wake the basalt backend), THEN the status re-fetch
        // (and the metrics fetch the fresh status triggers).
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=basalt".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/basalt-metrics".to_owned(), "k".to_owned()),
            ]
        );
        // basalt up but NOTHING loaded → Preheat Basalt STILL visible
        // (!(s.basalt_loaded && s.basalt_loaded.length)).
        let ids: Vec<&str> =
            ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert!(ids.contains(&"preheat-basalt"), "{ids:?}");
        assert!(!ids.contains(&"wake"), "{ids:?}"); // host up: no Wake
    }

    #[test]
    fn basalt_monitor_number_law_whole_and_fractional() {
        let p = prefs(None);
        let m = Mock::new(vec![
            res(200, json!({ "host_up": true, "basalt_up": true, "basalt_loaded": ["qwen4"] })),
            res(200, json!({ "metrics": { "live": { "tok_s": 20.0, "generated": 7 } }, "message": "ok" })),
            res(200, json!({ "host_up": true, "basalt_up": true, "basalt_loaded": ["qwen4"] })),
            res(200, json!({ "metrics": { "live": { "tok_s": 41.249 } }, "message": "ok" })),
        ]);
        let c = ctx(&p, &m);
        let s = start("basalt-monitor", json!({}));
        let first = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui["markdown"].as_str().unwrap().to_owned(),
            other => panic!("{other:?}"),
        };
        // Whole numbers print WITHOUT ".0" (TS String(Math.round(v*10)/10)).
        assert!(first.contains("**Decode:** 20 tok/s"), "{first}");
        assert!(first.contains("**Generated:** 7"), "{first}");
        let second = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui["markdown"].as_str().unwrap().to_owned(),
            other => panic!("{other:?}"),
        };
        // Fractional: rounds to 1 decimal (41.249 → 41.2).
        assert!(second.contains("**Decode:** 41.2 tok/s"), "{second}");
    }

    // ---- menu-bar view (port of menu-bar.tsx) ----

    /// Recursive harvest of every string value under any of `keys`, at any
    /// depth: the MenuBar build shape is read black-box, so assertions match
    /// on exact strings wherever the shape parks them.
    fn strings_under(v: &Value, keys: &[&str], out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, val) in map {
                    if keys.contains(&k.as_str()) {
                        if let Some(s) = val.as_str() {
                            out.push(s.to_owned());
                        }
                    }
                    strings_under(val, keys, out);
                }
            }
            Value::Array(arr) => {
                for val in arr {
                    strings_under(val, keys, out);
                }
            }
            _ => {}
        }
    }

    fn ids_of(ui: &Value) -> Vec<String> {
        let mut out = Vec::new();
        strings_under(ui, &["id"], &mut out);
        out
    }

    fn texts_of(ui: &Value) -> Vec<String> {
        let mut out = Vec::new();
        strings_under(ui, &["label", "text", "title", "name", "subtitle"], &mut out);
        out
    }

    /// The bar-level title: None when the key is absent OR null.
    fn bar_title(ui: &Value) -> Option<&str> {
        ui.get("title").and_then(|v| v.as_str())
    }

    /// Dispatch one menu-bar render: `id: None` is the plain render, Some fires
    /// the action. Returns the UI plus the outcome's fire-and-forget calls.
    fn rerender(c: &Ctx, s: &StartFrame, id: Option<&str>) -> (Value, Vec<Value>) {
        let outcome = match id {
            Some(i) => view_dispatch(c, s, Some(&json!({ "id": i }))),
            None => view_dispatch(c, s, None),
        };
        match outcome {
            ViewOutcome::Rerender { ui, calls } => (ui, calls),
            other => panic!("menu-bar dispatch returned {other:?}"),
        }
    }

    #[test]
    fn menu_bar_hud_law_pins_type_and_first_line() {
        let m = Mock::new(vec![
            res(200, json!({"message": "First line  \nSecond line"})),
            res(200, json!({"host_up": true})),
            res(200, json!({})),
            res(200, json!({"ok": false, "message": "nope\nmore"})),
            res(200, json!({"host_up": true})),
            res(200, json!({})),
            res(200, json!({"host_up": true})),
            res(200, json!({})),
        ]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));

        let (ui, calls) = rerender(&c, &s, Some("wake"));
        assert_eq!(calls, vec![json!({"type": "hud", "text": "First line  "})], "{ui:?}");

        let (ui, calls) = rerender(&c, &s, Some("preheat-strata"));
        assert_eq!(calls, vec![json!({"type": "hud", "text": "❌ nope"})], "{ui:?}");

        let pc_ssh = "Set “SSH Login on the Host” in the extension's settings (e.g. you@192.168.1.50).";
        let (ui, calls) = rerender(&c, &s, Some("monitor-terminal"));
        assert_eq!(calls, vec![json!({"type": "hud", "text": format!("❌ {pc_ssh}")})], "{ui:?}");

        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=none".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=strata".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
            ]
        );
    }

    #[test]
    fn menu_bar_wake_id_scheme_and_urls() {
        let models = json!({"strata": ["dual", "only-s"], "basalt": ["dual"], "ollama": [], "names": {"only-s": "Only S"}});
        let m = Mock::new(vec![
            res(200, json!({"host_up": true})),
            res(200, models.clone()),
            res(200, json!({"message": "waking"})),
            res(200, json!({"host_up": true})),
            res(200, models.clone()),
            res(200, json!({"message": "waking"})),
            res(200, json!({"host_up": true})),
            res(200, models),
        ]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));

        let (ui, calls) = rerender(&c, &s, None);
        assert!(calls.is_empty(), "{ui:?}");
        let ids = ids_of(&ui);
        // Dual-list model: the rendered section's backend rides the id (TS
        // law) — one id per section. Single-list model: no backend.
        assert!(ids.contains(&"preheat-model:strata:dual".to_owned()), "{ids:?} {ui:?}");
        assert!(ids.contains(&"preheat-model:basalt:dual".to_owned()), "{ids:?} {ui:?}");
        assert!(ids.contains(&"preheat-model-any:only-s".to_owned()), "{ids:?} {ui:?}");
        assert!(!ids.iter().any(|i| i.starts_with("preheat-model:ollama:")), "{ids:?} {ui:?}");
        assert!(texts_of(&ui).contains(&"Only S".to_owned()), "{ui:?}");
        assert!(
            texts_of(&ui).iter().all(|t| !t.contains('●') && !t.contains('◐') && !t.contains('○')),
            "{ui:?}"
        );

        let (_, calls) = rerender(&c, &s, Some("preheat-model-any:only-s"));
        assert_eq!(calls, vec![json!({"type": "hud", "text": "waking"})], "{calls:?}");
        let (_, calls) = rerender(&c, &s, Some("preheat-model:strata:dual"));
        assert_eq!(calls, vec![json!({"type": "hud", "text": "waking"})], "{calls:?}");

        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?model=only-s".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?model=dual&backend=strata".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
            ]
        );
    }

    #[test]
    fn menu_bar_title_law() {
        // error: warning-sign title, wrapped error + settings button, one call only.
        let m = Mock::new(vec![Err("boom".into())]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert_eq!(bar_title(&ui), Some("\u{26a0}\u{fe0f}"), "{ui:?}");
        let texts = texts_of(&ui);
        assert!(texts.iter().any(|t| t == "Can't reach the proxy at http://h:11434: boom"), "{ui:?}");
        assert!(texts.iter().any(|t| t == "Open Extension Settings…"), "{ui:?}");
        assert!(ids_of(&ui).contains(&"open-settings".to_owned()), "{ui:?}");
        assert_eq!(
            *m.calls.borrow(),
            vec![("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned())],
            "{ui:?}"
        );

        // error longer than 80 chars: verbatim first 80 chars, NO ellipsis.
        let m = Mock::new(vec![Err("x".repeat(100))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        let expect = format!("{}{}", "Can't reach the proxy at http://h:11434: ", "x".repeat(39));
        assert!(texts_of(&ui).iter().any(|t| *t == expect), "{ui:?}");

        // loading: headline names the model.
        let m = Mock::new(vec![res(200, json!({"host_up": true, "strata_loading_model": "qwen4"})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert_eq!(bar_title(&ui), Some("Loading qwen4"), "{ui:?}");

        // waking: host down mid-wake offers the wake item.
        let m = Mock::new(vec![res(200, json!({"host_up": false, "phase": "waking"})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert_eq!(bar_title(&ui), Some("Waking…"), "{ui:?}");
        assert!(texts_of(&ui).iter().any(|t| t == "Wake AI PC"), "{ui:?}");

        // sleeping/idle-down: no bar title.
        let m = Mock::new(vec![res(200, json!({"host_up": false})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert_eq!(bar_title(&ui), None, "{ui:?}");
    }

    #[test]
    fn menu_bar_folded_titles_and_human_secs() {
        // keep_awake true → the resume item, exact title + id; sleep has no suffix.
        let m = Mock::new(vec![res(200, json!({"host_up": true, "keep_awake": true})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert!(ids_of(&ui).contains(&"keep-awake-off".to_owned()), "{ui:?}");
        assert!(
            texts_of(&ui).contains(&"Resume sleep countdown — the PC stays awake until you sleep it".to_owned()),
            "{ui:?}"
        );
        assert!(texts_of(&ui).contains(&"Sleep AI PC".to_owned()), "{ui:?}");

        // keep_awake false + sleepIn → cancel item; 45 s → "45 s".
        let m = Mock::new(vec![res(200, json!({"host_up": true, "keep_awake": false, "suspend_in_secs": 45})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert!(ids_of(&ui).contains(&"keep-awake-on".to_owned()), "{ui:?}");
        assert!(texts_of(&ui).contains(&"Cancel sleep countdown".to_owned()), "{ui:?}");
        assert!(
            texts_of(&ui).contains(&"Sleep AI PC (sleeps in 45 s anyway)".to_owned()),
            "{ui:?}"
        );

        // 180 s → ceil minutes.
        let m = Mock::new(vec![res(200, json!({"host_up": true, "suspend_in_secs": 180})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert!(
            texts_of(&ui).contains(&"Sleep AI PC (sleeps in 3 min anyway)".to_owned()),
            "{ui:?}"
        );

        // eject_suspend_in_secs wins over suspend_in_secs; 7500 s → "2 h 5 min".
        let m = Mock::new(vec![res(200, json!({
            "host_up": true,
            "eject_suspend_in_secs": 7500,
            "suspend_in_secs": 45
        })), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert!(
            texts_of(&ui).contains(&"Sleep AI PC (sleeps in 2 h 5 min anyway)".to_owned()),
            "{ui:?}"
        );

        // last_error: first line only; short(70): >70 chars → first 69 + "…".
        let err75 = format!("{}\nTAIL", "e".repeat(75));
        let m = Mock::new(vec![res(200, json!({"host_up": true, "last_error": err75})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        let expect = format!("Last error: {}…", "e".repeat(69));
        assert!(texts_of(&ui).contains(&expect), "{ui:?}");

        // short is verbatim at ≤70 chars.
        let m = Mock::new(vec![res(200, json!({"host_up": true, "last_error": "disk full\nTAIL"})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        assert!(texts_of(&ui).contains(&"Last error: disk full".to_owned()), "{ui:?}");

        // host down: no sleep / keep-awake items at all.
        let m = Mock::new(vec![res(200, json!({"host_up": false, "keep_awake": true, "suspend_in_secs": 45})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        let ids = ids_of(&ui);
        assert!(!ids.contains(&"sleep".to_owned()), "{ui:?}");
        assert!(!ids.contains(&"keep-awake-on".to_owned()), "{ui:?}");
        assert!(!ids.contains(&"keep-awake-off".to_owned()), "{ui:?}");
        assert!(texts_of(&ui).iter().all(|t| !t.contains("(sleeps in")), "{ui:?}");
    }

    #[test]
    fn menu_bar_status_lines_and_eject_all() {
        // Switchyard section = message lines BEFORE the first ⚠️ line (exclusive).
        let msg = "first line\nsecond line\n\u{26a0}\u{fe0f} warn line\nfourth";
        let m = Mock::new(vec![res(200, json!({"host_up": true, "message": msg, "strata_loaded": "dual"})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        let texts = texts_of(&ui);
        assert!(texts.contains(&"first line".to_owned()), "{ui:?}");
        assert!(texts.contains(&"second line".to_owned()), "{ui:?}");
        assert!(!texts.contains(&"\u{26a0}\u{fe0f} warn line".to_owned()), "{ui:?}");
        assert!(!texts.contains(&"fourth".to_owned()), "{ui:?}");
        assert_eq!(bar_title(&ui), Some("dual"), "{ui:?}");
        assert!(ids_of(&ui).contains(&"eject-all".to_owned()), "{ui:?}");
        assert!(texts.contains(&"Eject All Models".to_owned()), "{ui:?}");

        // No ⚠️ line → every line shows.
        let m = Mock::new(vec![res(200, json!({"host_up": true, "message": "alpha\nbeta"})), res(200, json!({}))]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("menu-bar", json!({}));
        let (ui, _calls) = rerender(&c, &s, None);
        let texts = texts_of(&ui);
        assert!(texts.contains(&"alpha".to_owned()), "{ui:?}");
        assert!(texts.contains(&"beta".to_owned()), "{ui:?}");
    }

    // ---- basalt-stats view (new command — no TSX original; design pinned) ----

    #[test]
    fn basalt_stats_renders_single_and_parallel_sections() {
        // Pinned fixture (mirrors tests/mock_pc.py's Basalt shapes): one
        // completed request (whole numbers + 0.35 rounding), one generating
        // request, and a two-slot parallel matrix.
        let m = Mock::new(vec![
            res(200, json!({ "host_up": true, "basalt_up": true })),
            res(200, json!({
                "monitor": {
                    "requests": [
                        {
                            "id": 1,
                            "model": "qwen4",
                            "started_at": "2026-12-25T10:00:00Z",
                            "finished_at": "2026-12-25T10:00:04Z",
                            "state": "completed",
                            "usage": { "prompt_tokens": 12, "completion_tokens": 34 },
                            "timings": {
                                "predicted_per_second": 20.0,
                                "draft_n": 6,
                                "draft_n_accepted": 4
                            },
                            "wallclock_s": 4.0,
                            "first_token_s": 0.35
                        },
                        {
                            "id": 2,
                            "model": "deepseek",
                            "started_at": "2026-12-25T10:01:00Z",
                            "finished_at": null,
                            "state": "generating",
                            "usage": null,
                            "timings": null,
                            "wallclock_s": null,
                            "first_token_s": null
                        }
                    ],
                    "in_flight": 1,
                    "capacity": 4
                },
                "slots": [
                    { "is_processing": true, "state": "decoding", "tok_s": 20.0, "ttft_s": 0.35, "ctx_used": 1234, "draft_len": 4 },
                    { "is_processing": false, "state": "idle", "tok_s": null, "ttft_s": null, "ctx_used": 0, "draft_len": 0 }
                ],
                "message": "Basalt: 2 request(s) in its monitor."
            })),
        ]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("basalt-stats", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, calls } => {
                assert!(calls.is_empty(), "no side effect for a plain render: {calls:?}");
                ui
            }
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap();
        // Header + section composition (sections blank-line joined).
        assert!(md.starts_with("# Basalt Stats\n\n## Single-stream\n\n"), "{md}");
        assert!(md.contains("\n\n## Parallel\n\n"), "{md}");
        // Exact composed lines, number law applied (20.0 → 20, 0.35 → 0.4).
        assert!(md.contains("- qwen4: 20 tok/s decode, TTFT 0.4 s, 4 s wallclock, 34+12 tokens, draft 4/6"), "{md}");
        assert!(md.contains("- deepseek: generating since 2026-12-25T10:01:00Z"), "{md}");
        assert!(md.contains("- In flight: 1/4"), "{md}");
        assert!(md.contains("- Total decode: 20 tok/s"), "{md}");
        assert!(md.contains("- Slot 1 (decoding): 20 tok/s, TTFT 0.4 s, ctx 1234, draft 4"), "{md}");
        assert!(md.contains("- Slot 2: idle"), "{md}");
    }

    #[test]
    fn basalt_stats_number_law_and_missing_fields() {
        // usage/wallclock_s/first_token_s null + fractional tok_s: every
        // missing numeric slot renders "—", the line still renders; 12.34 →
        // 12.3 per the number law.
        let m = Mock::new(vec![
            res(200, json!({ "host_up": true, "basalt_up": true })),
            res(200, json!({
                "monitor": {
                    "requests": [
                        {
                            "model": "llama",
                            "finished_at": "2026-12-25T10:02:00Z",
                            "usage": null,
                            "timings": { "predicted_per_second": 12.34, "draft_n": 8, "draft_n_accepted": 5 },
                            "wallclock_s": null,
                            "first_token_s": null
                        }
                    ],
                    "in_flight": 1,
                    "capacity": 2
                },
                "slots": [
                    { "is_processing": true, "state": "prefill", "tok_s": 12.34, "ttft_s": null, "ctx_used": 10, "draft_len": 2 }
                ],
                "message": "ok"
            })),
        ]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("basalt-stats", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap();
        assert!(md.contains("- llama: 12.3 tok/s decode, TTFT — s, — s wallclock, —+— tokens, draft 5/8"), "{md}");
        assert!(md.contains("- Total decode: 12.3 tok/s"), "{md}");
    }

    #[test]
    fn basalt_stats_empty_and_degraded() {
        // Render 1: empty monitor → placeholder strings. Render 2: degraded
        // monitor (no requests/in_flight keys) → missing slots are "—", zero
        // total decode, idle slot line.
        let m = Mock::new(vec![
            res(200, json!({ "host_up": true, "basalt_up": true })),
            res(200, json!({
                "monitor": { "requests": [], "in_flight": 0, "capacity": 0 },
                "slots": [],
                "message": "ok"
            })),
            res(200, json!({ "host_up": true, "basalt_up": true })),
            res(200, json!({
                "monitor": { "capacity": 2 },
                "slots": [
                    { "is_processing": false, "state": "idle", "tok_s": null, "ttft_s": null, "ctx_used": 0, "draft_len": 0 }
                ],
                "message": "ok"
            })),
        ]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("basalt-stats", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap().to_owned();
        assert!(md.contains("(no requests yet)"), "{md}");
        assert!(md.contains("(no slots reported)"), "{md}");
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap().to_owned();
        assert!(md.contains("- In flight: —/2"), "{md}");
        assert!(md.contains("- Total decode: 0 tok/s"), "{md}");
        assert!(md.contains("- Slot 1: idle"), "{md}");
    }

    #[test]
    fn basalt_stats_notes_and_actions() {
        // basalt down → preheat note + preheat-basalt action; basalt up →
        // plain render without preheat; open-settings action → Done with
        // exactly one openSettings call and no HTTP (fresh empty Mock).
        let m = Mock::new(vec![
            res(200, json!({ "host_up": true, "basalt_up": false })),
            res(200, json!({ "host_up": true, "basalt_up": true })),
            res(200, json!({
                "monitor": { "requests": [], "in_flight": 0, "capacity": 0 },
                "slots": [],
                "message": "ok"
            })),
        ]);
        let p = prefs(None);
        let c = ctx(&p, &m);
        let s = start("basalt-stats", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, calls } => {
                assert!(calls.is_empty(), "plain render has no side effect: {calls:?}");
                ui
            }
            other => panic!("{other:?}"),
        };
        let md = ui["markdown"].as_str().unwrap().to_owned();
        assert_eq!(md, "## Basalt isn't running.\n\nPreheat it (⌘⇧P) to start it.", "{md}");
        assert_eq!(m.calls.borrow().len(), 1);
        let ids: Vec<&str> = ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "preheat-basalt", "open-settings"]);
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let ids: Vec<&str> = ui["actions"].as_array().unwrap().iter().filter_map(|a| a["id"].as_str()).collect();
        assert_eq!(ids, vec!["refresh", "open-settings"]);
        let m2 = Mock::new(vec![]);
        let c2 = ctx(&p, &m2);
        let input = json!({ "id": "open-settings" });
        match view_dispatch(&c2, &s, Some(&input)) {
            ViewOutcome::Done { finish_json, calls } => {
                assert_eq!(finish_json, None);
                assert_eq!(calls, vec![json!({ "type": "openSettings" })]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn first_line_no_trim_is_pinned() {
        let p = prefs(None);
        let m = Mock::new(vec![res(200, json!({ "message": "  padded first line  \nsecond line" }))]);
        let c = ctx(&p, &m);
        let s = start("wake", json!({}));
        assert_eq!(
            dispatch_with(&c, |_| Ok("x".to_owned()), &s).unwrap(),
            "  padded first line  "
        );
    }

    #[test]
    fn models_eject_and_refresh_list_toasts_pinned() {
        let p = prefs(None);
        let models = || res(200, json!({
            "strata": ["dual", "only-s"],
            "basalt": ["dual"],
            "ollama": [],
            "names": {"only-s": "Only S"},
        }));
        let ok = || res(200, json!({ "message": "ok" }));
        let st = || res(200, json!({ "host_up": true }));
        // No initial render: direct action dispatch, like the preheat test above.
        let m = Mock::new(vec![
            ok(), models(), st(), // eject:strata:only-s
            ok(), models(), st(), // refresh-lists
        ]);
        let c = ctx(&p, &m);
        let s = start("models", json!({}));
        let calls = match view_dispatch(&c, &s, Some(&json!({ "id": "eject:strata:only-s" }))) {
            ViewOutcome::Rerender { calls, .. } => calls,
            other => panic!("{other:?}"),
        };
        assert_eq!(calls, vec![json!({ "type": "hud", "text": "Ejecting Only S…" })], "{calls:?}");
        let calls = match view_dispatch(&c, &s, Some(&json!({ "id": "refresh-lists" }))) {
            ViewOutcome::Rerender { calls, .. } => calls,
            other => panic!("{other:?}"),
        };
        assert_eq!(calls, vec![json!({ "type": "hud", "text": "Refreshing model lists…" })], "{calls:?}");
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/eject?backend=strata&model=only-s".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/purge".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ],
            "{:?}", m.calls.borrow()
        );
    }

    #[test]
    fn status_view_action_arms_emit_fixed_hud_texts() {
        let p = prefs(None);
        let st = || res(200, json!({ "host_up": true, "message": "up" }));
        let ok = || res(200, json!({ "message": "ok" }));
        // Mirror status.tsx arm order: effect first, then get_status.
        // eject-all: GET status first, and with no loaded lists eject_all
        // early-returns — so only the initial GET + refetch GET, no POST.
        let m = Mock::new(vec![
            ok(), st(), // wake
            st(), st(), // eject-all (status-first; nothing loaded → no POST)
            ok(), st(), // preheat-strata
            ok(), st(), // preheat-basalt
            ok(), st(), // sleep
            ok(), st(), // refresh-lists
            st(), // plain render
        ]);
        let c = ctx(&p, &m);
        let s = start("status", json!({}));
        let render = |id: Option<&str>| -> Vec<Value> {
            let text = match id {
                Some("wake") => "Waking…",
                Some("eject-all") => "Ejecting…",
                Some("preheat-strata") => "Preheating Strata…",
                Some("preheat-basalt") => "Preheating Basalt…",
                Some("sleep") => "Going to sleep…",
                Some("refresh-lists") => "Refreshing model lists…",
                None => "",
                _ => panic!("unexpected action {id:?}"),
            };
            let input = id.map(|i| json!({ "id": i }));
            let calls = match view_dispatch(&c, &s, input.as_ref()) {
                ViewOutcome::Rerender { calls, .. } => calls,
                other => panic!("{other:?}"),
            };
            if id.is_some() {
                assert_eq!(calls, vec![json!({ "type": "hud", "text": text })], "{calls:?}");
            }
            calls
        };
        render(Some("wake"));
        render(Some("eject-all"));
        render(Some("preheat-strata"));
        render(Some("preheat-basalt"));
        render(Some("sleep"));
        render(Some("refresh-lists"));
        assert!(render(None).is_empty(), "plain render must emit no calls");
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=none".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=strata".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?backend=basalt".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/sleep".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/purge".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ],
            "{:?}", m.calls.borrow()
        );
    }

    #[test]
    fn models_backend_law_ids_and_urls_pinned() {
        let p = prefs(None);
        let models = || res(200, json!({
            "strata": ["dual", "only-s"],
            "basalt": ["dual"],
            "ollama": [],
            "names": {"only-s": "Only S"},
        }));
        let ok = || res(200, json!({ "message": "ok" }));
        let st = || res(200, json!({ "host_up": true }));
        // Initial render: models GET then status GET. Each action rerender:
        // effect first, then models GET, then status GET (arm order).
        let m = Mock::new(vec![
            models(), st(), // initial render
            ok(), models(), st(), // preheat:any:only-s
            ok(), models(), st(), // preheat:strata:dual
        ]);
        let c = ctx(&p, &m);
        let s = start("models", json!({}));
        let ui = match view_dispatch(&c, &s, None) {
            ViewOutcome::Rerender { ui, .. } => ui,
            other => panic!("{other:?}"),
        };
        let ids = ids_of(&ui);
        // Backend law: single-backend model rides the `any` sentinel on every
        // section; multi-backend models keep per-backend ids per section.
        assert!(ids.contains(&"preheat:any:only-s".to_owned()), "{ids:?}");
        assert!(ids.contains(&"preheat:strata:dual".to_owned()), "{ids:?}");
        assert!(ids.contains(&"preheat:basalt:dual".to_owned()), "{ids:?}");
        assert!(!ids.contains(&"preheat:strata:only-s".to_owned()), "{ids:?}");
        let calls = match view_dispatch(&c, &s, Some(&json!({ "id": "preheat:any:only-s" }))) {
            ViewOutcome::Rerender { calls, .. } => calls,
            other => panic!("{other:?}"),
        };
        assert_eq!(calls, vec![json!({ "type": "hud", "text": "Preheating Only S…" })], "{calls:?}");
        let calls = match view_dispatch(&c, &s, Some(&json!({ "id": "preheat:strata:dual" }))) {
            ViewOutcome::Rerender { calls, .. } => calls,
            other => panic!("{other:?}"),
        };
        // "dual" has no preset name → the id is the fallback label.
        assert_eq!(calls, vec![json!({ "type": "hud", "text": "Preheating dual…" })], "{calls:?}");
        assert_eq!(
            *m.calls.borrow(),
            vec![
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?model=only-s".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
                ("POST".to_owned(), "http://h:11434/proxy/wake?model=dual&backend=strata".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/models".to_owned(), "k".to_owned()),
                ("GET".to_owned(), "http://h:11434/proxy/status".to_owned(), "k".to_owned()),
            ],
            "{:?}", m.calls.borrow()
        );
    }
}