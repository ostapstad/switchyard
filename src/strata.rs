//! Strata's OpenAI-compatible API on its own port, passed through unchanged.
//! Add it to Open WebUI as a separate "OpenAI API" connection.
//!
//! The proxy only adds: a cached model list (works while the PC sleeps), the
//! wake/start logic before a request, and Strata's API key if configured.
//!
//! It also speaks the small llama.cpp router-mode model API that Open WebUI uses
//! for connections with Provider = "llama.cpp": each model in /v1/models carries
//! `loaded` + `status.value`, and POST /models/unload | /models/load exist.
//! That gives Strata the "Loaded" indicator and the Eject button.
//!
//! Open WebUI sends a model's parameters (its Advanced Params, custom params,
//! "Reasoning Effort") in the request body; they reach Strata unchanged. The
//! Ollama-only ones Strata has no name for are translated (see `ollama_style`).

use crate::api::{forward_headers_except, pipe, relay, relay_keep, relay_progress, streamed, Ctl, OnDrop, PROGRESS_DIVIDER};
use crate::controller::{Backend, KeepAlive};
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

/// With `[strata] client_api_key` set, clients (Open WebUI) must send it as
/// `Authorization: Bearer <key>` (or Anthropic-style `x-api-key: <key>`). Otherwise the proxy, which adds Strata's own
/// key itself, would let anyone on the network use Strata and wake the PC.
async fn require_client_key(State(ctl): State<Ctl>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let Some(expected) = ctl.cfg.strata.client_api_key.as_deref().filter(|k| !k.is_empty()) else {
        return next.run(req).await;
    };
    let given = crate::api::bearer(req.headers());
    match given {
        Some(k) if crate::api::keys_match(k, expected) => next.run(req).await,
        _ => {
            warn!("Strata port: rejected {} {}: missing or wrong API key", req.method(), req.uri().path());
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
            // Every id Open WebUI lists, aliases and the image model included.
            let ids: Vec<String> = cached_models(&ctl).iter().filter_map(|m| m["id"].as_str().map(String::from)).collect();
            for id in ids {
                let status = ctl.strata_status(&id);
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

/// `%XX` escapes in a URL path segment, decoded (invalid ones are kept as they are).
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn oa_error(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": { "message": msg.to_string(), "type": "proxy_error" } }))).into_response()
}

/// The Strata models with llama.cpp-style residency, so Open WebUI can show "Loaded".
fn cached_models(ctl: &Ctl) -> Vec<Value> {
    let (cached, aliases, meta) = {
        let st = ctl.state();
        (st.cache.strata_models.clone(), st.cache.strata_aliases.clone(), st.cache.strata_meta.clone())
    };
    let sc = ctl.sc();
    // The configured models and found presets, with Strata's own metadata
    // where we've seen it (context size, image input), under their own ids;
    // each followed by its aliases and image model.
    let mut list = Vec::new();
    for m in &sc.models {
        let served = m.served();
        // Its own entry from when it last ran, else the one of its served model.
        let own = meta.get(&m.id).or_else(|| m.name.as_ref().and_then(|n| meta.get(n)));
        let mut e = match own.or_else(|| cached.iter().find(|e| e["id"] == served)) {
            Some(e) => {
                let mut e = e.clone();
                e["id"] = json!(m.id);
                e
            }
            None => json!({ "id": m.id, "object": "model", "created": 0, "owned_by": "strata" }),
        };
        // Open WebUI shows `name`: the preset's own name, spaces and all.
        if let Some(n) = &m.name {
            e["name"] = json!(n);
        }
        list.push(e);
        // Listed once, under the first model that serves this id.
        if sc.models_serving(served).next().is_some_and(|f| f.id == m.id) {
            list.extend(
                cached
                    .iter()
                    .filter(|e| e["id"].as_str().and_then(|id| aliases.get(id)).is_some_and(|of| of == served))
                    .cloned(),
            );
        }
    }
    for m in &mut list {
        let status = m["id"].as_str().map(|id| ctl.strata_status(id)).unwrap_or("unloaded");
        m["loaded"] = json!(status == "loaded");
        m["status"] = json!({ "value": status });
    }
    list
}

/// llama.cpp router API: POST /models/unload {"model"} and /models/load {"model"}.
async fn model_control(ctl: Ctl, action: &str, body: &Bytes) -> Response {
    let model = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["model"].as_str().map(|m| ctl.strata_canonical(m)));
    match action {
        "unload" => {
            // Mark it ejected (the eject-suspend logic then stops Strata and
            // suspends the PC) and, with unload_on_eject, let Strata free the GPU.
            let was = ctl.state().strata_loaded.clone();
            ctl.mark_strata_unloaded(model.as_deref());
            ctl.after_eject();
            if was.is_some() && ctl.state().strata_loaded.is_none() {
                tokio::spawn(async move { ctl.strata_unload_model(was.as_deref()).await });
            }
        }
        _ => {
            if let Some(resp) = unknown_model(&ctl, model.as_deref()) {
                return resp;
            }
            // Same as a preheat: start (or switch to) the model and load it.
            // Asking for a model cancels a pending sleep from an Eject.
            drop(ctl.activity(Some(Backend::Strata)));
            tokio::spawn(async move {
                if let Err(e) = ctl.ensure_ready(Backend::Strata, model.as_deref()).await {
                    warn!("load request failed: {e:#}");
                }
            });
        }
    }
    Json(json!({ "success": true })).into_response()
}

/// Client headers to pass to Strata. The proxy's own client key is never
/// passed on; Strata's key, if configured, is added by strata_forward.
fn upstream_headers(ctl: &Ctl, headers: &HeaderMap) -> HeaderMap {
    let mut h = forward_headers_except(headers, ctl.cfg.strata.client_api_key.as_deref());
    // The proxy calls Strata as a server, not as a web page: a browser's Origin
    // passed on would make Strata 0.2 (without a key) refuse the request as a
    // cross-site one (403). The proxy's own client key guards its port instead.
    h.remove("origin");
    h
}

/// Open WebUI's Ollama-only model parameters that Strata knows by another name.
/// Open WebUI passes every parameter it doesn't map itself to an OpenAI
/// connection as-is; Strata ignores names it doesn't know, so without this a
/// model's "Think" switch or "num_predict" would silently do nothing:
/// - `think`: false = no thinking (`reasoning_effort: "none"`), a level
///   ("low", "medium", "high") = that effort, true = the model's default;
/// - `num_predict` = `max_tokens` (-1 or -2: no limit).
///
/// (`repeat_penalty`, `repeat_last_n`, `top_k`, `min_p`, `seed`, `stop`, …
/// Strata reads under Open WebUI's names already.) A field the request has in
/// Strata's own name wins. Returns whether anything changed, and the Think
/// switch (Some(true) = on: a model default that turns thinking off must not
/// override it).
pub(crate) fn ollama_style(obj: &mut serde_json::Map<String, Value>, path: &str) -> (bool, Option<bool>) {
    let chat = path.ends_with("/chat/completions");
    let mut changed = false;
    let mut think_on = None;
    if let Some(think) = obj.remove("think") {
        changed = true;
        think_on = Some(!matches!(&think, Value::Bool(false)) && think != "false");
        let effort = match &think {
            Value::Bool(false) => Some(json!("none")),
            Value::String(s) if !s.trim().is_empty() && !matches!(s.trim(), "true" | "false") => Some(json!(s.trim())),
            Value::String(s) if s.trim() == "false" => Some(json!("none")),
            _ => None,
        };
        let has_effort = obj.get("reasoning_effort").is_some_and(|v| !v.is_null() && v != "");
        if let Some(effort) = effort.filter(|_| chat && !has_effort) {
            obj.insert("reasoning_effort".into(), effort);
        }
    }
    if let Some(n) = obj.remove("num_predict") {
        changed = true;
        let has_max = ["max_tokens", "max_completion_tokens"].iter().any(|k| obj.get(*k).is_some_and(|v| !v.is_null()));
        if let Some(n) = n.as_i64().filter(|n| *n > 0 && !has_max && (chat || path.ends_with("/completions"))) {
            obj.insert("max_tokens".into(), json!(n));
        }
    }
    (changed, think_on)
}

/// A model default that switches thinking off: `reasoning_effort` "none" (or
/// another word for off), or `chat_template_kwargs.enable_thinking: false`.
pub(crate) fn turns_thinking_off(key: &str, v: &Value) -> bool {
    match key {
        "reasoning_effort" => {
            v == &Value::Bool(false)
                || v.as_str().is_some_and(|s| matches!(s.trim().to_lowercase().as_str(), "none" | "off" | "minimal" | "disabled" | "false"))
        }
        "enable_thinking" => v == &Value::Bool(false),
        _ => false,
    }
}

/// Proxy-side request options for Strata, like Ollama has them:
/// - `drop_params` are removed;
/// - `keep_alive` (Ollama-style; Strata doesn't know it) is taken out and
///   applied by the proxy: 0 = ejected after this request, -1 = never idle-
///   ejected, a duration = idle-ejected after that long;
/// - Ollama-only parameter names are translated (`ollama_style`);
/// - the model's configured `params` are added where the request has none
///   (one level deep for objects such as `chat_template_kwargs`).
///
/// The body is re-encoded only when something changed.
fn prepare_body(ctl: &Ctl, path: &str, model: Option<&str>, body: Bytes, parsed: Option<Value>) -> (Bytes, Option<KeepAlive>) {
    let Some(Value::Object(mut obj)) = parsed else {
        return (body, None);
    };
    let mut changed = false;
    for p in &ctl.cfg.strata.drop_params {
        changed |= obj.remove(p).is_some();
    }
    let keep = obj.remove("keep_alive").map(|v| {
        changed = true;
        let k = KeepAlive::parse(&v);
        if k.is_none() {
            warn!("ignoring keep_alive {v} on a Strata request (use e.g. \"30m\", 0 or -1)");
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
    let sc = ctl.sc();
    if let Some(defaults) = model.filter(|_| generates).and_then(|m| sc.params_for(m)) {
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

/// Reject ids that are neither configured nor a found preset.
fn unknown_model(ctl: &Ctl, model: Option<&str>) -> Option<Response> {
    let m = model?;
    ctl.sc().model(m).is_none().then(|| {
        oa_error(StatusCode::NOT_FOUND, format!("unknown Strata model '{m}' (known: {})", ctl.strata_ids().join(", ")))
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
    // not something Strata does; never wake the PC for them.
    if !read_only && (path == "/models" || path == "/v1/models") {
        return oa_error(
            StatusCode::NOT_IMPLEMENTED,
            format!(
                "Strata models can't be downloaded or deleted from Open WebUI: save a preset on {} with \
                 `strata launch`; it appears here after the next wake. (Ollama models can be pulled from Open WebUI.)",
                ctl.cfg.pc.name
            ),
        );
    }
    if read_only {
        if path == "/v1/models" || path == "/models" {
            return Json(json!({ "object": "list", "data": cached_models(&ctl) })).into_response();
        }
        if let Some(id) = path.strip_prefix("/v1/models/").or(path.strip_prefix("/models/")) {
            let id = percent_decode(id); // old links may name a preset with spaces: "Big%20128K"
            let canon = ctl.strata_canonical(&id);
            return match cached_models(&ctl).into_iter().find(|m| m["id"] == id.as_str() || m["id"] == canon.as_str()) {
                Some(m) => Json(m).into_response(),
                None => oa_error(StatusCode::NOT_FOUND, format!("model '{id}' not found")),
            };
        }
        if path.is_empty() || method == Method::OPTIONS {
            return "switchyard: Strata OpenAI API at /v1".into_response();
        }
        // Other reads are answered only while Strata runs; they never wake the PC.
        if !ctl.state().strata_up {
            return oa_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} is asleep", ctl.cfg.pc.name));
        }
        return match ctl.strata_read(method, path_q, upstream_headers(&ctl, &headers)).await {
            Ok(r) => relay(r, None),
            Err(e) => oa_error(StatusCode::BAD_GATEWAY, format!("Strata request failed: {e}")),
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
    // The body keeps the id as sent; the proxy tracks the model it stands for.
    let model = parsed.as_ref().and_then(|v| v["model"].as_str()).map(|m| ctl.strata_canonical(m));
    let streaming = parsed.as_ref().and_then(|v| v["stream"].as_bool()).unwrap_or(false);
    if let Some(resp) = unknown_model(&ctl, model.as_deref()) {
        return resp;
    }
    let (body, keep_alive) = prepare_body(&ctl, path, model.as_deref(), body, parsed);
    let fwd = upstream_headers(&ctl, &headers);
    // keep_alive applies once the model is ready (a model switch resets it);
    // 0 marks the model as ejected when this request's response has ended.
    let apply_keep = {
        let ctl = ctl.clone();
        let model = model.clone();
        move || match keep_alive {
            Some(KeepAlive::Unload) => Some(OnDrop::new(move || {
                let was = ctl.state().strata_loaded.clone();
                ctl.mark_strata_unloaded(model.as_deref());
                // Only if this request's model was the loaded one (it is now ejected).
                if was.is_some() && ctl.state().strata_loaded.is_none() {
                    tokio::spawn(async move { ctl.strata_unload_model(was.as_deref()).await });
                }
            })),
            Some(k) => {
                ctl.set_strata_keep_alive(k);
                None
            }
            None => None,
        }
    };
    // Subscribe before anything else, so no progress line is missed.
    let progress_rx = ctl.subscribe();
    let guard = ctl.activity(Some(Backend::Strata));

    // Streaming chats always go through the progress path: even when Strata
    // looks ready it may answer 503 for a while (its engine restarting).
    // The Responses API gets the same treatment: Open WebUI passes a
    // chat-completions chunk (one without a `type` field) through its
    // Responses converter untouched, so the same reasoning_content chunks
    // show as thinking there too.
    let responses = path.ends_with("/responses");
    let show_progress = streaming && (path.ends_with("/chat/completions") || responses) && ctl.cfg.ui.stream_wake_progress;

    if !show_progress {
        if let Err(e) = ctl.ensure_ready(Backend::Strata, model.as_deref()).await {
            warn!("{e:#}");
            return oa_error(StatusCode::SERVICE_UNAVAILABLE, format!("{} not available: {e:#}", ctl.cfg.pc.name));
        }
        let after = apply_keep();
        let up = ctl.upstream(Backend::Strata);
        return match ctl.strata_forward(method, path_q, fwd, body).await {
            Ok(r) => relay_keep(r, (guard, after, up)),
            Err(e) => oa_error(StatusCode::BAD_GATEWAY, format!("Strata request failed: {e}")),
        };
    }

    // Streaming chat while the PC/Strata isn't ready: emit the wake progress as
    // `reasoning_content` chunks (Open WebUI shows them as thinking), then relay
    // Strata's own SSE stream untouched.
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
            relay_progress(progress_rx, ctl.ensure_ready(Backend::Strata, model.as_deref()), &tx, &progress).await;
        if let Err(e) = ready {
            let _ = tx.send(Ok(error(format!("{} not available: {e:#}", ctl.cfg.pc.name)))).await;
            return;
        }
        if tx.is_closed() {
            return; // the client left during the wake; don't start a generation nobody reads
        }
        let after = apply_keep();
        let up = ctl.upstream(Backend::Strata);
        // Covers Strata's 503s (engine restarting, GPU busy) as a visible step too.
        let (sent, _, n2) = relay_progress(
            progress_rx,
            ctl.strata_forward(method, &path_q, fwd, body),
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
                let _ = tx.send(Ok(error(format!("Strata request failed: {e}")))).await;
                return;
            }
        };
        pipe(resp, &tx, error).await;
    });
    streamed("text/event-stream", rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(v: Value, path: &str) -> Value {
        let Value::Object(mut o) = v else { unreachable!() };
        ollama_style(&mut o, path);
        Value::Object(o)
    }

    #[test]
    fn model_ids_in_paths_are_decoded() {
        assert_eq!(percent_decode("Big%20128K"), "Big 128K");
        assert_eq!(percent_decode("qwen3%3A8b"), "qwen3:8b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%zz%4"), "bad%zz%4");
        assert_eq!(percent_decode("%C3%A9"), "é");
    }

    #[test]
    fn thinking_off_defaults_recognised() {
        assert!(turns_thinking_off("reasoning_effort", &json!("none")));
        assert!(turns_thinking_off("reasoning_effort", &json!("Off")));
        assert!(turns_thinking_off("enable_thinking", &json!(false)));
        assert!(!turns_thinking_off("reasoning_effort", &json!("low")));
        assert!(!turns_thinking_off("enable_thinking", &json!(true)));
        assert!(!turns_thinking_off("temperature", &json!(0)));
    }

    #[test]
    fn ollama_only_params_translated() {
        let c = "/v1/chat/completions";
        assert_eq!(tr(json!({"think": false}), c), json!({"reasoning_effort": "none"}));
        assert_eq!(tr(json!({"think": "high"}), c), json!({"reasoning_effort": "high"}));
        assert_eq!(tr(json!({"think": true}), c), json!({}));
        assert_eq!(tr(json!({"think": false, "reasoning_effort": "low"}), c), json!({"reasoning_effort": "low"}));
        assert_eq!(tr(json!({"num_predict": 256}), c), json!({"max_tokens": 256}));
        assert_eq!(tr(json!({"num_predict": -1}), c), json!({}));
        assert_eq!(tr(json!({"num_predict": 256, "max_tokens": 10}), c), json!({"max_tokens": 10}));
        assert_eq!(tr(json!({"num_predict": 99}), "/v1/completions"), json!({"max_tokens": 99}));
        // the Responses API names these differently: just drop them
        assert_eq!(tr(json!({"think": false, "num_predict": 5}), "/v1/responses"), json!({}));
        let same = json!({"top_k": 20, "repeat_penalty": 1.1, "min_p": 0.05, "seed": 1, "logit_bias": {"5": -100}});
        assert_eq!(tr(same.clone(), c), same);
    }
}
