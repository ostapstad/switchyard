// The proxy's control API (/proxy/*), shared by every command. Port of lib/api.ts.
// POST params travel in the QUERY STRING; only 401/unreachable/invalid-URL throw.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const GET_TIMEOUT: Duration = Duration::from_secs(10);
pub const POST_TIMEOUT: Duration = Duration::from_secs(120);

/// One HTTP exchange. Injected so tests never touch the network.
pub trait Transport {
    fn request(&self, method: &str, url: &str, bearer: &str) -> Result<HttpResult, String>;
}

pub struct HttpResult {
    pub status: u16,
    pub body: Value,
    pub text: String,
}

/// Production transport: a quick agent for GETs (10 s), a slow one for POSTs (120 s).
pub struct HttpTransport {
    quick: ureq::Agent,
    slow: ureq::Agent,
}

impl HttpTransport {
    pub fn new() -> Self {
        let agent = |d: Duration| {
            ureq::AgentBuilder::new()
                .timeout_read(d)
                .timeout_write(d)
                .build()
        };
        HttpTransport { quick: agent(GET_TIMEOUT), slow: agent(POST_TIMEOUT) }
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for HttpTransport {
    fn request(&self, method: &str, url: &str, bearer: &str) -> Result<HttpResult, String> {
        let agent = if method == "GET" { &self.quick } else { &self.slow };
        let resp = match agent
            .request(method, url)
            .set("Authorization", &format!("Bearer {bearer}"))
            .call()
        {
            Ok(r) => r,
            // ureq surfaces >=400 as Status; anything >=400 that isn't 401 is not an error here.
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                let body = serde_json::from_str(&text).unwrap_or(Value::Null);
                return Ok(HttpResult { status: code, body, text });
            }
            Err(ureq::Error::Transport(t)) => return Err(t.to_string()),
        };
        let status = resp.status();
        let text = resp.into_string().unwrap_or_default();
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(HttpResult { status, body, text })
    }
}

/// The proxy's verdict on an action: ok flag + a message for the HUD/toast + raw body.
#[derive(Debug, Clone)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
    pub body: Value,
}

/// Everything the API layer needs, bundled. cache_dir = <dataFolder> (may be absent).
pub struct Client<'a> {
    pub proxy_url: &'a str,
    pub api_key: &'a str,
    pub transport: &'a dyn Transport,
    pub cache_dir: Option<&'a Path>,
}

impl<'a> Client<'a> {
    pub fn new(
        proxy_url: &'a str,
        api_key: &'a str,
        transport: &'a dyn Transport,
        cache_dir: Option<&'a Path>,
    ) -> Self {
        Client { proxy_url, api_key, transport, cache_dir }
    }
}

/// Form-style query encoding: alnum + `*-._` kept, space → `+`, everything else %XX.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'*' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build "?k=v&…", skipping None/empty values, keeping the given order.
fn query(params: &[(&str, Option<&str>)]) -> String {
    let parts: Vec<String> = params
        .iter()
        .filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| format!("{k}={}", enc(v))))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

/// body.message (string) → trimmed text → `HTTP {status}`.
fn extract_message(r: &HttpResult) -> String {
    if let Some(m) = r.body.get("message").and_then(Value::as_str) {
        return m.to_owned();
    }
    let t = r.text.trim();
    if !t.is_empty() {
        return t.to_owned();
    }
    format!("HTTP {}", r.status)
}

/// One API call. Err(String) = user-facing message (invalid URL, 401, unreachable).
pub fn call(
    client: &Client,
    method: &str,
    path: &str,
    params: &[(&str, Option<&str>)],
) -> Result<Reply, String> {
    let base = client.proxy_url.trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("Set the proxy URL in the extension's settings (http://<server>:11434).".into());
    }
    let url = format!("{base}{path}{}", query(params));
    let res = client
        .transport
        .request(method, &url, client.api_key)
        .map_err(|m| format!("Can't reach the proxy at {base}: {m}"))?;
    if res.status == 401 {
        return Err("🔒 The proxy refused the API key: check it in the extension's settings.".into());
    }
    Ok(Reply { ok: (200..300).contains(&res.status) && res.body.get("ok").and_then(Value::as_bool).unwrap_or(true), message: extract_message(&res), body: res.body })
}

/// The proxy's `/proxy/status` payload, built leniently (missing keys → defaults).
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub pc_name: Option<String>,
    pub host_up: bool,
    pub phase: String,
    pub woken_by_proxy: bool,
    pub inflight: i64,
    pub ollama_up: bool,
    pub ollama_loaded: Vec<String>,
    pub strata_up: bool,
    pub strata_running: Option<String>,
    pub strata_loaded: Option<String>,
    pub strata_loading: bool,
    pub strata_loading_model: Option<String>,
    pub strata_ready: bool,
    pub strata_keep_alive: Option<String>,
    pub basalt_up: bool,
    /// Lenient: the proxy may send a single model name OR a list (status.tsx joins it).
    pub basalt_loaded: Vec<String>,
    pub basalt_loading_model: Option<String>,
    pub ready_models: Vec<String>,
    pub message: String,
    pub keep_awake: Option<bool>,
    pub error_count: Option<i64>,
    pub last_error: Option<String>,
    pub idle_for_secs: Option<i64>,
    pub suspend_in_secs: Option<i64>,
    pub eject_suspend_in_secs: Option<i64>,
}

fn vbool(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}
fn vstr(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_owned)
}
fn vnum(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(Value::as_i64)
}
/// Lenient string OR string[] reader: a bare string becomes a 1-element list;
/// arrays are filtered to strings; missing or other types degrade to empty.
fn vstr_or_list(v: &Value, k: &str) -> Vec<String> {
    match v.get(k) {
        Some(Value::String(s)) => vec![s.clone()],
        Some(_) => varr(v, k),
        None => Vec::new(),
    }
}
fn varr(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

impl Status {
    pub fn from_value(v: &Value) -> Status {
        Status {
            pc_name: vstr(v, "pc_name"),
            host_up: vbool(v, "host_up"),
            phase: v.get("phase").and_then(Value::as_str).unwrap_or("").to_owned(),
            woken_by_proxy: vbool(v, "woken_by_proxy"),
            inflight: v.get("inflight").and_then(Value::as_i64).unwrap_or(0),
            ollama_up: vbool(v, "ollama_up"),
            ollama_loaded: varr(v, "ollama_loaded"),
            strata_up: vbool(v, "strata_up"),
            strata_running: vstr(v, "strata_running"),
            strata_loaded: vstr(v, "strata_loaded"),
            strata_loading: vbool(v, "strata_loading"),
            strata_loading_model: vstr(v, "strata_loading_model"),
            strata_ready: vbool(v, "strata_ready"),
            strata_keep_alive: vstr(v, "strata_keep_alive"),
            basalt_up: vbool(v, "basalt_up"),
            basalt_loaded: vstr_or_list(v, "basalt_loaded"),
            basalt_loading_model: vstr(v, "basalt_loading_model"),
            ready_models: varr(v, "ready_models"),
            message: v.get("message").and_then(Value::as_str).unwrap_or("").to_owned(),
            keep_awake: v.get("keep_awake").and_then(Value::as_bool),
            error_count: vnum(v, "error_count"),
            last_error: vstr(v, "last_error"),
            idle_for_secs: vnum(v, "idle_for_secs"),
            suspend_in_secs: vnum(v, "suspend_in_secs"),
            eject_suspend_in_secs: vnum(v, "eject_suspend_in_secs"),
        }
    }
}

/// GET /proxy/status; caches a non-empty pc_name under <dataFolder>/cache/pcName.
pub fn get_status(client: &Client) -> Result<Status, String> {
    let r = call(client, "GET", "/proxy/status", &[])?;
    let s = Status::from_value(&r.body);
    if let Some(name) = s.pc_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        cache_set(client.cache_dir, "pcName", name);
    }
    Ok(s)
}

pub fn get_models(client: &Client) -> Result<Reply, String> {
    call(client, "GET", "/proxy/models", &[])
}

/// GET /proxy/basalt-metrics — Basalt's /metrics passthrough ({metrics,
/// message}); consumers read body["metrics"] leniently (real Basalt may emit
/// beyond the mock fixtures).
pub fn get_basalt_metrics(client: &Client) -> Result<Reply, String> {
    call(client, "GET", "/proxy/basalt-metrics", &[])
}

/// GET /proxy/basalt-monitor — Basalt's monitor+slots passthrough
/// ({monitor, slots, message}); verbatim, consumers parse leniently.
pub fn get_basalt_monitor(client: &Client) -> Result<Reply, String> {
    call(client, "GET", "/proxy/basalt-monitor", &[])
}

/// POST /proxy/wake — `backend: "none"` still POSTs `?backend=none` (the proxy decides).
pub fn wake(client: &Client, model: Option<&str>, backend: Option<&str>, num_ctx: Option<&str>) -> Result<Reply, String> {
    call(client, "POST", "/proxy/wake", &[("model", model), ("backend", backend), ("num_ctx", num_ctx)])
}

pub fn eject(client: &Client, backend: Option<&str>, model: Option<&str>) -> Result<Reply, String> {
    call(client, "POST", "/proxy/eject", &[("backend", backend), ("model", model)])
}

pub fn sleep(client: &Client) -> Result<Reply, String> {
    call(client, "POST", "/proxy/sleep", &[])
}

#[allow(dead_code)]
pub fn keep_awake(client: &Client, on: bool) -> Result<Reply, String> {
    let v = if on { "true" } else { "false" };
    call(client, "POST", "/proxy/keep-awake", &[("on", Some(v))])
}

pub fn purge(client: &Client) -> Result<Reply, String> {
    call(client, "POST", "/proxy/purge", &[])
}

/// Eject everything loaded on all three backends (port of api.ts ejectAll):
/// backend-scoped calls in strata -> basalt -> ollama order; names come from
/// the starting status and only from ok parts (a stale reply's "nothing
/// ejected" must not leak into the list); ok = every part ok.
pub fn eject_all(client: &Client) -> Result<Reply, String> {
    let s = get_status(client)?;
    let mut parts: Vec<Reply> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    if let Some(m) = s.strata_loaded.as_deref().filter(|m| !m.is_empty()) {
        let r = eject(client, Some("strata"), None)?;
        if r.ok {
            names.push(m.to_owned());
        }
        parts.push(r);
    }
    if !s.basalt_loaded.is_empty() {
        let r = eject(client, Some("basalt"), None)?;
        if r.ok {
            names.extend(s.basalt_loaded.iter().cloned());
        }
        parts.push(r);
    }
    if !s.ollama_loaded.is_empty() {
        let r = eject(client, Some("ollama"), None)?;
        if r.ok {
            names.extend(s.ollama_loaded.iter().cloned());
        }
        parts.push(r);
    }
    if parts.is_empty() {
        return Ok(Reply { ok: true, message: "Nothing is loaded.".into(), body: Value::Null });
    }
    let ok = parts.iter().all(|p| p.ok);
    if names.is_empty() {
        // Every request came back "not loaded" (the status was out of date).
        let msg = parts
            .iter()
            .find(|p| !p.ok)
            .map(|p| p.message.clone())
            .unwrap_or_else(|| "Nothing was loaded.".into());
        return Ok(Reply { ok, message: msg, body: Value::Null });
    }
    // The last reply says when the PC sleeps; the names say what was ejected.
    let last = &parts[parts.len() - 1]; // non-empty: the early return above
    let tail = last
        .message
        .find(" ejected.")
        .map(|i| last.message[i + " ejected.".len()..].to_owned())
        .unwrap_or_default();
    Ok(Reply { ok, message: format!("⏏️ {} ejected.{tail}", names.join(", ")), body: Value::Null })
}

/// "45 s" / "2 min" / "1 h 5 min" for HUD messages.
pub fn human_secs(s: u64) -> String {
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s.div_ceil(60))
    } else {
        format!("{} h {} min", s / 3600, (s % 3600) / 60)
    }
}

/// A change-detector for the proxy's error state: `{error_count ?? ""}|{last_error ?? ""}`.
pub fn error_mark(s: &Status) -> String {
    format!(
        "{}|{}",
        s.error_count.map(|n| n.to_string()).unwrap_or_default(),
        s.last_error.as_deref().unwrap_or("")
    )
}

/// Poll `/proxy/status` every 2 s until strata is ready, the error mark changes, or
/// `limit` (default 900 s) elapses. Views-only: the no-view preheats just wake.
pub fn wait_ready(
    client: &Client,
    id: &str,
    on_tick: &mut dyn FnMut(&Status),
    before: &mut dyn FnMut(),
    limit: Duration,
) -> Result<(), String> {
    const POLL: Duration = Duration::from_secs(2);
    let start_mark = error_mark(&get_status(client)?);
    before();
    let start = std::time::Instant::now();
    loop {
        let s = get_status(client)?;
        on_tick(&s);
        if s.strata_ready {
            return Ok(());
        }
        if error_mark(&s) != start_mark {
            return Err(s.last_error.unwrap_or_else(|| format!("{id} failed to load.")));
        }
        if start.elapsed() > limit {
            return Err(format!("{id} isn't ready after {}.", human_secs(limit.as_secs())));
        }
        std::thread::sleep(POLL);
    }
}

/// The PC's name for HUDs: cached pcName, else "AI PC".
pub fn host_name(cache_dir: Option<&Path>) -> String {
    match cache_get(cache_dir, "pcName") {
        Some(name) if !name.trim().is_empty() => name.trim().to_owned(),
        _ => "AI PC".to_owned(),
    }
}

// --- File cache under <dataFolder>/cache/<key> (replaces @raycast/cache) ---

fn cache_path(cache_dir: Option<&Path>, key: &str) -> Option<PathBuf> {
    let key: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    Some(cache_dir?.join("cache").join(key))
}

pub fn cache_get(cache_dir: Option<&Path>, key: &str) -> Option<String> {
    std::fs::read_to_string(cache_path(cache_dir, key)?).ok()
}

pub fn cache_set(cache_dir: Option<&Path>, key: &str, text: &str) {
    if let Some(p) = cache_path(cache_dir, key) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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

    #[test]
    fn invalid_url_message_is_pinned() {
        let m = Mock::new(vec![]);
        let c = Client::new("ftp://nope", "k", &m, None);
        let e = call(&c, "GET", "/proxy/status", &[]).unwrap_err();
        assert_eq!(e, "Set the proxy URL in the extension's settings (http://<server>:11434).");
        assert!(m.calls.borrow().is_empty());
    }

    #[test]
    fn refused_api_key_message_is_pinned() {
        let m = Mock::new(vec![res(401, json!({}))]);
        let c = Client::new("http://h:11434", "bad", &m, None);
        let e = call(&c, "GET", "/proxy/status", &[]).unwrap_err();
        assert_eq!(e, "🔒 The proxy refused the API key: check it in the extension's settings.");
    }

    #[test]
    fn unreachable_proxy_message_is_pinned() {
        let m = Mock::new(vec![Err("connection refused".to_owned())]);
        let c = Client::new("http://h:11434/", "k", &m, None);
        let e = call(&c, "GET", "/proxy/status", &[]).unwrap_err();
        assert_eq!(e, "Can't reach the proxy at http://h:11434: connection refused");
    }

    #[test]
    fn body_ok_false_on_200_makes_reply_not_ok_is_pinned() {
        let m = Mock::new(vec![res(200, json!({ "ok": false, "message": "nope\nmore" }))]);
        let c = Client::new("http://h:11434", "k", &m, None);
        let r = wake(&c, None, None, None).unwrap();
        assert!(!r.ok, "body ok:false on a 200 must yield Reply.ok == false");
        assert_eq!(r.message, "nope\nmore");
    }

    #[test]
    fn wake_builds_pinned_url_and_bearer() {
        let m = Mock::new(vec![res(200, json!({ "message": "waking" }))]);
        let c = Client::new("http://h:11434", "key 1", &m, None);
        let r = wake(&c, None, Some("none"), None).unwrap();
        assert!(r.ok);
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "POST");
        assert_eq!(calls[0].1, "http://h:11434/proxy/wake?backend=none");
        assert_eq!(calls[0].2, "key 1");
    }

    #[test]
    fn query_encoding_keeps_alnum_and_dash_star_dot_underscore() {
        let m = Mock::new(vec![res(200, json!({}))]);
        let c = Client::new("http://h:11434", "k", &m, None);
        wake(&c, Some("a b/c*d-e.f_g"), None, None).unwrap();
        let calls = m.calls.borrow();
        assert_eq!(calls[0].1, "http://h:11434/proxy/wake?model=a+b%2Fc*d-e.f_g");
    }

    #[test]
    fn eject_all_with_nothing_loaded_is_ok() {
        let m = Mock::new(vec![res(200, json!({ "ollama_loaded": [], "strata_loaded": null }))]);
        let c = Client::new("http://h:11434", "k", &m, None);
        let r = eject_all(&c).unwrap();
        assert!(r.ok);
        assert_eq!(r.message, "Nothing is loaded.");
        assert_eq!(m.calls.borrow().len(), 1);
    }

    #[test]
    fn eject_all_all_fail_reports_last_message() {
        let m = Mock::new(vec![
            res(200, json!({ "ollama_loaded": ["m1"] })),
            res(500, json!({ "message": "eject did not work" })),
        ]);
        let c = Client::new("http://h:11434", "k", &m, None);
        let r = eject_all(&c).unwrap();
        assert!(!r.ok);
        assert_eq!(r.message, "eject did not work");
        assert_eq!(m.calls.borrow()[1].1, "http://h:11434/proxy/eject?backend=ollama");
    }

    #[test]
    fn eject_all_success_joins_names_and_keeps_tail() {
        // Strata ejects first, ollama second (strata -> basalt -> ollama law);
        // the tail comes from the LAST (ollama) reply.
        let m = Mock::new(vec![
            res(200, json!({ "ollama_loaded": ["a"], "strata_loaded": "b" })),
            res(200, json!({ "message": "b ejected." })),
            res(200, json!({ "message": "a ejected. keep-awake is on" })),
        ]);
        let c = Client::new("http://h:11434", "k", &m, None);
        let r = eject_all(&c).unwrap();
        assert!(r.ok);
        assert_eq!(r.message, "⏏️ b, a ejected. keep-awake is on");
    }

    #[test]
    fn status_basalt_loaded_is_lenient_string_or_list() {
        // Bare string → 1-element list (status.tsx joins it either way).
        let s = Status::from_value(&json!({ "basalt_loaded": "qwen3-coder" }));
        assert_eq!(s.basalt_loaded, vec!["qwen3-coder".to_owned()]);
        // Array → filtered to strings.
        let s = Status::from_value(&json!({ "basalt_loaded": ["a", 1, "b"] }));
        assert_eq!(s.basalt_loaded, vec!["a".to_owned(), "b".to_owned()]);
        // Missing / wrong type → empty; loading model passes through as a string.
        let s = Status::from_value(&json!({ "basalt_loading_model": "qwen3" }));
        assert!(s.basalt_loaded.is_empty());
        assert_eq!(s.basalt_loading_model.as_deref(), Some("qwen3"));
        let s = Status::from_value(&json!({}));
        assert!(s.basalt_loaded.is_empty() && s.basalt_loading_model.is_none());
    }

    #[test]
    fn host_name_reads_cached_pcname_else_default() {
        assert_eq!(host_name(None), "AI PC");
        let dir = std::env::temp_dir().join(format!("switchyard-ext-hostname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(host_name(Some(&dir)), "AI PC");
        std::fs::create_dir_all(dir.join("cache")).unwrap();
        std::fs::write(dir.join("cache").join("pcName"), "  Studio \n").unwrap();
        assert_eq!(host_name(Some(&dir)), "Studio");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn get_basalt_metrics_passes_the_body_through() {
        let m = Mock::new(vec![res(200, json!({"metrics": {"uptime_secs": 5}, "message": "metrics ok"}))]);
        let c = Client::new("http://h:11434", "k", &m, None);
        let r = get_basalt_metrics(&c).unwrap();
        assert!(r.ok);
        assert_eq!(r.message, "metrics ok");
        assert_eq!(r.body["metrics"]["uptime_secs"], json!(5));
        let calls = m.calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "GET");
        assert_eq!(calls[0].1, "http://h:11434/proxy/basalt-metrics");
        assert_eq!(calls[0].2, "k");
    }

    #[test]
    fn get_basalt_monitor_passes_the_body_through() {
        let m = Mock::new(vec![res(200, json!({"monitor": {"in_flight": 1, "capacity": 4},
            "slots": [{"is_processing": true, "tok_s": 12.5}], "message": "monitor ok"}))]);
        let c = Client::new("http://h:11434", "k", &m, None);
        let r = get_basalt_monitor(&c).unwrap();
        assert!(r.ok);
        assert_eq!(r.message, "monitor ok");
        assert_eq!(r.body["monitor"]["capacity"], json!(4));
        assert_eq!(r.body["slots"][0]["tok_s"], json!(12.5));
        let calls = m.calls.borrow();
        assert_eq!(calls[0].0, "GET");
        assert_eq!(calls[0].1, "http://h:11434/proxy/basalt-monitor");
    }
}