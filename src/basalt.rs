//! Basalt's OpenAI-compatible API on its own port, passed through unchanged.
//! Add it to Open WebUI as a separate "OpenAI API" connection (Provider:
//! llama.cpp, like Strata's).
//!
//! Basalt itself is a router: one server holds several models and swaps them
//! in as requests name them. The proxy only adds: a cached model list (works
//! while the PC sleeps), the wake/start logic before a request, and Basalt's
//! API key if one was read from the PC.

use crate::api::{forward_headers_except, pipe, relay, relay_keep, relay_progress, streamed, Ctl, OnDrop, PROGRESS_DIVIDER};
use crate::controller::{Backend, KeepAlive};
use crate::strata::{ollama_style, percent_decode, turns_thinking_off};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::warn;

pub fn router(ctl: Ctl) -> Router {
    Router::new()
        .fallback(handle)
        .layer(axum::middleware::from_fn_with_state(ctl.clone(), require_client_key))
        .layer(axum::extract::DefaultBodyLimit::max(crate::api::BODY_LIMIT))
        .with_state(ctl)
}

/// With `[basalt] client_api_key` set, clients (Open WebUI) must send it as
/// `Authorization: Bearer <key>` (or `x-api-key: <key>`).
async fn require_client_key(State(ctl): State<Ctl>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let Some(expected) = ctl.cfg.basalt.client_api_key.as_deref().filter(|k| !k.is_empty()) else {
        return next.run(req).await;
    };
    let given = crate::api::bearer(req.headers());
    match given {
        Some(k) if crate::api::keys_match(k, expected) => next.run(req).await,
        _ => {
            warn!("Basalt port: rejected {} {}: missing or wrong API key", req.method(), req.uri().path());
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "missing or wrong API key", "type": "authentication_error" } })),
            )
                .into_response()
        }
    }
}

/// llama.cpp's GET /models/sse: a `status_change` event whenever a model's
/// residency changes (sent once for every model on connect).
fn status_events(ctl: Ctl) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut last: std::collections::HashMap<String, &'static str> = Default::default();
        let mut quiet = 0u32;
        loop {
            let mut out = String::new();
            let ids: Vec<String> = cached_models(&ctl).iter().filter_map(|m| m["id"].as_str().map(String::from)).collect();
            for id in ids {
                let status = ctl.basalt_status(&id);
                if last.get(&id) != Some(&status) {
                    let ev = json!({ "model": id, "event": "status_change", "data": { "status": status } });
                    out.push_str(&format!("data: {ev}\n\n"));
                    last.insert(id, status);
                }
            }
            quiet += 1;
            if out.is_empty() && quiet >= 15 {
                out.push_str(": keep-alive\n\n");
            }
            if !out.is_empty() {
                quiet = 0;
                if tx.send(Ok(Bytes::from(out))).await.is_err() {
                    return; // client gone
                }
            } else if tx.is_closed() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    streamed("text/event-stream", rx)
}

fn oa_error(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": { "message": msg.to_string(), "type": "proxy_error" } }))).into_response()
}

/// The Basalt models with llama.cpp-style residency, so Open WebUI can show "Loaded".
fn cached_models(ctl: &Ctl) -> Vec<Value> {
    let cached = ctl.state().cache.basalt_models.clone();
    let bc = ctl.bc();
    let mut list = Vec::new();
    for m in &bc.models {
        let served = m.served();
        let mut e = match cached.iter().find(|e| e["id"] == served) {
            Some(e) => {
                let mut e = e.clone();
                e["id"] = json!(m.id);
                e
            }
            None => json!({ "id": m.id, "object": "model", "created": 0, "owned_by": "basalt" }),
        };
        if let Some(n) = &m.name {
            e["name"] = json!(n);
        }
        if e.get("context_length").is_none() {
            if let Some(c) = m.context {
                e["context_length"] = json!(c);
            }
        }
        list.push(e);
    }
    for m in &mut list {
        let status = m["id"].as_str().map(|id| ctl.basalt_status(id)).unwrap_or("unloaded");
        m["loaded"] = json!(status == "loaded");
        m["status"] = json!({ "value": status });
    }
    list
}

/// llama.cpp router API: POST /models/unload {"model"} and /models/load {"model"}.
async fn model_control(ctl: Ctl, action: &str, body: &Bytes) -> Response {
    let model = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["model"].as_str().map(|m| ctl.basalt_canonical(m)));
    match action {
        "unload" => {
            // Mark it ejected (the eject-suspend logic then stops Basalt and
            // suspends the PC) and, with unload_on_eject, free its VRAM.
            let was: Vec<String> = ctl
                .state()
                .basalt_loaded
                .iter()
                .filter(|m| model.as_deref().is_none_or(|x| *m == x))
                .cloned()
                .collect();
            ctl.mark_basalt_unloaded(model.as_deref());
            ctl.after_eject();
            if !was.is_empty() {
                tokio::spawn(async move { ctl.basalt_unload_model(&was).await });
            }
        }
        _ => {
            if let Some(resp) = unknown_model(&ctl, model.as_deref()) {
                return resp;
            }
            // Same as a preheat: Basalt swaps the model in itself.
            // Asking for a model cancels a pending sleep from an Eject.
            drop(ctl.activity(Some(Backend::Basalt)));
            tokio::spawn(async move {
                if let Err(e) = ctl.ensure_ready(Backend::Basalt, model.as_deref()).await {
                    warn!("load request failed: {e:#}");
                }
            });
        }
    }
    Json(json!({ "success": true })).into_response()
}

/// Client headers to pass to Basalt. The proxy's own client key is never
/// passed on; Basalt's key, if read from the PC, is added by basalt_forward.
fn upstream_headers(ctl: &Ctl, headers: &HeaderMap) -> HeaderMap {
    let mut h = forward_headers_except(headers, ctl.cfg.basalt.client_api_key.as_deref());
    // A browser's Origin would make a keyless Basalt refuse the request as
    // cross-site; the proxy's own client key guards its port instead.
    h.remove("origin");
    h
}

/// Proxy-side request options for Basalt, like Strata has them:
/// - `drop_params` are removed;
/// - `keep_alive` (Ollama-style; Basalt doesn't know it) is taken out and
///   applied by the proxy: 0 = ejected after this request, -1 = never
///   idle-ejected, a duration = idle-ejected after that long;
/// - Ollama-only parameter names are translated (`ollama_style`);
/// - a configured model's `params` are added where the request has none
///   (one level deep), unless Think is on and they turn thinking off.
///
/// The body is re-encoded only when something changed.
fn prepare_body(ctl: &Ctl, path: &str, model: Option<&str>, body: Bytes, parsed: Option<Value>) -> (Bytes, Option<KeepAlive>) {
    let Some(Value::Object(mut obj)) = parsed else {
        return (body, None);
    };
    let mut changed = false;
    for p in &ctl.cfg.basalt.drop_params {
        changed |= obj.remove(p).is_some();
    }
    let keep = obj.remove("keep_alive").map(|v| {
        changed = true;
        let k = KeepAlive::parse(&v);
        if k.is_none() {
            warn!("ignoring keep_alive {v} on a Basalt request (use e.g. \"30m\", 0 or -1)");
        }
        k
    });
    // Sampling settings belong to text generation, not to embeddings, images, …
    let generates = ["/chat/completions", "/completions", "/responses", "/messages"].iter().any(|e| path.ends_with(e));
    let mut think_on = None;
    if generates && !path.ends_with("/messages") {
        let (c, t) = ollama_style(&mut obj, path);
        changed |= c;
        think_on = t;
    }
    // Open WebUI's Think switch on wins over a model default that turns thinking off.
    let skip = |k: &str, v: &Value| think_on == Some(true) && turns_thinking_off(k, v);
    let bc = ctl.bc();
    if let Some(defaults) = model.filter(|_| generates).and_then(|m| bc.params_for(m)) {
        for (k, v) in defaults {
            if skip(k, v) {
                continue;
            }
            match (obj.get_mut(k), v) {
                (None, _) | (Some(Value::Null), _) => {
                    let v = match v {
                        Value::Object(def) => Value::Object(def.iter().filter(|(dk, dv)| !skip(dk, dv)).map(|(a, b)| (a.clone(), b.clone())).collect()),
                        other => other.clone(),
                    };
                    obj.insert(k.clone(), v);
                    changed = true;
                }
                (Some(Value::Object(have)), Value::Object(def)) => {
                    for (dk, dv) in def {
                        if !have.contains_key(dk) && !skip(dk, dv) {
                            have.insert(dk.clone(), dv.clone());
                            changed = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !changed {
        return (body, None);
    }
    let body = serde_json::to_vec(&obj).map(Bytes::from).unwrap_or(body);
    (body, keep.flatten())
}

/// Reject ids that are neither configured nor found in Basalt's config.
fn unknown_model(ctl: &Ctl, model: Option<&str>) -> Option<Response> {
    let m = model?;
    ctl.bc().model(m).is_none().then(|| {
        oa_error(StatusCode::NOT_FOUND, format!("unknown Basalt model '{m}' (known: {})", ctl.basalt_ids().join(", ")))
    })
}

async fn handle(State(ctl): State<Ctl>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path().trim_end_matches('/');
    let path_q = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");

    // Reads never wake the PC (HEAD, CORS preflights included).
    let read_only = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
    if method == Method::GET && (path == "/models/sse" || path == "/v1/models/sse") {
        return status_events(ctl);
    }
    // llama.cpp's model download (POST /models) and delete (DELETE /models):
    // not something Basalt does; never wake the PC for them.
    if !read_only && (path == "/models" || path == "/v1/models") {
        return oa_error(
            StatusCode::NOT_IMPLEMENTED,
            format!(
                "Basalt models can't be downloaded or deleted from Open WebUI: add the pack to {} on {} \
                 and restart Basalt. (Ollama models can be pulled from Open WebUI.)",
                ctl.cfg.basalt.config_path,
                ctl.cfg.pc.name
            ),
        );
    }
    if read_only {
        if path == "/v1/models" || path == "/models" {
            return Json(json!({ "object": "list", "data": cached_models(&ctl) })).into_response();
        }
        if let Some(id) = path.strip_prefix("/v1/models/").or(path.strip_prefix("/models/")) {
            let id = percent_decode(id);
            let canon = ctl.basalt_canonical(&id);
            return match cached_models(&ctl).into_iter().find(|m| m["id"] == id.as_str() || m["id"] == canon.as_str()) {
                Some(m) => Json(m).into_response(),
                None => oa_error(StatusCode::NOT_FOUND, format!("model '{id}' not found")),
            };
        }
        if path.is_empty() || method == Method::OPTIONS {
            return "switchyard: Basalt OpenAI API at /v1".into_response();
        }
        // Other reads are answered only while Basalt runs; they never wake the PC.
        if !ctl.state().basalt_up {
            return oa_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} is asleep", ctl.cfg.pc.name));
        }
        return match ctl.basalt_read(method, path_q, upstream_headers(&ctl, &headers)).await {
            Ok(r) => relay(r, None),
            Err(e) => oa_error(StatusCode::BAD_GATEWAY, format!("Basalt request failed: {e}")),
        };
    }

    if method == Method::POST {
        match path {
            "/models/unload" | "/v1/models/unload" => return model_control(ctl, "unload", &body).await,
            "/models/load" | "/v1/models/load" => return model_control(ctl, "load", &body).await,
            _ => {}
        }
    }

    // Inference (chat/completions, responses, messages, …): wake, start, forward.
    let parsed: Option<Value> = serde_json::from_slice(&body).ok();
    // The body keeps the alias as sent; the proxy tracks the model it stands for.
    let model = parsed.as_ref().and_then(|v| v["model"].as_str()).map(|m| ctl.basalt_canonical(m));
    let streaming = parsed.as_ref().and_then(|v| v["stream"].as_bool()).unwrap_or(false);
    if let Some(resp) = unknown_model(&ctl, model.as_deref()) {
        return resp;
    }
    let (body, keep_alive) = prepare_body(&ctl, path, model.as_deref(), body, parsed);
    let fwd = upstream_headers(&ctl, &headers);
    // keep_alive applies once the model is ready (a Basalt swap resets it);
    // 0 marks the model as ejected when this request's response has ended.
    let apply_keep = {
        let ctl = ctl.clone();
        let model = model.clone();
        move || match keep_alive {
            Some(KeepAlive::Unload) => Some(OnDrop::new(move || {
                let was: Vec<String> = ctl
                    .state()
                    .basalt_loaded
                    .iter()
                    .filter(|m| model.as_deref().is_none_or(|x| *m == x))
                    .cloned()
                    .collect();
                ctl.mark_basalt_unloaded(model.as_deref());
                if !was.is_empty() {
                    tokio::spawn(async move { ctl.basalt_unload_model(&was).await });
                }
            })),
            Some(k) => {
                ctl.set_basalt_keep_alive(k);
                None
            }
            None => None,
        }
    };
    // Subscribe before anything else, so no progress line is missed.
    let progress_rx = ctl.subscribe();
    let guard = ctl.activity(Some(Backend::Basalt));

    // Streaming chats always go through the progress path: even when Basalt
    // looks ready it may answer 503 for a while (its engine starting).
    // The Responses API gets the same treatment: Open WebUI passes a
    // chat-completions chunk (one without a `type` field) through its
    // Responses converter untouched, so the same reasoning_content chunks
    // show as thinking there too.
    let responses = path.ends_with("/responses");
    let show_progress = streaming && (path.ends_with("/chat/completions") || responses) && ctl.cfg.ui.stream_wake_progress;

    if !show_progress {
        if let Err(e) = ctl.ensure_ready(Backend::Basalt, model.as_deref()).await {
            warn!("{e:#}");
            return oa_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} not available: {e:#}", ctl.cfg.pc.name));
        }
        let after = apply_keep();
        let up = ctl.upstream(Backend::Basalt);
        return match ctl.basalt_forward(method, path_q, fwd, body, model.clone()).await {
            Ok(r) => relay_keep(r, (guard, after, up)),
            Err(e) => oa_error(StatusCode::BAD_GATEWAY, format!("Basalt request failed: {e}")),
        };
    }

    // Streaming chat while the PC/Basalt isn't ready: emit the wake progress as
    // `reasoning_content` chunks (Open WebUI shows them as thinking), then relay
    // Basalt's own SSE stream untouched.
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let path_q = path_q.to_string();
    tokio::spawn(async move {
        let model_name = model.clone().unwrap_or_default();
        let sse = |v: Value| Bytes::from(format!("data: {v}\n\n"));
        let progress = |msg: String| {
            sse(json!({
                "id": "switchyard-wake",
                "object": "chat.completion.chunk",
                "created": chrono::Utc::now().timestamp(),
                "model": model_name,
                "choices": [{ "index": 0, "delta": { "role": "assistant", "reasoning_content": format!("{msg}\n") }, "finish_reason": null }]
            }))
        };
        let error = |msg: String| {
            let mut b = sse(json!({ "error": { "message": msg, "type": "proxy_error" } })).to_vec();
            b.extend_from_slice(b"data: [DONE]\n\n");
            Bytes::from(b)
        };
        let (ready, progress_rx, n1) =
            relay_progress(progress_rx, ctl.ensure_ready(Backend::Basalt, model.as_deref()), &tx, &progress).await;
        if let Err(e) = ready {
            let _ = tx.send(Ok(error(format!("{} not available: {e:#}", ctl.cfg.pc.name)))).await;
            return;
        }
        if tx.is_closed() {
            return; // the client left during the wake; don't start a generation nobody reads
        }
        let after = apply_keep();
        let up = ctl.upstream(Backend::Basalt);
        // Covers Basalt's 503s (engine starting, queue timeouts) as a visible step too.
        let (sent, _, n2) = relay_progress(
            progress_rx,
            ctl.basalt_forward(method, &path_q, fwd, body, model.clone()),
            &tx,
            &progress,
        )
        .await;
        let resp = match sent {
            Ok(r) => {
                if n1 + n2 > 0 && r.status().is_success() {
                    let _ = tx.send(Ok(progress(PROGRESS_DIVIDER.into()))).await;
                }
                relay_keep(r, (guard, after, up))
            }
            Err(e) => {
                let _ = tx.send(Ok(error(format!("Basalt request failed: {e}")))).await;
                return;
            }
        };
        pipe(resp, &tx, error).await;
    });
    streamed("text/event-stream", rx)
}
