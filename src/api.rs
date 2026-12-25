//! Ollama-compatible API (Open WebUI's "Ollama API" connection), Ollama's own
//! OpenAI-compatible /v1 endpoints, and the /proxy/* control endpoints.
//! Strata is served separately by `strata.rs` on its own port.

use crate::controller::{normalize_tag, Activity, Backend, Controller, ProgressRx, Want};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};

pub type Ctl = Arc<Controller>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Chat,
    Generate,
    Embed,
}

/// Default cap on a request body (chat messages, inline images). Model blobs are
/// model layers and get a much larger limit on their own route below.
pub const BODY_LIMIT: usize = 64 << 20;

pub fn router(ctl: Ctl) -> Router {
    // `ollama create` uploads model layers through /api/blobs/*, so those (and
    // only those) may be far larger than a chat or embed request.
    let blobs = Router::new()
        .route("/api/blobs/{*rest}", axum::routing::any(passthrough))
        .layer(axum::extract::DefaultBodyLimit::max(1 << 30));
    Router::new()
        .route("/", get(|| async { "Ollama is running" }))
        .route("/api/version", get(version))
        .route("/api/tags", get(tags))
        .route("/api/ps", get(ps))
        .route("/api/show", post(show))
        .route("/api/chat", post(|s, h, b| inference(s, h, Kind::Chat, "/api/chat", b)))
        .route("/api/generate", post(|s, h, b| inference(s, h, Kind::Generate, "/api/generate", b)))
        .route("/api/embed", post(|s, h, b| inference(s, h, Kind::Embed, "/api/embed", b)))
        .route("/api/embeddings", post(|s, h, b| inference(s, h, Kind::Embed, "/api/embeddings", b)))
        .route("/v1/models", get(v1_models))
        .route("/v1/models/{id}", get(v1_model))
        .route("/v1/{*rest}", post(v1_forward))
        .merge(blobs)
        .merge(control_router(ctl.clone()))
        .fallback(passthrough)
        .layer(axum::middleware::from_fn_with_state(ctl.clone(), require_ollama_key))
        .layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(ctl)
}

/// /proxy/* control endpoints, protected by `control_api_key` when it is set.
fn control_router(ctl: Ctl) -> Router<Ctl> {
    Router::new()
        .route("/proxy/status", get(proxy_status))
        .route("/proxy/models", get(proxy_models))
        .route("/proxy/wake", post(proxy_wake))
        .route("/proxy/sleep", post(proxy_sleep))
        .route("/proxy/keep-awake", post(proxy_keep_awake))
        .route("/proxy/eject", post(proxy_eject))
        .route("/proxy/purge", post(proxy_purge))
        .route("/proxy/basalt-metrics", get(proxy_basalt_metrics))
        .route("/proxy/basalt-monitor", get(proxy_basalt_monitor))
        .route_layer(axum::middleware::from_fn_with_state(ctl, require_control_key))
}

/// Accepts `Authorization: Bearer <key>` or `X-API-Key: <key>`.
async fn require_control_key(
    State(ctl): State<Ctl>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(expected) = ctl.cfg.control_api_key.as_deref().filter(|k| !k.is_empty()) else {
        return next.run(req).await;
    };
    match bearer(req.headers()) {
        Some(k) if keys_match(k, expected) => next.run(req).await,
        _ => {
            warn!("rejected {} {}: missing or wrong API key", req.method(), req.uri().path());
            let text = req.uri().query().is_some_and(|q| q.split('&').any(|p| p == "format=text"));
            reply(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "missing or wrong API key" }),
                "🔒 Missing or wrong API key.".into(),
                text,
            )
        }
    }
}

/// With `[ollama] client_api_key` set, the Ollama API (everything except
/// /proxy/*, which has its own key) needs `Authorization: Bearer <key>`.
async fn require_ollama_key(
    State(ctl): State<Ctl>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(expected) = ctl.cfg.ollama.client_api_key.as_deref().filter(|k| !k.is_empty()) else {
        return next.run(req).await;
    };
    let p = req.uri().path();
    if p.starts_with("/proxy/") || p == "/" {
        return next.run(req).await;
    }
    let given = bearer(req.headers());
    if given.is_some_and(|k| keys_match(k, expected)) {
        return next.run(req).await;
    }
    warn!("Ollama port: rejected {} {}: missing or wrong API key", req.method(), p);
    ollama_error(StatusCode::UNAUTHORIZED, "missing or wrong API key")
}

/// `Authorization: Bearer <key>`, or `X-API-Key: <key>`.
pub fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
        .or_else(|| h.get("x-api-key").and_then(|v| v.to_str().ok()))
        .map(str::trim)
}

/// Compare two API keys in constant time. Both are hashed to a fixed 32-byte
/// digest first, so neither the key's content nor its length leaks through the
/// comparison time.
pub fn keys_match(a: &str, b: &str) -> bool {
    use ring::digest::{digest, SHA256};
    use subtle::ConstantTimeEq;
    let ha = digest(&SHA256, a.as_bytes());
    let hb = digest(&SHA256, b.as_bytes());
    ha.as_ref().ct_eq(hb.as_ref()).into()
}

// ------------------------------------------------------------------ helpers

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn line(v: &Value) -> Bytes {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    Bytes::from(b)
}

fn ollama_error(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

/// Turn an upstream error body into a readable message.
pub fn error_text(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            let e = v.get("error")?;
            Some(match e {
                Value::String(s) => s.clone(),
                other => other
                    .get("message")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| other.to_string()),
            })
        })
        .unwrap_or_else(|| body.trim().to_string())
}

/// Stream an upstream response back unchanged, keeping `guard` alive until it ends.
pub fn relay(resp: reqwest::Response, guard: Option<Activity>) -> Response {
    relay_keep(resp, guard)
}

/// Like `relay`, keeping `keep` alive until the body ends (its Drop runs then).
pub fn relay_keep<K: Send + Sync + 'static>(resp: reqwest::Response, keep: K) -> Response {
    let guard = keep;
    let mut b = Response::builder().status(resp.status().as_u16());
    for (k, v) in resp.headers() {
        if !matches!(
            k.as_str(),
            "connection" | "keep-alive" | "transfer-encoding" | "content-length" | "upgrade"
        ) {
            b = b.header(k, v);
        }
    }
    let stream = resp.bytes_stream().map(move |r| {
        let _keep = &guard;
        r
    });
    b.body(Body::from_stream(stream)).unwrap()
}

/// Request headers to pass upstream: custom headers from Open WebUI's
/// connection settings, its user-info headers, forwarded cookies, Accept, …
/// Hop-by-hop headers, Host, Content-Length and Accept-Encoding are the
/// proxy's own business and are dropped. When the port has its own client key
/// (`own_key`), the client's auth headers carry that key and are dropped too.
pub fn forward_headers_except(h: &HeaderMap, own_key: Option<&str>) -> HeaderMap {
    let own = own_key.filter(|k| !k.is_empty()).is_some();
    let mut out = HeaderMap::new();
    for (k, v) in h {
        let drop = matches!(
            k.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "keep-alive"
                | "proxy-authorization"
                | "proxy-connection"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "accept-encoding"
                | "expect"
        ) || (own && matches!(k.as_str(), "authorization" | "x-api-key"));
        if !drop {
            out.append(k.clone(), v.clone());
        }
    }
    out
}

/// Runs a closure when dropped (e.g. once a relayed body has been sent).
pub struct OnDrop<F: FnOnce() + Send>(Option<F>);

impl<F: FnOnce() + Send> OnDrop<F> {
    pub fn new(f: F) -> Self {
        OnDrop(Some(f))
    }
}

impl<F: FnOnce() + Send> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f()
        }
    }
}

/// A streamed response whose body is fed through `rx` (progress, then the upstream body).
pub fn streamed(content_type: &'static str, rx: mpsc::Receiver<Result<Bytes, std::io::Error>>) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

fn keep_alive_is_zero(v: &Value) -> bool {
    match v {
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => {
            let num: String = s.trim().chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            !num.is_empty() && num.parse::<f64>().ok() == Some(0.0)
        }
        _ => false,
    }
}

/// Open WebUI's "eject" sends a generate request with keep_alive=0 and no content.
fn is_unload(req: &Value, kind: Kind) -> bool {
    let Some(ka) = req.get("keep_alive") else { return false };
    if !keep_alive_is_zero(ka) {
        return false;
    }
    match kind {
        Kind::Chat => req["messages"].as_array().is_none_or(|a| a.is_empty()),
        Kind::Generate => req["prompt"].as_str().is_none_or(str::is_empty),
        Kind::Embed => false,
    }
}

fn disabled() -> Response {
    ollama_error(StatusCode::NOT_FOUND, "Ollama is disabled in the proxy config")
}

// ---------------------------------------------------------------- metadata

async fn version(State(ctl): State<Ctl>) -> Json<Value> {
    let v = ctl.state().cache.ollama_version.clone().unwrap_or_else(|| "0.12.0".into());
    Json(json!({ "version": v }))
}

/// Served from cache, so Open WebUI sees the models while the PC sleeps.
async fn tags(State(ctl): State<Ctl>) -> Json<Value> {
    let models = if ctl.cfg.ollama.enabled { ctl.state().cache.ollama_models.clone() } else { vec![] };
    Json(json!({ "models": models }))
}

/// Running models. When the PC sleeps this is empty, which is how Open WebUI
/// learns that the model was ejected.
async fn ps(State(ctl): State<Ctl>) -> Json<Value> {
    Json(json!({ "models": ctl.ollama_ps_visible() }))
}

async fn show(State(ctl): State<Ctl>, body: Bytes) -> Response {
    if !ctl.cfg.ollama.enabled {
        return disabled();
    }
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(name) = req["model"].as_str().or(req["name"].as_str()).map(String::from) else {
        return ollama_error(StatusCode::BAD_REQUEST, "model is required");
    };
    if ctl.state().ollama_up {
        if let Ok(r) = ctl
            .http
            .post(format!("{}/api/show", ctl.cfg.ollama.url))
            .timeout(Duration::from_secs(10))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await
        {
            return relay(r, None);
        }
    }
    match ctl.state().cache.show.get(&normalize_tag(&name)) {
        Some(e) => Json(e.data.clone()).into_response(),
        None => ollama_error(StatusCode::NOT_FOUND, format!("model '{name}' not found")),
    }
}

// --------------------------------------------------------------- inference

async fn inference(State(ctl): State<Ctl>, headers: HeaderMap, kind: Kind, path: &'static str, body: Bytes) -> Response {
    if !ctl.cfg.ollama.enabled {
        return disabled();
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return ollama_error(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let Some(model) = req["model"].as_str().map(String::from) else {
        return ollama_error(StatusCode::BAD_REQUEST, "model is required");
    };
    if is_unload(&req, kind) {
        return unload(ctl, kind, path, &model, req).await;
    }
    // What the request needs: its model loaded with its own options (num_ctx,
    // num_gpu, …) and keep_alive, so Ollama doesn't load it twice. Embedding
    // models can't be preloaded via /api/generate; just start the service.
    let want = Want {
        model: (kind != Kind::Embed).then(|| model.clone()),
        options: req.get("options").filter(|o| o.is_object()).cloned(),
        keep_alive: req.get("keep_alive").filter(|k| !k.is_null()).cloned(),
        coexist: kind == Kind::Embed && ctl.cfg.power.embeddings_keep_strata,
    };
    let fwd = forward_headers_except(&headers, ctl.cfg.ollama.client_api_key.as_deref());
    let streaming = kind != Kind::Embed && req.get("stream").and_then(Value::as_bool).unwrap_or(true);
    // Remember how chats use this model, for preheats. Only streamed requests:
    // Open WebUI's background tasks (titles, tags, follow-ups) are not streamed
    // and don't carry a chat's own settings, so they would overwrite them.
    if let (true, Some(m)) = (streaming, want.model.as_deref()) {
        ctl.remember_ollama_request(m, want.options.as_ref(), want.keep_alive.as_ref());
    }
    // Subscribe before anything else, so no progress line is missed.
    let progress = ctl.subscribe();
    let guard = ctl.activity(Some(Backend::Ollama));

    if streaming && ctl.cfg.ui.stream_wake_progress {
        return with_progress(ctl, kind, path, model, want, fwd, body, guard, progress);
    }
    if let Err(e) = ctl.ensure_ready_for(Backend::Ollama, want).await {
        warn!("{e:#}");
        return ollama_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} not available: {e:#}", ctl.cfg.pc.name));
    }
    forward_ollama(&ctl, path, fwd, body, guard).await
}

/// Forward the request body unchanged, with the client's headers.
async fn forward_ollama(ctl: &Ctl, path: &str, mut headers: HeaderMap, body: Bytes, guard: Activity) -> Response {
    // The body is JSON (it was parsed above), whatever the client labelled it.
    headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    let up = ctl.upstream(Backend::Ollama);
    let rb = ctl.http.post(format!("{}{}", ctl.cfg.ollama.url, path)).headers(headers).body(body);
    match rb.send().await {
        Ok(r) => relay_keep(r, (guard, up)),
        Err(e) => ollama_error(StatusCode::BAD_GATEWAY, format!("Ollama request failed: {e}")),
    }
}

async fn unload(ctl: Ctl, kind: Kind, path: &str, model: &str, req: Value) -> Response {
    info!("eject requested for {model}");
    ctl.forget_ollama_loaded(model);
    let mut forwarded = None;
    if ctl.state().ollama_up {
        let r = ctl
            .http
            .post(format!("{}{}", ctl.cfg.ollama.url, path))
            .timeout(Duration::from_secs(30))
            .json(&req)
            .send()
            .await;
        forwarded = r.ok();
    }
    ctl.after_eject();
    if let Some(r) = forwarded {
        return relay(r, None);
    }
    // Never wake the PC just to unload; answer like Ollama would.
    let mut o = json!({ "model": model, "created_at": now_rfc3339(), "done": true, "done_reason": "unload" });
    match kind {
        Kind::Chat => o["message"] = json!({ "role": "assistant", "content": "" }),
        _ => o["response"] = json!(""),
    }
    Json(o).into_response()
}

/// Stream wake/start/load progress as "thinking" chunks, then Ollama's answer.
#[allow(clippy::too_many_arguments)]
fn with_progress(
    ctl: Ctl,
    kind: Kind,
    path: &'static str,
    model: String,
    want: Want,
    headers: HeaderMap,
    body: Bytes,
    guard: Activity,
    progress: ProgressRx,
) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(async move {
        let progress_line = |msg: String| {
            let msg = format!("{msg}\n");
            line(&match kind {
                Kind::Chat => json!({ "model": model, "created_at": now_rfc3339(),
                    "message": { "role": "assistant", "content": "", "thinking": msg }, "done": false }),
                _ => json!({ "model": model, "created_at": now_rfc3339(),
                    "response": "", "thinking": msg, "done": false }),
            })
        };
        let (ready, progress, n1) =
            relay_progress(progress, ctl.ensure_ready_for(Backend::Ollama, want), &tx, &progress_line).await;
        if let Err(e) = ready {
            let _ = tx.send(Ok(line(&json!({ "error": format!("{} not available: {e:#}", ctl.cfg.pc.name) })))).await;
            return;
        }
        if tx.is_closed() {
            return; // the client left during the wake; don't start a generation nobody reads
        }
        let (resp, _, n2) =
            relay_progress(progress, forward_ollama(&ctl, path, headers, body, guard), &tx, &progress_line).await;
        if n1 + n2 > 0 && resp.status().is_success() {
            let _ = tx.send(Ok(progress_line(PROGRESS_DIVIDER.into()))).await;
        }
        pipe(resp, &tx, |msg| line(&json!({ "error": msg }))).await;
    });
    streamed("application/x-ndjson", rx)
}

/// Await `fut` while relaying every broadcast progress line to the client
/// (formatted by `fmt`). Covers waits this request started *and* ones it joined
/// (a preheat from a shortcut, a suspend in progress, another chat's wake).
pub async fn relay_progress<T>(
    mut rx: ProgressRx,
    fut: impl std::future::Future<Output = T>,
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
    fmt: &impl Fn(String) -> Bytes,
) -> (T, ProgressRx, usize) {
    let mut sent = 0;
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    tokio::pin!(fut);
    let mut open = true;
    let out = loop {
        tokio::select! {
            r = &mut fut => break r,
            m = rx.recv(), if open => match m {
                Ok(m) => { sent += 1; let _ = tx.send(Ok(fmt(m))).await; }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => open = false,
            },
        }
    };
    loop {
        match rx.try_recv() {
            Ok(m) => {
                sent += 1;
                let _ = tx.send(Ok(fmt(m))).await;
            }
            Err(TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
    (out, rx, sent)
}

/// Separates the proxy's progress from the model's own thinking.
pub const PROGRESS_DIVIDER: &str = "────────────";

/// Copy a finished response's body into `tx`; errors become one `err_fmt` item.
pub async fn pipe(resp: Response, tx: &mpsc::Sender<Result<Bytes, std::io::Error>>, err_fmt: impl Fn(String) -> Bytes) {
    let status = resp.status();
    let body = resp.into_body();
    if !status.is_success() {
        let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap_or_default();
        let _ = tx.send(Ok(err_fmt(error_text(&String::from_utf8_lossy(&bytes))))).await;
        return;
    }
    let mut s = body.into_data_stream();
    while let Some(chunk) = s.next().await {
        if tx.send(chunk.map_err(std::io::Error::other)).await.is_err() {
            break;
        }
    }
}

// ------------------------------------------------------------ everything else

/// pull/push/create/copy/delete/blobs… are forwarded to Ollama. Mutating calls
/// wake the PC; read-only ones are answered only while it's awake.
async fn passthrough(State(ctl): State<Ctl>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
    if !uri.path().starts_with("/api/") {
        return ollama_error(StatusCode::NOT_FOUND, "not found");
    }
    if !ctl.cfg.ollama.enabled {
        return disabled();
    }
    // Blob calls are the first step of `ollama create` (HEAD = "do you have it?"),
    // so they wake the PC like other mutating calls.
    let mutating = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) || uri.path().starts_with("/api/blobs/");
    if !mutating && !ctl.state().ollama_up {
        return ollama_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} is asleep", ctl.cfg.pc.name));
    }
    // Pull/create/copy/delete/push change the model list: refresh the cache as
    // soon as the operation's (streamed) response has been sent.
    let changes_models = mutating
        && ["/api/pull", "/api/create", "/api/copy", "/api/delete", "/api/push"].contains(&uri.path());
    // Pull/push/create stream `{"status": …}` lines, which Open WebUI shows in
    // its download box: the wake progress goes there too.
    let streams = ["/api/pull", "/api/push", "/api/create"].contains(&uri.path())
        && serde_json::from_slice::<Value>(&body).ok().and_then(|v| v["stream"].as_bool()) != Some(false);
    let headers = forward_headers_except(&headers, ctl.cfg.ollama.client_api_key.as_deref());
    let progress = ctl.subscribe();
    let guard = mutating.then(|| ctl.activity(Some(Backend::Ollama)));
    let send = {
        let ctl = ctl.clone();
        async move {
            let refresh = changes_models.then(|| {
                let ctl = ctl.clone();
                OnDrop::new(move || {
                    tokio::spawn(async move { ctl.refresh_models().await });
                })
            });
            let url = format!("{}{}", ctl.cfg.ollama.url, path);
            // A pull or create in progress counts as Ollama answering.
            let up = mutating.then(|| ctl.upstream(Backend::Ollama));
            match ctl.http.request(method, url).headers(headers).body(body).send().await {
                Ok(r) => relay_keep(r, (guard, refresh, up)),
                Err(e) => ollama_error(StatusCode::BAD_GATEWAY, format!("Ollama request failed: {e}")),
            }
        }
    };
    if !mutating {
        return send.await;
    }
    // Managing models needs Ollama running, not the GPU: by default it doesn't stop Strata.
    let want = Want { coexist: ctl.cfg.power.model_management_keeps_strata, ..Default::default() };
    if !streams || !ctl.cfg.ui.stream_wake_progress {
        if let Err(e) = ctl.ensure_ready_for(Backend::Ollama, want).await {
            return ollama_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} not available: {e:#}", ctl.cfg.pc.name));
        }
        return send.await;
    }
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(async move {
        let status = |msg: String| line(&json!({ "status": msg }));
        let (ready, progress, _) = relay_progress(progress, ctl.ensure_ready_for(Backend::Ollama, want), &tx, &status).await;
        if let Err(e) = ready {
            let _ = tx.send(Ok(line(&json!({ "error": format!("{} not available: {e:#}", ctl.cfg.pc.name) })))).await;
            return;
        }
        if tx.is_closed() {
            return;
        }
        drop(progress);
        pipe(send.await, &tx, |msg| line(&json!({ "error": msg }))).await;
    });
    streamed("application/x-ndjson", rx)
}

// Ollama's own OpenAI-compatible endpoints (/v1/*), with the same wake logic.

async fn v1_models(State(ctl): State<Ctl>) -> Json<Value> {
    let data: Vec<Value> = ctl
        .state()
        .cache
        .ollama_models
        .iter()
        .filter_map(|m| m["name"].as_str())
        .map(|n| json!({ "id": n, "object": "model", "created": 0, "owned_by": "ollama" }))
        .collect();
    Json(json!({ "object": "list", "data": data }))
}

async fn v1_model(State(ctl): State<Ctl>, Path(id): Path<String>) -> Response {
    let known = ctl
        .state()
        .cache
        .ollama_models
        .iter()
        .filter_map(|m| m["name"].as_str())
        .any(|n| n == id || normalize_tag(n) == normalize_tag(&id));
    if known && ctl.cfg.ollama.enabled {
        Json(json!({ "id": id, "object": "model", "created": 0, "owned_by": "ollama" })).into_response()
    } else {
        (StatusCode::NOT_FOUND, Json(json!({ "error": { "message": format!("model '{id}' not found") } }))).into_response()
    }
}

async fn v1_forward(State(ctl): State<Ctl>, Path(rest): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    let oa_err = |s: StatusCode, m: String| (s, Json(json!({ "error": { "message": m } }))).into_response();
    if !ctl.cfg.ollama.enabled {
        return oa_err(StatusCode::NOT_FOUND, "Ollama is disabled".into());
    }
    let model = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v["model"].as_str().map(String::from));
    let guard = ctl.activity(Some(Backend::Ollama));
    let embeddings = rest.starts_with("embeddings");
    let want = Want {
        model: model.filter(|_| !embeddings),
        coexist: embeddings && ctl.cfg.power.embeddings_keep_strata,
        ..Default::default()
    };
    if let Err(e) = ctl.ensure_ready_for(Backend::Ollama, want).await {
        return oa_err(StatusCode::SERVICE_UNAVAILABLE, format!("{} not available: {e:#}", ctl.cfg.pc.name));
    }
    let up = ctl.upstream(Backend::Ollama);
    let rb = ctl
        .http
        .post(format!("{}/v1/{rest}", ctl.cfg.ollama.url))
        .headers(forward_headers_except(&headers, ctl.cfg.ollama.client_api_key.as_deref()))
        .body(body);
    match rb.send().await {
        Ok(r) => relay_keep(r, (guard, up)),
        Err(e) => oa_err(StatusCode::BAD_GATEWAY, format!("Ollama request failed: {e}")),
    }
}

// ------------------------------------------------------------- control API

#[derive(Deserialize)]
struct ControlQuery {
    backend: Option<String>,
    model: Option<String>,
    /// `format=text` returns only the human-readable message as text/plain.
    format: Option<String>,
    /// Ollama preheat: load with this context size (default: what the model's last chat used).
    num_ctx: Option<u64>,
    /// keep-awake: `false` resumes the sleep countdown (the default: cancel it).
    on: Option<bool>,
}

impl ControlQuery {
    fn text(&self) -> bool {
        self.format.as_deref() == Some("text")
    }
}

/// Every /proxy/* response carries a human-readable `message` (e.g. for Apple
/// Shortcuts' Show Result); with `?format=text` it is the whole response.
fn reply(status: StatusCode, mut body: Value, message: String, text: bool) -> Response {
    if text {
        return (status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], message).into_response();
    }
    body["message"] = json!(message);
    (status, Json(body)).into_response()
}

fn backend_name(b: Backend) -> &'static str {
    match b {
        Backend::Ollama => "Ollama",
        Backend::Strata => "Strata",
        Backend::Basalt => "Basalt",
    }
}

fn human_secs(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

fn status_message(ctl: &Controller, v: &Value) -> String {
    let c = &ctl.cfg;
    let up = v["host_up"].as_bool().unwrap_or(false);
    let phase = v["phase"].as_str().unwrap_or("idle");
    let pc = &c.pc.name;
    let mut lines = vec![match (up, phase) {
        (_, "waking") => format!("⏰ {pc} is waking up…"),
        (_, "suspending") => format!("😴 {pc} is going to sleep…"),
        (false, _) => format!("💤 {pc} is asleep"),
        (true, "idle") => format!("🟢 {pc} is awake"),
        (true, p) => format!("⏳ {pc} is awake ({p}…)"),
    }];
    if up {
        if c.ollama.enabled {
            let loaded: Vec<&str> = v["ollama_loaded"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            lines.push(match (v["ollama_up"].as_bool().unwrap_or(false), loaded.is_empty()) {
                (false, _) => "Ollama: stopped".into(),
                (true, true) => "Ollama: running, no model loaded".into(),
                (true, false) => format!("Ollama: {} loaded", loaded.join(", ")),
            });
        }
        if c.strata.enabled {
            lines.push(if v["strata_loading"].as_bool().unwrap_or(false) {
                "Strata: starting and loading the model…".into()
            } else if let Some(m) = v["strata_loaded"].as_str() {
                if v["strata_ready"].as_bool().unwrap_or(false) {
                    format!("Strata: {m} loaded")
                } else {
                    format!("Strata: {m} running, model not loaded yet")
                }
            } else if v["strata_up"].as_bool().unwrap_or(false) {
                match v["strata_running"].as_str() {
                    Some(m) => format!("Strata: running {m}, idle"),
                    None => "Strata: running, model idle".into(),
                }
            } else {
                "Strata: stopped".into()
            });
        }
        if c.basalt.enabled {
            let loaded: Vec<&str> = v["basalt_loaded"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            lines.push(if v["basalt_loading"].as_bool().unwrap_or(false) {
                match v["basalt_loading_model"].as_str() {
                    Some(m) => format!("Basalt: loading {m}…"),
                    None => "Basalt: loading…".into(),
                }
            } else if !loaded.is_empty() {
                format!("Basalt: {} loaded", loaded.join(", "))
            } else if v["basalt_up"].as_bool().unwrap_or(false) {
                "Basalt: running, no model loaded".into()
            } else {
                "Basalt: stopped".into()
            });
        }
        if v["keep_awake"].as_bool().unwrap_or(false) {
            lines.push("⏹ Keep-awake: won't auto-sleep".into());
        } else if let Some(s) = v["eject_suspend_in_secs"].as_u64() {
            lines.push(format!("😴 Sleeps in {} (ejected)", human_secs(s)));
        } else if let Some(s) = v["suspend_in_secs"].as_u64() {
            lines.push(format!("😴 Sleeps in {} if unused", human_secs(s)));
        } else if !v["woken_by_proxy"].as_bool().unwrap_or(false) && v["idle_for_secs"].is_u64() {
            lines.push("Woken manually: won't auto-sleep".into());
        }
    }
    if let Some(e) = v["last_error"].as_str() {
        lines.push(format!("⚠️ Last error: {e}"));
    }
    lines.join("\n")
}

/// GET /proxy/status
async fn proxy_status(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    let v = ctl.status();
    let msg = status_message(&ctl, &v);
    reply(StatusCode::OK, v, msg, q.text())
}

/// Model names for both backends (for "pick a model" shortcuts): GET /proxy/models
async fn proxy_models(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    let ollama: Vec<String> = if ctl.cfg.ollama.enabled {
        ctl.state().cache.ollama_models.iter().filter_map(|m| m["name"].as_str().map(String::from)).collect()
    } else {
        vec![]
    };
    let strata: Vec<String> = if ctl.cfg.strata.enabled { ctl.strata_ids() } else { vec![] };
    let basalt: Vec<String> = if ctl.cfg.basalt.enabled { ctl.basalt_ids() } else { vec![] };
    let all: Vec<&String> = strata.iter().chain(basalt.iter()).chain(ollama.iter()).collect();
    let mut msg = Vec::new();
    for (name, list, on) in [("Ollama", &ollama, ctl.cfg.ollama.enabled), ("Strata", &strata, ctl.cfg.strata.enabled), ("Basalt", &basalt, ctl.cfg.basalt.enabled)] {
        if on {
            msg.push(format!("{name}:"));
            if list.is_empty() {
                msg.push("  (none seen yet)".into());
            }
            msg.extend(list.iter().map(|m| format!("  • {m}")));
        }
    }
    // The names presets are shown under, where they differ from the id ("Big 128K" for "Big-128K").
    let mut names: serde_json::Map<String, Value> =
        ctl.sc().models.iter().filter_map(|m| m.name.as_ref().map(|n| (m.id.clone(), json!(n)))).collect();
    names.extend(ctl.bc().models.iter().filter_map(|m| m.name.as_ref().map(|n| (m.id.clone(), json!(n)))));
    reply(
        StatusCode::OK,
        json!({ "ollama": ollama, "strata": strata, "basalt": basalt, "all": all, "names": names }),
        msg.join("\n"),
        q.text(),
    )
}

/// Pre-warm: POST /proxy/wake?backend=ollama&model=<name>  or  ?backend=strata
async fn proxy_wake(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    // backend=none: just wake the PC, start nothing.
    if q.backend.as_deref() == Some("none") {
        let awake = {
            let st = ctl.state();
            st.host_up && st.phase != "suspending"
        };
        let p = &ctl.cfg.power;
        let msg = if awake {
            format!("✅ {} is already awake.", ctl.cfg.pc.name)
        } else if p.auto_suspend {
            format!(
                "⏰ Waking {} (nothing is started). It goes back to sleep after {} unless you use it.",
                ctl.cfg.pc.name,
                human_secs(p.idle_shutdown_secs)
            )
        } else {
            format!("⏰ Waking {} (nothing is started).", ctl.cfg.pc.name)
        };
        // A wake cancels a pending sleep from an Eject.
        drop(ctl.activity(None));
        tokio::spawn(async move {
            if let Err(e) = ctl.ensure_awake().await {
                warn!("wake request failed: {e:#}");
            }
        });
        return reply(
            if awake { StatusCode::OK } else { StatusCode::ACCEPTED },
            json!({ "status": if awake { "awake" } else { "waking" }, "backend": null }),
            msg,
            q.text(),
        );
    }
    let backend = match (q.backend.as_deref(), q.model.as_deref()) {
        (Some("strata"), _) => Backend::Strata,
        (Some("basalt"), _) => Backend::Basalt,
        (Some("ollama"), _) => Backend::Ollama,
        // No backend given: a known Strata/Basalt model goes to its backend, anything else to Ollama.
        (None, Some(m)) if ctl.is_strata_model(m) => Backend::Strata,
        (None, Some(m)) if ctl.is_basalt_model(m) => Backend::Basalt,
        (None, Some(_)) if ctl.cfg.ollama.enabled => Backend::Ollama,
        (None, None) if ctl.cfg.ollama.enabled => Backend::Ollama,
        (None, _) => Backend::Strata,
        (Some(other), _) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("unknown backend '{other}'") }),
                format!("❌ Unknown backend '{other}' (use ollama, strata, basalt or none)."),
                q.text(),
            )
        }
    };
    let enabled = match backend {
        Backend::Ollama => ctl.cfg.ollama.enabled,
        Backend::Strata => ctl.cfg.strata.enabled,
        Backend::Basalt => ctl.cfg.basalt.enabled,
    };
    if !enabled {
        let name = backend_name(backend);
        return reply(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("{name} is disabled in the proxy config") }),
            format!("❌ {name} is disabled in the proxy config."),
            q.text(),
        );
    }
    // A typo in an Ollama model name: say so now, not "ready in a few minutes".
    if let (Backend::Ollama, Some(m)) = (backend, q.model.as_deref()) {
        let known: Vec<String> =
            ctl.state().cache.ollama_models.iter().filter_map(|x| x["name"].as_str().map(String::from)).collect();
        if !known.is_empty() && !known.iter().any(|k| normalize_tag(k) == normalize_tag(m)) {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("unknown Ollama model '{m}'"), "ollama": known }),
                format!("❌ Unknown Ollama model '{m}'. Available: {}", known.join(", ")),
                q.text(),
            );
        }
    }
    if let (Backend::Strata, Some(m)) = (backend, q.model.as_deref()) {
        if !ctl.is_strata_model(m) {
            let known = ctl.strata_ids().join(", ");
            return reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("unknown Strata model '{m}'"), "strata": ctl.strata_ids() }),
                format!("❌ Unknown Strata model '{m}'. Available: {known}"),
                q.text(),
            );
        }
    }
    if let (Backend::Basalt, Some(m)) = (backend, q.model.as_deref()) {
        if !ctl.is_basalt_model(m) {
            let known = ctl.basalt_ids().join(", ");
            let shown = if known.is_empty() { "(none found yet)".to_string() } else { known };
            return reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("unknown Basalt model '{m}'"), "basalt": ctl.basalt_ids() }),
                format!("❌ Unknown Basalt model '{m}'. Available: {shown}"),
                q.text(),
            );
        }
    }
    // An Ollama model is preheated the way its next chat will ask for it
    // (context size and other options from its last chat), so that chat doesn't reload it.
    // A Strata alias (or its image model) stands for the model it belongs to.
    let strata_model = q.model.as_deref().filter(|_| backend == Backend::Strata).map(|m| ctl.strata_canonical(m));
    let basalt_model = q.model.as_deref().filter(|_| backend == Backend::Basalt).map(|m| ctl.basalt_canonical(m));
    let want = match (backend, q.model.as_deref()) {
        (Backend::Ollama, Some(m)) => ctl.preheat_want(m, q.num_ctx.filter(|n| *n > 0)),
        (Backend::Strata, _) => Want::model(strata_model.as_deref()),
        (Backend::Basalt, _) => Want::model(basalt_model.as_deref()),
        _ => Want::model(q.model.as_deref()),
    };
    let what = match (&q.model, want.num_ctx()) {
        (Some(m), Some(n)) => format!("{} with {m} (context {n})", backend_name(backend)),
        (Some(m), None) => format!("{} with {m}", backend_name(backend)),
        _ => backend_name(backend).to_string(),
    };
    let ready = ctl.is_ready_for(backend, &want);
    let (asleep, strata_cur) = {
        let st = ctl.state();
        (!st.host_up, st.strata_running.clone().filter(|_| st.strata_up))
    };
    let switching = match (backend, strata_model.as_deref(), strata_cur.as_deref()) {
        (Backend::Strata, Some(want), Some(cur)) if cur != want => Some(cur.to_string()),
        _ => None,
    };
    let msg = if ready {
        format!("✅ {what} is already ready.")
    } else if let Some(cur) = switching {
        format!("🔁 Switching Strata from {cur} to {}. Ready in a few minutes.", q.model.as_deref().unwrap_or(""))
    } else if asleep {
        format!("⏰ Waking {}. {what} will be ready in a few minutes.", ctl.cfg.pc.name)
    } else {
        format!("⏳ Starting {what}…")
    };
    // A preheat cancels a pending sleep from an Eject.
    drop(ctl.activity(Some(backend)));
    tokio::spawn(async move {
        if let Err(e) = ctl.ensure_ready_for(backend, want).await {
            warn!("wake request failed: {e:#}");
        }
    });
    let status = if ready { StatusCode::OK } else { StatusCode::ACCEPTED };
    reply(status, json!({ "status": if ready { "ready" } else { "waking" }, "backend": backend }), msg, q.text())
}

/// Mark Strata's model as ejected now (same as Open WebUI's Eject with the
/// llama.cpp provider): POST /proxy/eject?backend=strata
async fn proxy_eject(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    match q.backend.as_deref() {
        None | Some("strata") => eject_strata(ctl, q).await,
        Some("basalt") => eject_basalt(ctl, q).await,
        Some("ollama") => eject_ollama(ctl, q).await,
        Some(other) => reply(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("unknown backend '{other}'") }),
            format!("❌ Unknown backend '{other}' (use strata, basalt or ollama)."),
            q.text(),
        ),
    }
}

/// "… sleeps in N unless you use it", when an eject left nothing loaded.
fn after_eject_note(ctl: &Ctl) -> String {
    if ctl.state().eject_suspend_at.is_some() {
        format!(" {} sleeps in {} unless you use it.", ctl.cfg.pc.name, human_secs(ctl.cfg.power.eject_grace_secs))
    } else {
        String::new()
    }
}

async fn eject_strata(ctl: Ctl, q: ControlQuery) -> Response {
    let was = ctl.state().strata_loaded.clone();
    let model = q.model.as_deref().map(|m| ctl.strata_canonical(m));
    // Nothing loaded, or another model than the one asked for: say so, eject nothing.
    match (&was, &model) {
        (None, _) => {
            return reply(StatusCode::OK, json!({ "status": "not_loaded", "backend": "strata" }), "Strata has no model loaded.".into(), q.text());
        }
        (Some(w), Some(m)) if w != m => {
            return reply(
                StatusCode::OK,
                json!({ "status": "not_loaded", "backend": "strata", "loaded": w }),
                format!("{m} isn't loaded ({w} is): nothing ejected."),
                q.text(),
            );
        }
        _ => {}
    }
    ctl.mark_strata_unloaded(model.as_deref());
    ctl.after_eject();
    let msg = format!("⏏️ {} ejected.{}", was.as_deref().unwrap_or("Strata"), after_eject_note(&ctl));
    if ctl.state().strata_loaded.is_none() {
        let ctl = ctl.clone();
        tokio::spawn(async move { ctl.strata_unload_model(was.as_deref()).await });
    }
    reply(StatusCode::OK, json!({ "status": "ejected", "backend": "strata" }), msg, q.text())
}

/// Eject Basalt's loaded model(s) (one of them with `model`).
async fn eject_basalt(ctl: Ctl, q: ControlQuery) -> Response {
    let model = q.model.as_deref().map(|m| ctl.basalt_canonical(m));
    let targets: Vec<String> = ctl
        .state()
        .basalt_loaded
        .iter()
        .filter(|m| model.as_deref().is_none_or(|x| *m == x))
        .cloned()
        .collect();
    if targets.is_empty() {
        let msg = match &model {
            Some(m) => format!("{m} isn't loaded in Basalt: nothing ejected."),
            None => "Basalt has no model loaded.".to_string(),
        };
        return reply(StatusCode::OK, json!({ "status": "not_loaded", "backend": "basalt" }), msg, q.text());
    }
    ctl.mark_basalt_unloaded(model.as_deref());
    ctl.after_eject();
    let msg = format!("⏏️ {} ejected.{}", targets.join(", "), after_eject_note(&ctl));
    let ctl2 = ctl.clone();
    let unload = targets.clone();
    tokio::spawn(async move { ctl2.basalt_unload_model(&unload).await });
    reply(StatusCode::OK, json!({ "status": "ejected", "backend": "basalt", "models": targets }), msg, q.text())
}

/// Unload an Ollama model (all of them without `model`), as Open WebUI's Eject does.
async fn eject_ollama(ctl: Ctl, q: ControlQuery) -> Response {
    let loaded: Vec<String> = {
        let st = ctl.state();
        if st.host_up && st.ollama_up {
            st.ollama_ps.iter().filter_map(|m| m["name"].as_str().map(String::from)).collect()
        } else {
            vec![]
        }
    };
    let targets: Vec<String> = match q.model.as_deref() {
        Some(m) => loaded.iter().filter(|l| normalize_tag(l) == normalize_tag(m)).cloned().collect(),
        None => loaded.clone(),
    };
    if targets.is_empty() {
        let msg = match q.model.as_deref() {
            Some(m) => format!("{m} isn't loaded in Ollama: nothing ejected."),
            None => "Ollama has no model loaded.".to_string(),
        };
        return reply(StatusCode::OK, json!({ "status": "not_loaded", "backend": "ollama" }), msg, q.text());
    }
    for m in &targets {
        info!("eject requested for {m}");
        ctl.forget_ollama_loaded(m);
        let r = ctl
            .http
            .post(format!("{}/api/generate", ctl.cfg.ollama.url))
            .timeout(Duration::from_secs(30))
            .json(&json!({ "model": m, "keep_alive": 0 }))
            .send()
            .await;
        if let Err(e) = r {
            warn!("ejecting {m}: {e}");
        }
    }
    ctl.after_eject();
    let msg = format!("⏏️ {} ejected.{}", targets.join(", "), after_eject_note(&ctl));
    reply(StatusCode::OK, json!({ "status": "ejected", "backend": "ollama", "models": targets }), msg, q.text())
}

/// POST /proxy/purge[?backend=ollama|strata|basalt]: forget the cached model lists
/// (all without `backend`). A backend that runs right now is read again at once;
/// otherwise its models come back the next time it runs.
async fn proxy_purge(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    let (ollama, strata, basalt) = match q.backend.as_deref() {
        None | Some("all") => (true, true, true),
        Some("ollama") => (true, false, false),
        Some("strata") => (false, true, false),
        Some("basalt") => (false, false, true),
        Some(other) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("unknown backend '{other}'") }),
                format!("❌ Unknown backend '{other}' (use ollama, strata, basalt or all)."),
                q.text(),
            )
        }
    };
    let (o, s, b) = ctl.purge_cache(ollama, strata, basalt).await;
    let mut lines = vec![];
    let st = ctl.state();
    for (name, on, n, up, now) in [
        ("Ollama", ollama, o, st.ollama_up && ctl.cfg.ollama.enabled, st.cache.ollama_models.len()),
        ("Strata", strata, s, st.strata_up && ctl.cfg.strata.enabled, st.cache.strata_models.len()),
        ("Basalt", basalt, b, st.basalt_up && ctl.cfg.basalt.enabled, st.cache.basalt_models.len()),
    ] {
        if !on {
            continue;
        }
        lines.push(if up {
            format!("🧹 {name}: forgot {n} cached models; it runs, so its list was read again ({now} models).")
        } else {
            format!("🧹 {name}: forgot {n} cached models. They come back the next time {name} runs.")
        });
    }
    drop(st);
    if strata && ctl.sc().models.iter().any(|m| !m.discovered) {
        lines.push("ℹ️ Strata models from [[strata.models]] stay listed (they come from the config).".into());
    }
    if basalt && ctl.bc().models.iter().any(|m| !m.discovered) {
        lines.push("ℹ️ Basalt models from [[basalt.models]] stay listed (they come from the config).".into());
    }
    reply(StatusCode::OK, json!({ "status": "purged", "ollama": o, "strata": s, "basalt": b }), lines.join("\n"), q.text())
}

/// GET /proxy/basalt-metrics: Basalt's own /metrics (for the extension's monitor).
/// Answers only while Basalt runs; never wakes the PC.
async fn proxy_basalt_metrics(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    if !ctl.cfg.basalt.enabled {
        return reply(StatusCode::NOT_FOUND, json!({ "error": "Basalt is disabled in the proxy config" }), "❌ Basalt is disabled in the proxy config.".into(), q.text());
    }
    if !ctl.state().basalt_up {
        return reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "Basalt is not running" }), format!("Basalt is not running ({} may be asleep).", ctl.cfg.pc.name), q.text());
    }
    match ctl.basalt_metrics().await {
        Ok(metrics) => {
            let loaded = metrics.get("loaded_models").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            let tok = metrics.pointer("/live/tok_s").and_then(Value::as_f64);
            let msg = match tok {
                Some(t) => format!("Basalt: {loaded} model(s) loaded, {t:.1} tok/s"),
                None => format!("Basalt: {loaded} model(s) loaded"),
            };
            // `message` is the control API's own field; keep the metrics under `metrics`.
            let mut wrapped = json!({ "metrics": metrics });
            wrapped["message"] = json!(msg);
            reply(StatusCode::OK, wrapped, msg, q.text())
        }
        Err(e) => reply(StatusCode::BAD_GATEWAY, json!({ "error": format!("{e:#}") }), format!("❌ Reading Basalt's metrics failed: {e:#}"), q.text()),
    }
}

/// GET /proxy/basalt-monitor: Basalt's own /api/monitor and /slots in one JSON
/// object, `{"monitor": ..., "slots": ...}`, both verbatim (for the extension's
/// monitor). Answers only while Basalt runs; never wakes the PC.
async fn proxy_basalt_monitor(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    if !ctl.cfg.basalt.enabled {
        return reply(StatusCode::NOT_FOUND, json!({ "error": "Basalt is disabled in the proxy config" }), "❌ Basalt is disabled in the proxy config.".into(), q.text());
    }
    if !ctl.state().basalt_up {
        return reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "Basalt is not running" }), format!("Basalt is not running ({} may be asleep).", ctl.cfg.pc.name), q.text());
    }
    match ctl.basalt_monitor().await {
        Ok(mon) => {
            let n = mon.pointer("/monitor/requests").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
            let msg = format!("Basalt: {n} request(s) in its monitor.");
            // `message` is the control API's own field; monitor and slots stay verbatim.
            reply(StatusCode::OK, mon, msg, q.text())
        }
        Err(e) => reply(StatusCode::BAD_GATEWAY, json!({ "error": format!("{e:#}") }), format!("❌ Reading Basalt's monitor failed: {e:#}"), q.text()),
    }
}

/// POST /proxy/sleep
async fn proxy_sleep(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    if !ctl.state().host_up {
        return reply(StatusCode::OK, json!({ "status": "asleep" }), format!("💤 {} is already asleep.", ctl.cfg.pc.name), q.text());
    }
    let msg = format!("😴 Stopping Ollama, Strata and Basalt and putting {} to sleep.", ctl.cfg.pc.name);
    tokio::spawn(async move { ctl.suspend_now().await });
    reply(
        StatusCode::ACCEPTED,
        json!({ "status": "suspending" }),
        msg,
        q.text(),
    )
}

/// POST /proxy/keep-awake[?on=false]: cancel the sleep countdown — the PC stays
/// awake until you sleep it. `?on=false` resumes the countdown with a fresh idle
/// timer. A pending eject sleep is cancelled at once.
async fn proxy_keep_awake(State(ctl): State<Ctl>, Query(q): Query<ControlQuery>) -> Response {
    let on = q.on.unwrap_or(true);
    {
        let st = ctl.state();
        if !st.host_up || st.phase == "suspending" {
            let msg = if !st.host_up {
                format!("💤 {} is asleep: no sleep countdown is running.", ctl.cfg.pc.name)
            } else {
                format!("😴 {} is already going to sleep.", ctl.cfg.pc.name)
            };
            return reply(StatusCode::OK, json!({ "keep_awake": st.keep_awake }), msg, q.text());
        }
    }
    let cancelled = ctl.set_keep_awake(on);
    let msg = if on {
        if cancelled {
            format!(
                "⏹ Keep-awake on: cancelled the pending sleep from Eject; {} stays awake until you sleep it.",
                ctl.cfg.pc.name
            )
        } else {
            format!("⏹ Keep-awake on: {} stays awake until you sleep it.", ctl.cfg.pc.name)
        }
    } else {
        format!("⏰ Keep-awake off: {} sleeps when idle again.", ctl.cfg.pc.name)
    };
    reply(
        StatusCode::OK,
        json!({ "status": if on { "keeping-awake" } else { "auto-sleep" }, "keep_awake": on }),
        msg,
        q.text(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_alive_zero() {
        assert!(keep_alive_is_zero(&json!(0)));
        assert!(keep_alive_is_zero(&json!("0")));
        assert!(keep_alive_is_zero(&json!("0s")));
        assert!(keep_alive_is_zero(&json!("0m")));
        assert!(!keep_alive_is_zero(&json!("5m")));
        assert!(!keep_alive_is_zero(&json!(-1)));
        assert!(!keep_alive_is_zero(&json!("-1")));
    }

    #[test]
    fn unload_detection() {
        assert!(is_unload(&json!({"model": "m", "keep_alive": 0}), Kind::Generate));
        assert!(is_unload(&json!({"model": "m", "messages": [], "keep_alive": 0}), Kind::Chat));
        assert!(!is_unload(&json!({"model": "m", "prompt": "hi", "keep_alive": 0}), Kind::Generate));
        assert!(!is_unload(&json!({"model": "m"}), Kind::Generate));
    }

    #[test]
    fn key_comparison() {
        assert!(keys_match("abc123", "abc123"));
        assert!(!keys_match("abc124", "abc123"));
        assert!(!keys_match("abc12", "abc123"));
        assert!(!keys_match("", "abc123"));
    }

    #[test]
    fn error_messages() {
        assert_eq!(error_text(r#"{"error":"boom"}"#), "boom");
        assert_eq!(error_text(r#"{"error":{"message":"bad"}}"#), "bad");
        assert_eq!(error_text("plain"), "plain");
    }
}
