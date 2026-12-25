#!/usr/bin/env python3
"""Simulated AI PC for end-to-end testing of switchyard.

- UDP :17009     receives Wake-on-LAN; a valid magic packet "wakes" the PC
- TCP :17022     stands in for sshd; only open while awake (the proxy's probe port)
- HTTP :17000    control: POST /ctl/{ollama,strata}/{start,stop}, POST /ctl/suspend
- HTTP :17434    mock Ollama (only while its "service" runs)
- HTTP :17080    mock Strata, OpenAI-compatible (only while its "service" runs)
- HTTP :17081    mock Basalt, router-style (only while its "service" runs)
"""
import json, socket, threading, time, sys
_dumps = json.dumps
json.dumps = lambda o, **k: _dumps(o, separators=(",", ":"))
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MAC = bytes.fromhex("aabbccddeeff")
OLLAMA_MODEL = "qwen3.8-flash-next-coder:latest"
STRATA_MODEL = "qwen3.8-flash-next"
EMBED_MODEL = "nomic-embed-text:latest"
TRAIN_CTX = 65536
state = {"awake": False, "loaded": set(), "strata_model": STRATA_MODEL,
         "ctx": {}, "ollama_loads": 0, "pulled": [],
         "strata_mode": "v02", "strata_is_loaded": False, "strata_loads": 0, "strata_unloads": 0,
         "strata_token": 0, "strata_profile": None,
         "basalt_loaded": set(), "basalt_loads": 0, "basalt_unloads": 0,
         "ollama_gen": {}}
BASALT_MODELS = {"qwen4": 262144, "deepseek": 1048576}   # alias -> context (its config file lists the same)
BASALT_KEY = "e2e-basalt-key"
UNLOAD_SECS = 3   # like Ollama: an eject is answered at once, the model unloads in the background
# Strata 0.2 profiles (`strata runtime start --profile NAME`) and the model each serves
STRATA_PROFILES = {"flash": "qwen3.8-flash-next", "launch-coder": "qwen3.8-flash-next-coder", "failing": "qwen-failing",
                   # two `strata launch` presets of the same model (64K and 128K context)
                   "launch-big-64k": "qwen3.6-35b-a3b", "launch-big-128k": "qwen3.6-35b-a3b"}
# Like Strata 0.2.3: each launch keeps the API key it made, so presets can have different keys
PROFILE_CTX = {"launch-big-64k": 65536}   # the context each profile serves with (default 131072)
STRATA_KEYS = {"launch-coder": "e2e-coder-key", "badkey": "a-key-the-proxy-does-not-have", "launch-big-128k": "big-key"}
running = set()   # services "running" (Strata 0.2 listens only once its model is loaded)
STRATA_LOAD_SECS = 3   # simulated weight loading after Strata starts
servers = {}
log = lambda *a: print("[mock-pc]", *a, flush=True)


class Quiet(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(n) or b"{}") if n else {}
    def send_json(self, obj, code=200):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.send_header("Connection", "close"); self.close_connection = True
        self.end_headers()
        self.wfile.write(b)
    def stream(self, ctype, chunks, delay=0.02, alive=lambda: True):
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close"); self.close_connection = True
        self.end_headers()
        for c in chunks:
            if not alive():
                log("stream cut off: the service stopped")
                self.wfile.flush(); return   # like a killed server: no end of the stream
            data = c.encode()
            self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
            self.wfile.flush()
            time.sleep(delay)
        self.wfile.write(b"0\r\n\r\n")


class Ollama(Quiet):
    def do_GET(self):
        if self.path == "/api/version":
            return self.send_json({"version": "0.12.6"})
        if self.path == "/api/tags":
            names = [OLLAMA_MODEL, EMBED_MODEL] + state["pulled"]
            return self.send_json({"models": [{"name": n, "model": n,
                "modified_at": "2026-10-01T00:00:00Z", "size": 1, "digest": "abc-" + n,
                "details": {"family": "qwen"}} for n in names]})
        if self.path == "/api/ps":
            return self.send_json({"models": [{"name": m, "model": m, "size": 1, "digest": "abc",
                "expires_at": "2026-10-18T12:00:00Z", "size_vram": 1,
                "context_length": state["ctx"].get(m, 4096)} for m in state["loaded"]]})
        self.send_json({"error": "nope"}, 404)

    def do_POST(self):
        req = self.body()
        m = req.get("model", "")
        if ":" not in m: m += ":latest"
        if self.path == "/api/show":
            caps = ["embedding"] if "embed" in m else ["completion", "tools"]
            return self.send_json({"modelfile": "FROM x", "details": {"family": "qwen"}, "capabilities": caps})
        if self.path == "/api/embed":
            state["loaded"].add(m)
            return self.send_json({"model": m, "embeddings": [[0.1, 0.2, 0.3]]})
        if self.path == "/api/pull":
            state["pulled"].append(m)
            return self.stream("application/x-ndjson", [json.dumps({"status": "pulling manifest"}) + "\n",
                                                         json.dumps({"status": "success"}) + "\n"])
        if self.path in ("/api/generate", "/api/chat"):
            empty = not req.get("prompt") and not req.get("messages")
            ka_zero = req.get("keep_alive") in (0, "0", "0s", "0m")
            # Like Ollama: only an *empty* request with keep_alive 0 is an unload
            # (returns at once, loads nothing); otherwise 0 = unload after the reply.
            if empty and ka_zero:
                gen = state["ollama_gen"].get(m, 0)
                def gone():
                    if state["ollama_gen"].get(m, 0) == gen:   # not loaded again meanwhile
                        state["loaded"].discard(m); log("ollama unloaded", m)
                threading.Timer(UNLOAD_SECS, gone).start()
                return self.send_json({"model": m, "done": True, "done_reason": "unload"})
            # Like Ollama: a different num_ctx means loading the model again.
            # Like Ollama: num_ctx is capped to what the model was trained for.
            ctx = min((req.get("options") or {}).get("num_ctx", 4096), TRAIN_CTX)
            state["ollama_gen"][m] = state["ollama_gen"].get(m, 0) + 1
            if m not in state["loaded"] or state["ctx"].get(m) != ctx:
                state["ollama_loads"] += 1
                log("ollama loads", m, "with num_ctx", ctx)
            state["ctx"][m] = ctx
            state["loaded"].add(m)
            if empty:
                log("ollama loaded", m)
                return self.send_json({"model": m, "done": True, "done_reason": "load"})
            words = ["Hello", " from", " ollama"]
            if self.path == "/api/chat":
                lines = [json.dumps({"model": m, "message": {"role": "assistant", "content": w}, "done": False}) + "\n" for w in words]
            else:
                lines = [json.dumps({"model": m, "response": w, "done": False}) + "\n" for w in words]
            lines.append(json.dumps({"model": m, "done": True, "done_reason": "stop", "eval_count": 3}) + "\n")
            if ka_zero:
                state["loaded"].discard(m); log("ollama unloads after reply", m)
            if req.get("stream") is False:
                return self.send_json({"model": m, "message": {"role": "assistant", "content": "".join(words)}, "done": True,
                                       "x_headers": dict(self.headers)})
            return self.stream("application/x-ndjson", lines)
        self.send_json({"error": "nope"}, 404)


def load_secs():
    return state.get("load_secs", STRATA_LOAD_SECS)


def strata_loaded():
    """Is the model in memory?"""
    return state["strata_is_loaded"]


def strata_busy(handler):
    """Like Strata's 503s (engine restarting, GPU still in use): answers the next
    state["busy_left"] requests with a 503 and Retry-After: 1."""
    if state.get("busy_left", 0) <= 0:
        return False
    state["busy_left"] -= 1
    b = json.dumps({"error": {"type": "server_error", "message": "the GPU is in use by another program: 812 MiB of "
                    "VRAM free, the model needs 20000 (min_free_vram_mib)"}}).encode()
    handler.send_response(503)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Retry-After", "1")
    handler.send_header("Content-Length", str(len(b)))
    handler.send_header("Connection", "close"); handler.close_connection = True
    handler.end_headers()
    handler.wfile.write(b)
    return True


def strata_model_list():
    """Strata 0.2's GET /v1/models: the model (with its aliases under their own ids)
    while loaded or unloaded-but-listed, and its image model."""
    m = {"id": state["strata_model"], "object": "model", "status": {"value": "loaded" if strata_loaded() else "unloaded"},
         "meta": {"n_ctx": PROFILE_CTX.get(state.get("strata_profile"), 131072)}, "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]}}
    data = [m]
    if state.get("aliases"):
        m["aliases"] = ["coder-alias"]
        data.append({**m, "id": "coder-alias", "alias_of": state["strata_model"]})
        data.append({"id": "flux-mini", "object": "model", "status": {"value": "loaded"},
                     "architecture": {"input_modalities": ["text"], "output_modalities": ["image"]}})
    return data


def strata_autoload():
    """Strata 0.2: a request (or POST /v1/load) loads an unloaded model first."""
    if not state["strata_is_loaded"]:
        time.sleep(load_secs())
        state["strata_is_loaded"] = True
        state["strata_loads"] += 1
        log("strata loaded its model")


class Strata(Quiet):
    """Strata 0.2's server. Modes (state["strata_mode"]):
       v02       the port opens only once the model is loaded; /v1/load, /v1/unload;
                 an unloaded model loads with the next request
       lazy      with "lazy_load": listens at once, model unloaded until used"""
    def host_refused(self):
        # Strata 0.2 without an API key: DNS rebinding protection (IPs and localhost pass)
        if not state.get("host_check"):
            return False
        host = (self.headers.get("Host") or "").rsplit(":", 1)[0]
        # "strict": every name is refused (stands for a LAN name like "aipc.lan" in the tests)
        if host[:1].isdigit() or host == "" or (host == "localhost" and state.get("host_check") != "strict"):
            return False
        self.send_json({"error": {"type": "forbidden", "message":
            f"Host '{host}' is not allowed (DNS rebinding protection). Add it to \"allowed_hosts\" in the config "
            "or to STRATA_ALLOWED_HOSTS, or set an API key"}}, 403)
        return True

    def wrong_key(self):
        """Strata with a key: /v1/* needs it (Bearer or x-api-key); /health doesn't."""
        want = state.get("strata_key")
        if not want:
            return False
        auth = self.headers.get("Authorization") or ""
        given = auth[7:] if auth.lower().startswith("bearer ") else self.headers.get("x-api-key")
        if given == want:
            return False
        self.send_json({"error": {"type": "authentication_error", "message": "missing or wrong API key"}}, 401)
        return True

    def do_GET(self):
        if self.host_refused():
            return
        if self.path == "/health":
            return self.send_json({"status": "ok", "service": "strata", "model": state["strata_model"],
                                   "loaded": strata_loaded()})
        if self.wrong_key():
            return
        if self.path == "/v1/models":
            return self.send_json({"object": "list", "data": strata_model_list()})
        if self.path == "/props":
            if strata_busy(self):
                return
            return self.send_json({"default_generation_settings": {"n_ctx": 131072}})
        self.send_json({"error": "nope"}, 404)

    def do_POST(self):
        if self.host_refused():
            return
        req = self.body()
        if self.wrong_key():
            return
        if self.path in ("/v1/load", "/v1/unload"):
            if not (self.headers.get("Content-Type") or "").startswith("application/json"):
                return self.send_json({"error": {"message": "send application/json"}}, 415)
            if self.path == "/v1/load":
                if strata_busy(self):
                    return
                strata_autoload()
                return self.send_json({"status": "loaded"})
            was = state["strata_is_loaded"]
            state["strata_is_loaded"] = False
            state["strata_unloads"] += 1
            log("strata unloaded its model")
            return self.send_json({"status": "unloaded" if was else "not loaded"})
        if self.path == "/v1/images/generations":
            if req.get("model") != "flux-mini":
                return self.send_json({"error": {"message": "no image model"}}, 404)
            return self.send_json({"created": 1, "data": [{"b64_json": "iVBORw0KGgo="}]})
        if self.path == "/v1/responses":
            if strata_busy(self):
                return
            if not strata_loaded():
                state["silent_loads"] = state.get("silent_loads", 0) + 1   # a load the proxy didn't show
            strata_autoload()
            def ev(t, d):
                return "event: " + t + "\ndata: " + json.dumps(d) + "\n\n"
            if not req.get("stream"):
                return self.send_json({"id": "resp_1", "object": "response", "model": state["strata_model"],
                                       "status": "completed",
                                       "output": [{"type": "message", "role": "assistant",
                                                   "content": [{"type": "output_text", "text": "Hello from strata"}]}],
                                       "usage": {"input_tokens": 4, "output_tokens": 3}, "x_received": req,
                                       "x_headers": dict(self.headers)})
            out = [ev("response.created", {"type": "response.created", "response": {"id": "resp_1", "model": state["strata_model"], "status": "in_progress"}}),
                   ev("response.output_text.delta", {"type": "response.output_text.delta", "delta": "Hello", "output_index": 0, "item_id": "msg_1", "content_index": 0}),
                   ev("response.output_text.delta", {"type": "response.output_text.delta", "delta": " from strata", "output_index": 0, "item_id": "msg_1", "content_index": 0}),
                   ev("response.completed", {"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "usage": {"input_tokens": 4, "output_tokens": 3}}})]
            token = state["strata_token"]   # a stop or restart ends the answer, as killing the server does
            self.stream("text/event-stream", out, state.get("chunk_delay", 0.02),
                        alive=lambda: state["strata_token"] == token and "strata" in running)
            return
        if self.path != "/v1/chat/completions":
            return self.send_json({"error": "nope"}, 404)
        # like Strata: any model name is answered (with the model it serves)
        if strata_busy(self):
            return
        if not strata_loaded():
            state["silent_loads"] = state.get("silent_loads", 0) + 1   # a load the proxy didn't show
        strata_autoload()
        def chunk(delta, finish=None):
            return "data: " + json.dumps({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}) + "\n\n"
        if not req.get("stream"):
            return self.send_json({"model": state["strata_model"], "x_profile": state.get("strata_profile"),
                                   "choices": [{"message": {"role": "assistant", "content": "Hello from strata",
                                   "reasoning_content": "thinking"}, "finish_reason": "stop"}],
                                   "usage": {"prompt_tokens": 4, "completion_tokens": 3}, "x_received": req,
                                   "x_headers": dict(self.headers)})
        out = [chunk({"reasoning_content": "Let me think. "}), chunk({"content": "Hello"}), chunk({"content": " from strata"})]
        if req.get("tools"):
            out.append(chunk({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                                              "function": {"name": "get_time", "arguments": "{\"tz\":"}}]}))
            out.append(chunk({"tool_calls": [{"index": 0, "function": {"arguments": "\"UTC\"}"}}]}, "tool_calls"))
        else:
            out.append(chunk({}, "stop"))
        out.append("data: " + json.dumps({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3}}) + "\n\n")
        out.append("data: [DONE]\n\n")
        token = state["strata_token"]   # a stop or restart ends the answer, as killing the server does
        self.stream("text/event-stream", out, state.get("chunk_delay", 0.02),   # /ctl/slow: a long answer
                    alive=lambda: state["strata_token"] == token and "strata" in running)


def basalt_model_list():
    return [{"id": alias, "object": "model", "created": 0, "owned_by": "basalt",
             "status": {"value": "loaded" if alias in state["basalt_loaded"] else "unloaded"},
             "context_length": ctx, "meta": {"n_ctx": ctx},
             "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}}
            for alias, ctx in BASALT_MODELS.items()]


def basalt_swap(alias):
    """The router: one model loaded at a time (max-loaded-models: 1)."""
    if alias not in state["basalt_loaded"]:
        state["basalt_loaded"] = {alias}
        state["basalt_loads"] += 1
        log("basalt loaded", alias)


class Basalt(Quiet):
    """Basalt's server: a router over its config's models, with an API key."""
    def wrong_key(self):
        auth = self.headers.get("Authorization") or ""
        given = auth[7:] if auth.lower().startswith("bearer ") else self.headers.get("x-api-key")
        if given == BASALT_KEY:
            return False
        self.send_json({"error": {"type": "authentication_error", "message": "missing or wrong API key"}}, 401)
        return True

    def do_GET(self):
        if self.path == "/health":
            return self.send_json({"status": "ok", "service": "basalt", "api_key": True,
                                   "loaded": bool(state["basalt_loaded"]), "loading": False,
                                   "loaded_models": sorted(state["basalt_loaded"]),
                                   "model": next(iter(state["basalt_loaded"]), "qwen4")})
        if self.wrong_key():
            return
        if self.path == "/v1/models":
            return self.send_json({"object": "list", "data": basalt_model_list(), "models": basalt_model_list()})
        if self.path.startswith("/v1/models/"):
            alias = self.path.split("/v1/models/", 1)[1]
            row = next((m for m in basalt_model_list() if m["id"] == alias), None)
            return self.send_json(row) if row else self.send_json({"error": {"message": "model not found"}}, 404)
        if self.path == "/metrics":
            loaded = sorted(state["basalt_loaded"])
            return self.send_json({"live": {"tok_s": 41.2, "generated": 123}, "loaded_models": loaded,
                                   "queue_limits": {"waiting": 0}})
        if self.path == "/api/monitor":
            # One completed request (with timings, usage and draft numbers) and one
            # still generating (finished_at null), plus the queue's in_flight/capacity.
            return self.send_json({"requests": [
                {"id": "req_done", "path": "/v1/chat/completions", "model": "qwen4",
                 "started_at": "2026-12-25T10:00:00Z", "finished_at": "2026-12-25T10:00:04Z",
                 "state": "completed", "stream": False,
                 "usage": {"prompt_tokens": 12, "completion_tokens": 34, "total_tokens": 46,
                           "prompt_tokens_details": {"cached_tokens": 8},
                           "completion_tokens_details": {"reasoning_tokens": 5}},
                 "timings": {"prompt_n": 12, "prompt_ms": 90.0, "prompt_per_second": 133.3,
                             "predicted_n": 34, "predicted_ms": 1700.0, "predicted_per_second": 20.0,
                             "read_ms": 4.0, "read_per_second": 3000.0, "cache_n": 8,
                             "decode_windows": 2, "decode_window_tokens": 34,
                             "draft_n": 6, "draft_n_accepted": 4},
                 "wallclock_s": 4.0, "first_token_s": 0.35, "error": None, "http_status": 200},
                {"id": "req_gen", "path": "/v1/chat/completions", "model": "deepseek",
                 "started_at": "2026-12-25T10:01:00Z", "finished_at": None,
                 "state": "generating", "stream": True,
                 "usage": None, "timings": None,
                 "wallclock_s": None, "first_token_s": None, "error": None, "http_status": None}],
                "in_flight": 1, "capacity": 4})
        if self.path == "/slots":
            # One slot decoding (tok_s/ttft_s/ctx_used set), one idle.
            return self.send_json([{"is_processing": True, "state": "decoding",
                                    "tok_s": 20.0, "ttft_s": 0.35, "ctx_used": 1234, "draft_len": 4},
                                   {"is_processing": False, "state": "idle",
                                    "tok_s": None, "ttft_s": None, "ctx_used": 0, "draft_len": 0}])
        if self.path == "/v1/status":
            return self.send_json({"service": "basalt", "startup": {"state": "ready"}, "models": basalt_model_list()})
        self.send_json({"error": "nope"}, 404)

    def do_POST(self):
        req = self.body()
        if self.wrong_key():
            return
        if self.path in ("/v1/load", "/v1/unload"):
            if not (self.headers.get("Content-Type") or "").startswith("application/json"):
                return self.send_json({"error": {"message": "send application/json"}}, 415)
            alias = req.get("model")
            if alias is not None and alias not in BASALT_MODELS:
                return self.send_json({"error": {"message": "model not found"}}, 404)
            if self.path == "/v1/load":
                basalt_swap(alias or next(iter(BASALT_MODELS)))
                return self.send_json({"status": "loaded"})
            targets = {alias} if alias else set(state["basalt_loaded"])
            if targets & state["basalt_loaded"]:
                state["basalt_unloads"] += 1
            state["basalt_loaded"] -= targets
            log("basalt unloaded", ", ".join(sorted(targets)) or "(none)")
            return self.send_json({"status": "unloaded"})
        if self.path == "/v1/messages":
            alias = req.get("model") or "qwen4"
            if req.get("stream"):
                chunks = ['event: message_start\ndata: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"' + alias + '"}}\n\n',
                          'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello from basalt"}}\n\n',
                          'data: {"type":"message_stop"}\n\n']
                return self.stream("text/event-stream", chunks)
            basalt_swap(alias if alias in BASALT_MODELS else "qwen4")
            return self.send_json({"id": "msg_1", "type": "message", "role": "assistant", "model": alias,
                                   "content": [{"type": "text", "text": "Hello from basalt"}],
                                   "stop_reason": "end_turn", "usage": {"input_tokens": 4, "output_tokens": 3}})
        if self.path == "/v1/responses":
            alias = req.get("model") or "qwen4"
            if alias not in BASALT_MODELS:
                return self.send_json({"error": {"message": "model not found"}}, 404)
            basalt_swap(alias)
            def ev(t, d):
                return "event: " + t + "\ndata: " + json.dumps(d) + "\n\n"
            if not req.get("stream"):
                return self.send_json({"id": "resp_1", "object": "response", "model": alias, "status": "completed",
                                       "output": [{"type": "message", "role": "assistant",
                                                   "content": [{"type": "output_text", "text": "Hello from basalt"}]}],
                                       "usage": {"input_tokens": 4, "output_tokens": 3},
                                       "x_received": req, "x_headers": dict(self.headers)})
            out = [ev("response.created", {"type": "response.created", "response": {"id": "resp_1", "model": alias, "status": "in_progress"}}),
                   ev("response.output_text.delta", {"type": "response.output_text.delta", "delta": "Hello", "output_index": 0, "item_id": "msg_1", "content_index": 0}),
                   ev("response.output_text.delta", {"type": "response.output_text.delta", "delta": " from basalt", "output_index": 0, "item_id": "msg_1", "content_index": 0}),
                   ev("response.completed", {"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "usage": {"input_tokens": 4, "output_tokens": 3}}})]
            self.stream("text/event-stream", out)
            return
        if self.path != "/v1/chat/completions":
            return self.send_json({"error": "nope"}, 404)
        alias = req.get("model") or "qwen4"
        if alias not in BASALT_MODELS:
            return self.send_json({"error": {"message": "model not found"}}, 404)
        basalt_swap(alias)
        def chunk(delta, finish=None):
            return "data: " + json.dumps({"id": "chatcmpl-1", "object": "chat.completion.chunk", "model": alias,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}) + "\n\n"
        if not req.get("stream"):
            return self.send_json({"model": alias, "choices": [{"message": {"role": "assistant", "content": "Hello from basalt"},
                                    "finish_reason": "stop"}], "usage": {"prompt_tokens": 4, "completion_tokens": 3},
                                   "x_received": req, "x_headers": dict(self.headers)})
        out = [chunk({"reasoning_content": "Let me think. "}), chunk({"content": "Hello"}), chunk({"content": " from basalt"}), chunk({}, "stop"),
               "data: [DONE]\n\n"]
        self.stream("text/event-stream", out)


class Sshd:
    def __init__(self): self.sock = None
    def start(self):
        if self.sock: return
        s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", 17022)); s.listen(16); self.sock = s
        def acc():
            while True:
                try: c, _ = s.accept(); c.close()
                except OSError: return
        threading.Thread(target=acc, daemon=True).start()
    def stop(self):
        if self.sock:
            try: self.sock.shutdown(socket.SHUT_RDWR)
            except OSError: pass
            self.sock.close(); self.sock = None

sshd = Sshd()

def bind(name):
    cls, port = {"ollama": (Ollama, 17434), "strata": (Strata, 17080), "basalt": (Basalt, 17081)}[name]
    ThreadingHTTPServer.allow_reuse_address = True
    srv = ThreadingHTTPServer(("127.0.0.1", port), cls)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    servers[name] = srv


def start_service(name, model=None, profile=None):
    if name in running or not state["awake"]: return False
    if name == "strata" and profile:
        model = STRATA_PROFILES.get(profile, profile)
        state["strata_profile"] = profile
    elif name == "strata":
        state["strata_profile"] = None
    log("service started:", name, model or "", f"(profile {profile})" if profile else "")
    if name == "ollama":
        bind(name); running.add(name)
        return True
    if name == "basalt":
        # Basalt listens at once; models load through its router on demand.
        state["basalt_loaded"] = set()
        bind(name); running.add(name)
        return True
    state["strata_model"] = model or STRATA_MODEL
    state["strata_key"] = STRATA_KEYS.get(profile or model)
    state["strata_token"] += 1
    if model == "qwen-failing":
        # its server dies while loading (Strata's runtime then reports it failed)
        state["runtime_failed"] = profile
        return True
    running.add(name)
    mode = state["strata_mode"]
    if mode == "lazy":
        state["strata_is_loaded"] = False
        bind(name)
    else:
        # Strata 0.2: the server listens only once the engine has loaded the model
        state["strata_is_loaded"] = False
        token = state["strata_token"]
        def later():
            time.sleep(load_secs())
            if state["strata_token"] == token and "strata" in running and "strata" not in servers:
                state["strata_is_loaded"] = True
                state["strata_loads"] += 1
                bind("strata")
                log("strata listening (model loaded)")
        threading.Thread(target=later, daemon=True).start()
    return True


def stop_service(name, profile=None):
    if name == "strata" and profile and state.get("strata_profile") not in (None, profile):
        return  # `strata runtime stop --profile X` stops only X
    running.discard(name)
    if name == "strata":
        state["strata_token"] += 1
        state["strata_is_loaded"] = False
    srv = servers.pop(name, None)
    if srv: srv.shutdown(); srv.server_close(); log("service stopped:", name)
    if name == "ollama": state["loaded"].clear(); state["ctx"].clear()
    if name == "basalt": state["basalt_loaded"] = set()


def runtime_status(profile):
    """Like `strata runtime status --profile NAME --output json`."""
    if state.get("runtime_failed") == profile:
        return {"ok": False, "profile": profile, "state": "failed", "error": "server_exited",
                "engine_exit_code": 1, "exit_code": 1,
                "log_tail": "strata-q36: loading weights 1/3\nCUDA error: out of memory\n"}
    if "strata" in running and state.get("strata_profile") == profile:
        return {"ok": True, "profile": profile, "state": "ready" if "strata" in servers else "starting"}
    return {"ok": True, "profile": profile, "state": "stopped"}


class Control(Quiet):
    def do_POST(self):
        from urllib.parse import urlsplit, parse_qs
        u = urlsplit(self.path)
        parts = u.path.strip("/").split("/")
        query = {k: v[0] for k, v in parse_qs(u.query).items()}
        if parts == ["ctl", "suspend"]:
            for n in list(running) + list(servers): stop_service(n)
            state.pop("runtime_failed", None)
            state["awake"] = False; sshd.stop(); log("PC suspended")
            return self.send_json({"ok": True})
        if parts == ["ctl", "load_secs"]:
            state["load_secs"] = float(query.get("s", STRATA_LOAD_SECS))
            return self.send_json({"ok": True})
        if parts == ["ctl", "strata_mode"]:
            state["strata_mode"] = query.get("m", "v02")
            return self.send_json({"ok": True})
        if parts == ["ctl", "host_check"]:
            state["host_check"] = {"1": True, "strict": "strict"}.get(query.get("on"), False)
            return self.send_json({"ok": True})
        if parts == ["ctl", "strata_selfunload"]:
            # Strata unloading its model by itself ("idle_unload_s")
            state["strata_is_loaded"] = False; log("strata unloaded its model (idle)")
            return self.send_json({"ok": True})
        if parts == ["ctl", "slow"]:
            state["chunk_delay"] = float(query.get("s", "0.02"))
            return self.send_json({"ok": True})
        if parts == ["ctl", "aliases"]:
            state["aliases"] = query.get("on") == "1"
            return self.send_json({"ok": True})
        if parts == ["ctl", "busy"]:
            state["busy_left"] = int(query.get("n", "0"))
            return self.send_json({"ok": True})
        if parts == ["ctl", "expire"]:
            # Ollama unloading a model on its own (its keep_alive ran out)
            state["loaded"].clear(); state["ctx"].clear(); log("ollama keep_alive expired")
            return self.send_json({"ok": True})
        if parts == ["ctl", "blip"]:
            # brief network hiccup: the SSH port disappears for 1.5 s
            sshd.stop()
            threading.Timer(1.5, sshd.start).start()
            return self.send_json({"ok": True})
        if parts == ["ctl", "strata_restart"]:
            # Strata's server goes away for a while (its engine restarting, or too
            # busy to accept connections) while its runtime stays live
            secs = float(query.get("secs", "5"))
            srv = servers.pop("strata", None)
            if srv: srv.shutdown(); srv.server_close(); log(f"strata server away for {secs}s (runtime live)")
            def back():
                if "strata" in running and "strata" not in servers:
                    bind("strata"); log("strata server back")
            threading.Timer(secs, back).start()
            return self.send_json({"ok": True})
        if len(parts) == 3 and parts[0] == "ctl":
            if not state["awake"]: return self.send_json({"error": "asleep"}, 503)
            if parts[2] == "start" and parts[1] == "strata" and "strata" in running \
                    and query.get("profile") and state.get("strata_profile") == query.get("profile"):
                # Strata 0.2: `runtime start` refuses a profile whose runtime is live
                return self.send_json({"error": "this profile already has a live managed runtime"}, 409)
            if parts[2] == "start":
                start_service(parts[1], query.get("model"), query.get("profile"))
            else:
                stop_service(parts[1], query.get("profile"))
            return self.send_json({"ok": True})
        self.send_json({"error": "?"}, 404)
    def do_GET(self):
        from urllib.parse import urlsplit, parse_qs
        u = urlsplit(self.path)
        if u.path == "/ctl/runtime_status":
            return self.send_json(runtime_status(parse_qs(u.query).get("profile", [""])[0]))
        services = [n for n in ("ollama", "strata", "basalt") if n in running]
        self.send_json({"awake": state["awake"], "services": services, "loaded": list(state["loaded"]),
                        "ollama_loads": state["ollama_loads"],
                        "strata_model": state["strata_model"] if "strata" in running else None,
                        "strata_profile": state.get("strata_profile") if "strata" in running else None,
                        "strata_is_loaded": strata_loaded() if "strata" in running else False,
                        "strata_loads": state["strata_loads"], "strata_unloads": state["strata_unloads"],
                        "basalt_loaded": sorted(state["basalt_loaded"]) if "basalt" in running else [],
                        "basalt_loads": state["basalt_loads"], "basalt_unloads": state["basalt_unloads"],
                        "silent_loads": state.get("silent_loads", 0)})


def wol_listener():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", 17009))
    while True:
        data, _ = s.recvfrom(1024)
        if data == b"\xff" * 6 + MAC * 16 and not state["awake"] and not state.get("booting"):
            state["booting"] = True
            log("magic packet received, booting…")
            def boot():
                time.sleep(1.5); state["awake"] = True; sshd.start(); state["booting"] = False; log("PC awake")
            threading.Thread(target=boot, daemon=True).start()


if __name__ == "__main__":
    threading.Thread(target=wol_listener, daemon=True).start()
    ThreadingHTTPServer.allow_reuse_address = True
    log("asleep; waiting for magic packet")
    ThreadingHTTPServer(("127.0.0.1", 17000), Control).serve_forever()
