//! Tracks the AI PC's state and drives every transition: wake-on-LAN, starting and
//! stopping Ollama/Strata, loading models, and suspending the PC when idle.

use crate::config::{model_id, preset_profile, BasaltConfig, BasaltModel, Config, StrataConfig, StrataModel};
use crate::remote::{ExitError, Remote};
use crate::wol;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Ollama,
    Strata,
    Basalt,
}

impl Backend {
    fn idx(self) -> usize {
        self as usize
    }

    pub fn name(self) -> &'static str {
        match self {
            Backend::Ollama => "Ollama",
            Backend::Strata => "Strata",
            Backend::Basalt => "Basalt",
        }
    }
}

/// Held while a backend answers a request (until its response has been sent):
/// stopping that backend for a switch waits for it.
pub struct Upstream {
    ctl: Arc<Controller>,
    backend: Backend,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        let mut st = self.ctl.state();
        let n = &mut st.busy[self.backend.idx()];
        *n = n.saturating_sub(1);
    }
}

/// How long a switch waits for the other backend's running answers before stopping it anyway.
const SWITCH_WAIT_SECS: u64 = 600;

/// What a request needs from a backend.
#[derive(Clone, Default, Debug)]
pub struct Want {
    pub model: Option<String>,
    /// Ollama `options` from the request (num_ctx, num_gpu, …). The preload
    /// uses them too, so Ollama doesn't load the model twice.
    pub options: Option<Value>,
    /// Ollama `keep_alive` from the request, used for the preload as well.
    pub keep_alive: Option<Value>,
    /// May run next to Strata instead of stopping it: model management
    /// (pull, delete, …) and, with `embeddings_keep_strata`, embeddings.
    pub coexist: bool,
}

/// Ollama-style `keep_alive` on a Strata request (Strata itself has none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepAlive {
    /// 0: report the model as ejected right after this request.
    Unload,
    /// Negative: never report it as ejected for being idle.
    Forever,
    /// A duration: report it as ejected after this long unused.
    For(Duration),
}

impl KeepAlive {
    /// Parses Ollama's formats: a number of seconds, or a Go duration
    /// string ("30m", "1h30m", "90s", "-1", "0").
    pub fn parse(v: &Value) -> Option<KeepAlive> {
        let secs: f64 = match v {
            Value::Number(n) => n.as_f64()?,
            Value::String(s) => {
                let s = s.trim();
                if let Ok(n) = s.parse::<f64>() {
                    n
                } else if s.starts_with('-') {
                    -1.0
                } else {
                    let mut total = 0.0;
                    let mut num = String::new();
                    let mut chars = s.chars().peekable();
                    while let Some(c) = chars.next() {
                        if c.is_ascii_digit() || c == '.' {
                            num.push(c);
                            continue;
                        }
                        let mut unit = c.to_string();
                        while let Some(&n) = chars.peek() {
                            if n.is_ascii_alphabetic() || n == 'µ' {
                                unit.push(n);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        let n: f64 = num.parse().ok()?;
                        num.clear();
                        total += n * match unit.as_str() {
                            "h" => 3600.0,
                            "m" => 60.0,
                            "s" => 1.0,
                            "ms" => 0.001,
                            "us" | "µs" | "ns" => 0.0,
                            _ => return None,
                        };
                    }
                    if !num.is_empty() {
                        return None;
                    }
                    total
                }
            }
            _ => return None,
        };
        if secs.is_nan() {
            return None;
        }
        Some(if secs < 0.0 {
            KeepAlive::Forever
        } else if secs == 0.0 {
            KeepAlive::Unload
        } else {
            // Absurdly long (or infinite) means forever, as in Ollama.
            Duration::try_from_secs_f64(secs).map_or(KeepAlive::Forever, KeepAlive::For)
        })
    }
}

impl Want {
    pub fn model(model: Option<&str>) -> Self {
        Want { model: model.map(String::from), ..Default::default() }
    }

    /// The context size the request asks for (`options.num_ctx`).
    pub fn num_ctx(&self) -> Option<u64> {
        self.options.as_ref()?.get("num_ctx")?.as_u64()
    }
}

/// Progress lines ("Waking the AI PC…", "⏳ Loading model… 15s", "✓ …") are
/// broadcast to every request waiting on the PC, whoever started the operation.
pub type ProgressRx = tokio::sync::broadcast::Receiver<String>;

/// Everything worth keeping across restarts, so models can be listed while the PC sleeps.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
pub struct Cache {
    pub ollama_version: Option<String>,
    pub ollama_models: Vec<Value>,
    pub strata_models: Vec<Value>,
    pub show: HashMap<String, ShowEntry>,
    pub woken_by_proxy: bool,
    /// Per Ollama model: the `options` and `keep_alive` its last chat used, so a
    /// preheat loads it the way the next chat will (no reload on the first message).
    pub ollama_last_request: HashMap<String, Value>,
    /// Other ids a Strata server answers to, and the model each one belongs to:
    /// its aliases (`"alias_of"` in its /v1/models) and its image model.
    pub strata_aliases: HashMap<String, String>,
    /// `strata launch` presets found on the PC (`auto_presets`), kept so they
    /// are listed while it sleeps.
    pub strata_presets: Vec<FoundPreset>,
    /// Per profile: the served id and key from its run config, kept so a model
    /// can be started right after a wake.
    pub strata_run: HashMap<String, RunInfo>,
    /// Per Strata model (by its id in Open WebUI): the /v1/models entry its
    /// server gave last time it ran.
    pub strata_meta: HashMap<String, Value>,
    /// Basalt's /v1/models entries as its server gave them last (status stripped).
    pub basalt_models: Vec<Value>,
    /// Models found in Basalt's config file on the PC (`auto_discover`), kept
    /// so they are listed while it sleeps.
    pub basalt_presets: Vec<FoundBasalt>,
    /// Basalt's API key, read from its key file on the PC during discovery.
    pub basalt_api_key: Option<String>,
}

/// A model in Basalt's config file on the PC (`auto_discover`).
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct FoundBasalt {
    /// The alias Basalt reports (also its model id in Open WebUI, dashes for spaces).
    pub alias: String,
    /// `max-context` from its config entry.
    pub context: Option<u64>,
}

/// A `strata launch` preset the proxy can start (`auto_presets`).
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct FoundPreset {
    /// The preset's name: its model id in Open WebUI.
    pub name: String,
    /// Its profile (`launch-<slug>`), which `strata runtime` starts.
    pub profile: String,
}

/// What a profile's run config says about its server.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct RunInfo {
    /// The id its server reports in /v1/models.
    pub served: String,
    /// The API key it uses; None: no key.
    pub key: Option<String>,
}

/// What the proxy uses as `[strata]`: the configured models and the presets
/// found on the PC, each with the served id and key from its run config.
fn effective_strata(base: &StrataConfig, presets: &[FoundPreset], run: &HashMap<String, RunInfo>) -> StrataConfig {
    let mut sc = base.clone();
    let fill = |m: &mut StrataModel| {
        if let Some(r) = m.profile.as_ref().and_then(|p| run.get(p)) {
            m.served_id = Some(r.served.clone());
            m.key = r.key.clone();
        }
    };
    sc.models.iter_mut().for_each(fill);
    if !sc.auto_presets {
        return sc;
    }
    for p in presets {
        // A [[strata.models]] entry for the same preset (or id) wins.
        let id = crate::config::model_id(&p.name);
        if sc.models.iter().any(|m| m.id == id || m.profile.as_deref() == Some(p.profile.as_str())) {
            continue;
        }
        let mut m = StrataModel {
            name: (id != p.name).then(|| p.name.clone()),
            id,
            preset: None,
            profile: Some(p.profile.clone()),
            start_cmd: None,
            stop_cmd: None,
            params: Default::default(),
            idle_unload_secs: None,
            served_id: None,
            key: None,
            discovered: true,
        };
        fill(&mut m);
        sc.models.push(m);
    }
    sc
}

/// What the proxy uses as `[basalt]`: the configured models and the ones
/// found in Basalt's config file on the PC (`auto_discover`).
fn effective_basalt(base: &BasaltConfig, found: &[FoundBasalt]) -> BasaltConfig {
    let mut bc = base.clone();
    if !bc.auto_discover {
        return bc;
    }
    for f in found {
        let id = model_id(&f.alias);
        // A [[basalt.models]] entry for the same id (or alias) wins.
        if bc.models.iter().any(|m| m.id == id || m.served() == f.alias) {
            continue;
        }
        bc.models.push(BasaltModel {
            name: (id != f.alias).then(|| f.alias.clone()),
            id,
            params: Default::default(),
            idle_unload_secs: None,
            served_id: Some(f.alias.clone()),
            discovered: true,
            context: f.context,
        });
    }
    bc
}

/// Basalt's config file allows `//` line comments (outside strings).
fn strip_json_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_str = false;
    let mut esc = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push(n);
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// The models and server port in Basalt's config file: (`models`, `server.port`).
/// A model's alias is its entry's `alias`, else its file name without `.basalt`.
fn parse_basalt_config(text: &str) -> Option<(Vec<FoundBasalt>, Option<u64>)> {
    let v: Value = serde_json::from_str(&strip_json_comments(text)).ok()?;
    let entries = v.get("models")?.as_array()?;
    let mut found = Vec::new();
    for e in entries {
        let file = e.get("model").and_then(Value::as_str).unwrap_or_default();
        let stem = file
            .rsplit('/')
            .next()
            .unwrap_or(file)
            .strip_suffix(".basalt")
            .unwrap_or(file.rsplit('/').next().unwrap_or(file));
        let alias = e
            .get("alias")
            .and_then(Value::as_str)
            .filter(|a| !a.trim().is_empty())
            .map(|a| a.trim().to_string())
            .unwrap_or_else(|| stem.to_string());
        if alias.is_empty() {
            continue;
        }
        found.push(FoundBasalt { alias, context: e.get("max-context").and_then(Value::as_u64) });
    }
    let port = v.get("server").and_then(|s| s.get("port")).and_then(Value::as_u64);
    Some((found, port))
}

/// A start command's error saying the service already runs (Strata 0.2:
/// "this profile already has a live managed runtime", exit 6).
fn already_running(err: &str) -> bool {
    err.contains("already has a live managed runtime")
}

/// The id a Strata run config makes its server report: "model_name", else its
/// family's name (as Strata's own default_model_name).
fn served_name(run_config: &Value) -> String {
    if let Some(n) = run_config.get("model_name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
        return n.to_string();
    }
    match run_config.get("arch").and_then(Value::as_str) {
        Some("qwen35moe") => "qwen3.6-35b-a3b".into(),
        _ => "qwen3.8-flash-next".into(),
    }
}

/// The key in a Strata run config ("api_key": a key, "k1,k2", or a list); None: no key.
fn run_config_key(run_config: &Value) -> Option<String> {
    let first = match run_config.get("api_key")? {
        Value::String(s) => s.split(',').map(str::trim).find(|k| !k.is_empty())?.to_string(),
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::trim).find(|k| !k.is_empty())?.to_string(),
        _ => return None,
    };
    (!first.eq_ignore_ascii_case("none")).then_some(first)
}

/// The JSON object in a command's output (Strata's `--output json` prints one).
fn json_in(text: &str) -> Option<Value> {
    let (a, b) = (text.find('{')?, text.rfind('}')?);
    serde_json::from_str(text.get(a..=b)?).ok()
}

/// How often the Strata setup (presets, run configs) is read again while the PC is awake.
const PRESET_REFRESH: Duration = Duration::from_secs(600);

impl Cache {
    /// Forget everything cached about Ollama's models. Returns how many there were.
    pub fn forget_ollama(&mut self) -> usize {
        let n = self.ollama_models.len();
        self.ollama_models.clear();
        self.show.clear();
        self.ollama_last_request.clear();
        self.ollama_version = None;
        n
    }

    /// Forget everything cached about Strata's models. Returns how many there were.
    pub fn forget_strata(&mut self) -> usize {
        let n = self.strata_models.len() + self.strata_presets.len();
        self.strata_models.clear();
        self.strata_aliases.clear();
        self.strata_presets.clear();
        self.strata_run.clear();
        self.strata_meta.clear();
        n
    }

    /// Forget everything cached about Basalt's models. Returns how many there were.
    pub fn forget_basalt(&mut self) -> usize {
        let n = self.basalt_models.len() + self.basalt_presets.len();
        self.basalt_models.clear();
        self.basalt_presets.clear();
        self.basalt_api_key = None;
        n
    }
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
pub struct ShowEntry {
    pub digest: String,
    pub data: Value,
}

#[derive(Default)]
pub struct State {
    pub host_up: bool,
    pub ollama_up: bool,
    pub strata_up: bool,
    pub basalt_up: bool,
    /// Raw `models` array from Ollama's /api/ps.
    pub ollama_ps: Vec<Value>,
    /// Upstream id of the Strata model considered loaded.
    pub strata_loaded: Option<String>,
    /// Model whose Strata instance is running (started by us or detected).
    pub strata_running: Option<String>,
    /// Model ids the running Strata currently reports in /v1/models.
    pub strata_live: Vec<String>,
    pub strata_last_used: Option<Instant>,
    /// Basalt model ids (proxy ids) currently loaded in its router.
    pub basalt_loaded: Vec<String>,
    /// The Basalt model being loaded right now (shown as "loading").
    pub basalt_loading: Option<String>,
    pub basalt_last_used: Option<Instant>,
    /// keep_alive from the last Basalt request that set one (None = config).
    pub basalt_keep: Option<KeepAlive>,
    /// Last status Basalt reported per model id ("loaded"/"loading"/"unloaded"/"failed").
    pub basalt_statuses: HashMap<String, String>,
    pub inflight: usize,
    /// Since when nothing has been loaded and nothing is running.
    pub idle_since: Option<Instant>,
    pub phase: &'static str,
    /// The Strata model being started / loaded (shown as "loading" in the model list).
    pub strata_loading: Option<String>,
    /// The running Strata's model is in memory (per its /health, or it answered a request).
    pub strata_warm: bool,
    /// keep_alive from the last Strata request that set one (None = config).
    pub strata_keep: Option<KeepAlive>,
    /// Per Ollama model: (num_ctx requested, context_length Ollama reported).
    ctx_seen: HashMap<String, (u64, u64)>,
    /// Requests being answered by each backend right now (indexed by `Backend::idx`).
    busy: [usize; 3],
    /// The PC and services have been checked at least once since the proxy
    /// started; until then nothing counts as ready (the state is still filling in).
    checked: bool,
    /// When `auto_presets` last read the presets (None: not since the PC woke).
    last_discovery: Option<Instant>,
    /// When Basalt's config was last read (None: not since the PC woke).
    basalt_last_discovery: Option<Instant>,
    basalt_skipped: Vec<String>,
    /// Presets not listed, with the reason (logged when it changes).
    presets_skipped: Vec<String>,
    /// Ollama models ejected a moment ago. Ollama answers an eject at once and
    /// unloads in the background, so /api/ps lists them for a few more seconds;
    /// until they're gone they don't count as loaded.
    ollama_ejected: HashMap<String, Instant>,
    /// Set by an eject: suspend the PC at this time unless something new is loaded.
    pub eject_suspend_at: Option<Instant>,
    /// Set by `/proxy/keep-awake`: no auto-suspend at all (neither the idle one
    /// nor an eject's) until the PC sleeps or the countdown is resumed.
    pub keep_awake: bool,
    pub last_error: Option<String>,
    /// Counts errors, so a client can tell a new one from an old one with the same text.
    pub error_count: u64,
    pub cache: Cache,
    /// Consecutive failed health checks; state only flips to "down" after
    /// `DOWN_AFTER_FAILED_POLLS`, so one slow probe doesn't eject everything.
    host_fails: u32,
    ollama_fails: u32,
    strata_fails: u32,
    basalt_fails: u32,
}

/// What Strata's /health answered.
enum StrataProbe {
    Ready,
    /// Answers, but not 2xx (503 while its engine restarts, 404, …).
    Answering(u16),
    /// 401/403: the API key doesn't match.
    Unauthorized(u16),
    /// 403 from Strata's DNS-rebinding protection: the host name in [strata] url
    /// isn't one Strata answers to.
    HostRefused(String),
    /// No HTTP answer at all.
    Down(String),
    /// Something answers, but it is not Strata: Basalt defaults to the same
    /// port and lists its models as `"owned_by": "basalt"` (or the proxy
    /// knows Basalt runs on that port, so even a 401 is Basalt's).
    NotStrata,
}

/// What Basalt's /health answered.
enum BasaltProbe {
    Ready,
    /// Answers as Basalt, but not ready yet (503 while starting).
    Answering(u16),
    /// 401/403: the API key doesn't match.
    Unauthorized(u16),
    /// Refused for the Host name (Basalt's allowed-host guard).
    HostRefused(String),
    /// No HTTP answer at all.
    Down(String),
    /// Something answers on the port, but /health doesn't say basalt (e.g. Strata).
    NotBasalt,
}

/// Result of one readiness check while starting a service.
enum Wait {
    Up,
    /// Not answering yet, and why.
    Down(String),
}

/// What listens on a port on the PC.
enum PortDiag {
    NotListening(u16),
    Listening { addrs: Vec<String>, reachable: bool, port: u16, host: String },
    Unknown,
}

/// How often the newest service log line is shown while waiting.
const LOG_LINE_EVERY: Duration = Duration::from_secs(10);

/// How often a starting service is checked for having died.
const UNIT_CHECK_EVERY: Duration = Duration::from_secs(3);

/// How many consecutive failed polls mark the PC or a backend as down.
const DOWN_AFTER_FAILED_POLLS: u32 = 3;

/// How long an ejected Ollama model may still be listed in /api/ps while it unloads.
const EJECT_SETTLE: Duration = Duration::from_secs(120);

impl State {
    /// Is `name` an embedding-only model (per its cached /api/show capabilities)?
    fn is_embedding_model(&self, name: &str) -> bool {
        self.cache
            .show
            .get(&normalize_tag(name))
            .and_then(|e| e.data.get("capabilities"))
            .and_then(Value::as_array)
            .is_some_and(|caps| {
                caps.iter().any(|c| c == "embedding") && !caps.iter().any(|c| c == "completion")
            })
    }

    /// Take a fresh /api/ps list. Models ejected a moment ago that Ollama still
    /// lists (it unloads in the background) are left out.
    fn set_ollama_ps(&mut self, ps: Vec<Value>) {
        self.ollama_ejected.retain(|m, t| t.elapsed() < EJECT_SETTLE && ps_entry(&ps, m).is_some());
        let ejected = &self.ollama_ejected;
        self.ollama_ps = ps.into_iter().filter(|e| !ejected.keys().any(|m| ps_entry(std::slice::from_ref(e), m).is_some())).collect();
        self.update_idle();
    }

    /// Something Ollama holds that an eject should wait for: a loaded model
    /// other than a small embedding model (those are reloaded in seconds).
    fn ollama_holds_model(&self) -> bool {
        self.ollama_ps.iter().any(|m| {
            let name = m.get("name").or_else(|| m.get("model")).and_then(Value::as_str).unwrap_or("");
            !self.is_embedding_model(name)
        })
    }

    fn ollama_ready(&self, model: &str, num_ctx: Option<u64>) -> bool {
        ps_ready(&self.ollama_ps, model, num_ctx, self.ctx_seen.get(&normalize_tag(model)))
    }

    /// Does Ollama hold a model that competes with Strata for the GPU?
    /// Nothing loaded, or only small embedding models, doesn't.
    fn ollama_blocks_gpu(&self) -> bool {
        self.ollama_ps.iter().any(|m| {
            let name = m.get("name").or_else(|| m.get("model")).and_then(Value::as_str).unwrap_or("");
            !self.is_embedding_model(name)
        })
    }

    fn update_idle(&mut self) {
        let idle = self.host_up
            && self.ollama_ps.is_empty()
            && self.strata_loaded.is_none()
            && self.basalt_loaded.is_empty()
            && self.inflight == 0;
        if idle {
            if self.idle_since.is_none() {
                info!("no model loaded: idle timer started");
                self.idle_since = Some(Instant::now());
            }
        } else {
            self.idle_since = None;
        }
    }

    fn mark_down(&mut self) {
        if self.host_up {
            info!("the PC is asleep/offline: all models reported as ejected");
        }
        self.host_up = false;
        self.ollama_up = false;
        self.strata_up = false;
        self.basalt_up = false;
        self.ollama_ps.clear();
        self.strata_loaded = None;
        self.strata_running = None;
        self.strata_live.clear();
        self.basalt_loaded.clear();
        self.basalt_loading = None;
        self.basalt_keep = None;
        self.basalt_statuses.clear();
        self.idle_since = None;
        self.eject_suspend_at = None;
        self.strata_loading = None;
        self.strata_warm = false;
        self.strata_keep = None;
        self.ollama_ejected.clear();
        self.last_discovery = None;
        self.basalt_last_discovery = None;
        self.cache.woken_by_proxy = false;
        self.keep_awake = false;
        self.host_fails = 0;
        self.ollama_fails = 0;
        self.strata_fails = 0;
        self.basalt_fails = 0;
    }
}

pub struct Controller {
    pub cfg: Arc<Config>,
    /// For proxied requests: no overall timeout (generations stream for minutes).
    pub http: reqwest::Client,
    /// For health checks and metadata.
    probe: reqwest::Client,
    remote: Remote,
    st: Mutex<State>,
    /// Serialises every transition (wake, start/stop, load, suspend).
    transition: tokio::sync::Mutex<()>,
    cache_path: PathBuf,
    progress: tokio::sync::broadcast::Sender<String>,
    /// Only one cache write at a time (they share the temporary file).
    persist_lock: Mutex<()>,
    /// `[strata]` as used: the config plus the presets found on the PC.
    strata: std::sync::RwLock<Arc<StrataConfig>>,
    /// `[basalt]` as used: the config plus the models found on the PC.
    basalt: std::sync::RwLock<Arc<BasaltConfig>>,
}

/// Held for the lifetime of a proxied request; keeps the PC from being suspended.
pub struct Activity {
    ctl: Arc<Controller>,
    backend: Option<Backend>,
}

impl Drop for Activity {
    fn drop(&mut self) {
        let mut st = self.ctl.state();
        st.inflight = st.inflight.saturating_sub(1);
        if self.backend == Some(Backend::Strata) {
            st.strata_last_used = Some(Instant::now());
        }
        if self.backend == Some(Backend::Basalt) {
            st.basalt_last_used = Some(Instant::now());
        }
        st.update_idle();
    }
}

/// `llama3` → `llama3:latest`. Only a `:` in the last path part is a tag: in
/// `registry.local:5000/llama3` the `:` belongs to the registry's port.
pub fn normalize_tag(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    if last.contains(':') {
        name.to_string()
    } else {
        format!("{name}:latest")
    }
}

/// "45 s", "3 min", "1 h 5 min"
pub fn fmt_secs(s: u64) -> String {
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// The unit a start command starts, if it is a `systemctl [--user] start <unit>`
/// or a `systemd-run [--user] … --unit=<unit> …` command: `(user, unit)`. Lets
/// the proxy notice a service that dies while starting, instead of waiting for
/// its port until the timeout.
fn systemd_unit(cmd: &str) -> Option<(bool, String)> {
    let toks: Vec<&str> = cmd
        .split(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '|')
        .map(|t| t.trim_matches(|c| c == '\'' || c == '"'))
        .filter(|t| !t.is_empty())
        .collect();
    let named = |unit: &str| {
        let ok = unit.chars().all(|c| c.is_ascii_alphanumeric() || "@._-:\\".contains(c));
        ok.then(|| unit.to_string())
    };
    if let Some(i) = toks.iter().position(|t| *t == "systemctl" || t.ends_with("/systemctl")) {
        let rest = &toks[i + 1..];
        let user = rest.contains(&"--user");
        let s = rest.iter().position(|t| *t == "start" || *t == "restart")?;
        let unit = rest[s + 1..].iter().find(|t| !t.starts_with('-'))?;
        return named(unit).map(|u| (user, u));
    }
    // `systemd-run --unit=<unit>`: what the default Basalt start command runs.
    let i = toks.iter().position(|t| *t == "systemd-run" || t.ends_with("/systemd-run"))?;
    let rest = &toks[i + 1..];
    let user = rest.contains(&"--user");
    let unit = rest.iter().find_map(|t| t.strip_prefix("--unit="))?;
    named(unit).map(|u| (user, u))
}

/// What runs a service, so a start can notice it dying and show its log.
#[derive(Debug, Clone, PartialEq)]
pub enum Supervisor {
    /// `systemctl [--user] start <unit>`: unit state and journal.
    Systemd { user: bool, unit: String },
    /// A Strata 0.2 profile: `strata runtime status --profile NAME`.
    Profile(String),
    /// Any other command: only the port checks apply.
    Plain,
}

fn supervisor_of_cmd(cmd: &str) -> Supervisor {
    match systemd_unit(cmd) {
        Some((user, unit)) => Supervisor::Systemd { user, unit },
        None => Supervisor::Plain,
    }
}

/// The /api/ps entry for `model`.
fn ps_entry<'a>(ps: &'a [Value], model: &str) -> Option<&'a Value> {
    let want = normalize_tag(model);
    ps.iter().find(|m| {
        ["name", "model"]
            .iter()
            .filter_map(|k| m.get(*k).and_then(Value::as_str))
            .any(|n| normalize_tag(n) == want)
    })
}

/// Loaded, and with the context size the request asks for (if Ollama reports it).
/// Ollama caps num_ctx (to the model's trained context, at least 2048 for vision
/// models, …) and /api/ps reports the capped value, so `seen` holds what an
/// earlier load with this num_ctx actually got: (requested, reported).
fn ps_ready(ps: &[Value], model: &str, num_ctx: Option<u64>, seen: Option<&(u64, u64)>) -> bool {
    match ps_entry(ps, model) {
        None => false,
        Some(e) => match (num_ctx, e.get("context_length").and_then(Value::as_u64)) {
            (Some(want), Some(have)) => want == have || seen == Some(&(want, have)),
            _ => true,
        },
    }
}



impl Controller {
    pub fn new(cfg: Config) -> Result<Arc<Self>> {
        let remote = Remote::new(&cfg)?;
        let cache_path = cfg.data_dir.join("cache.json");
        let cache: Cache = std::fs::read(&cache_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        let probe = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()?;
        let mut st = State {
            phase: "idle",
            cache,
            ..Default::default()
        };
        // A disabled backend's models aren't listed; don't keep them either
        // (e.g. Ollama was uninstalled and turned off in the config).
        if !cfg.ollama.enabled {
            st.cache.forget_ollama();
        }
        if !cfg.strata.enabled {
            st.cache.forget_strata();
        }
        if !cfg.basalt.enabled {
            st.cache.forget_basalt();
        }
        let strata = std::sync::RwLock::new(Arc::new(effective_strata(&cfg.strata, &st.cache.strata_presets, &st.cache.strata_run)));
        let basalt = std::sync::RwLock::new(Arc::new(effective_basalt(&cfg.basalt, &st.cache.basalt_presets)));
        Ok(Arc::new(Self {
            strata,
            basalt,
            cfg: Arc::new(cfg),
            http,
            probe,
            remote,
            st: Mutex::new(st),
            transition: tokio::sync::Mutex::new(()),
            cache_path,
            progress: tokio::sync::broadcast::channel(256).0,
            persist_lock: Mutex::new(()),
        }))
    }

    /// `[strata]` as the proxy uses it now: the config's models plus the
    /// `strata launch` presets found on the PC (`auto_presets`).
    pub fn sc(&self) -> Arc<StrataConfig> {
        self.strata.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// `[basalt]` as the proxy uses it now: the config's models plus the ones
    /// found in Basalt's config file on the PC (`auto_discover`).
    pub fn bc(&self) -> Arc<BasaltConfig> {
        self.basalt.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Does the proxy need to read anything from the PC about Strata models?
    fn reads_strata_setup(&self) -> bool {
        let c = &self.cfg.strata;
        c.enabled && (c.auto_presets || c.models.iter().any(|m| m.profile.is_some()))
    }

    /// Read the Strata setup on the PC over SSH: with `auto_presets` the
    /// `strata launch` presets (each one the proxy can start is listed as a
    /// model; the others are logged with the reason), and for every model's
    /// profile its run config: the id its server reports and its API key.
    pub async fn read_strata_setup(&self) -> Result<()> {
        if !self.reads_strata_setup() {
            return Ok(());
        }
        let r = self.read_strata_setup_once().await;
        if r.is_err() {
            // e.g. SSH not quite up after a wake: try again in a minute, not in 10.
            self.state().last_discovery = Instant::now().checked_sub(PRESET_REFRESH - Duration::from_secs(60));
        }
        r
    }

    async fn read_strata_setup_once(&self) -> Result<()> {
        let base = &self.cfg.strata;
        self.state().last_discovery = Some(Instant::now());
        let cli = &base.cli;
        let list = if base.auto_presets { format!("{cli} launch --list-presets --output json; ") } else { String::new() };
        let out = self
            .remote
            .run(&format!("{list}echo '@@profiles@@'; {cli} profile list --output json"), Duration::from_secs(60))
            .await
            .context("reading the Strata setup")?;
        let (presets, profiles) = out.split_once("@@profiles@@").context("unexpected output from strata")?;
        let profiles = json_in(profiles)
            .and_then(|v| v.get("profiles").and_then(Value::as_array).cloned())
            .context("`strata profile list --output json` gave no list")?;
        let config_of = |profile: &str| {
            profiles
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(profile))
                .and_then(|r| r.get("source_config").and_then(Value::as_str))
                .map(String::from)
        };
        // A profile Strata lists but can't read (`{"id", "error"}`).
        let profile_error = |profile: &str| {
            profiles
                .iter()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(profile))
                .and_then(|r| r.get("error").and_then(Value::as_str))
                .map(String::from)
        };
        let mut skipped: Vec<String> = Vec::new();
        let mut wanted: Vec<(String, String)> = Vec::new(); // (profile, run config path)
        for m in &base.models {
            let Some(p) = m.profile.as_deref() else { continue };
            match (config_of(p), profile_error(p)) {
                (Some(c), _) => wanted.push((p.to_string(), c)),
                (None, Some(e)) => skipped.push(format!("{}: Strata can't read its profile {p}: {e}", m.id)),
                (None, None) => skipped.push(format!(
                    "{}: its profile {p} doesn't exist on the PC (start the preset once with `strata launch`)",
                    m.id
                )),
            }
        }
        let mut found = Vec::new();
        if base.auto_presets {
            let presets = json_in(presets)
                .and_then(|v| v.get("presets").and_then(Value::as_array).cloned())
                .context("`strata launch --list-presets --output json` gave no list (Strata 0.2.3 or newer needed)")?;
            let want_port = reqwest::Url::parse(&base.url).ok().and_then(|u| u.port_or_known_default());
            for p in &presets {
                let Some(name) = p.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()) else { continue };
                let profile = preset_profile(name);
                if base.models.iter().any(|m| m.id == crate::config::model_id(name) || m.profile.as_deref() == Some(profile.as_str())) {
                    continue; // configured: read above
                }
                let access = p.get("access").and_then(Value::as_str).unwrap_or("local");
                let port = p.get("port").and_then(Value::as_u64).map(|p| p as u16);
                let config = config_of(&profile);
                // "local" and "cloudflare" serve on 127.0.0.1 (Strata's access.host_for):
                // the proxy can't reach them; "lan" and "tailscale" serve on 0.0.0.0.
                let why = if matches!(access, "local" | "cloudflare") {
                    Some(format!(
                        "it serves on the PC only (Access \"{}\"): choose \"My local network\" in strata launch",
                        if access == "local" { "This computer only" } else { "Cloudflare tunnel" }
                    ))
                } else if port.is_some() && want_port.is_some() && port != want_port {
                    Some(format!("it serves on port {}, the proxy expects {} ([strata] url)", port.unwrap_or(0), want_port.unwrap_or(0)))
                } else if let (None, Some(e)) = (&config, profile_error(&profile)) {
                    Some(format!("Strata can't read its profile {profile}: {e}"))
                } else if config.is_none() {
                    Some(format!("it has never been started: run `strata launch --preset \"{name}\"` once (then stop it)"))
                } else {
                    None
                };
                match (why, config) {
                    (Some(why), _) => skipped.push(format!("{name}: {why}")),
                    (None, Some(c)) => {
                        wanted.push((profile.clone(), c));
                        found.push(FoundPreset { name: name.to_string(), profile });
                    }
                    (None, None) => {}
                }
            }
        }
        // Each profile's run config: the id its server reports and the key it uses.
        let mut run: HashMap<String, RunInfo> = HashMap::new();
        if !wanted.is_empty() {
            let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
            let script: Vec<String> =
                wanted.iter().enumerate().map(|(i, (_, path))| format!("echo '@@cfg {i}@@'; cat {} 2>/dev/null", quote(path))).collect();
            let text = self.remote.run(&(script.join("; ") + "; true"), Duration::from_secs(60)).await.context("reading run configs")?;
            let mut parts: HashMap<usize, &str> = HashMap::new();
            for chunk in text.split("@@cfg ").skip(1) {
                if let Some((i, rest)) = chunk.split_once("@@") {
                    if let Ok(i) = i.trim().parse() {
                        parts.insert(i, rest);
                    }
                }
            }
            for (i, (profile, path)) in wanted.into_iter().enumerate() {
                match parts.get(&i).and_then(|t| json_in(t)) {
                    Some(cfg) => {
                        run.insert(profile, RunInfo { served: served_name(&cfg), key: run_config_key(&cfg) });
                    }
                    None => {
                        found.retain(|f| f.profile != profile);
                        skipped.push(format!("{profile}: its run config {path} can't be read"));
                    }
                }
            }
        }
        self.apply_strata_setup(found, run, skipped);
        Ok(())
    }

    /// Use what was read from the PC (and log what changed).
    fn apply_strata_setup(&self, found: Vec<FoundPreset>, run: HashMap<String, RunInfo>, skipped: Vec<String>) {
        let changed = {
            let mut st = self.state();
            let changed = st.cache.strata_presets != found || st.cache.strata_run != run;
            if changed {
                st.cache.strata_presets = found.clone();
                st.cache.strata_run = run.clone();
            }
            if st.presets_skipped != skipped {
                for s in &skipped {
                    warn!("Strata model not usable: {s}");
                }
            }
            st.presets_skipped = skipped;
            changed
        };
        if !changed {
            return;
        }
        let sc = effective_strata(&self.cfg.strata, &found, &run);
        let listed: Vec<String> = sc.models.iter().filter(|m| m.discovered).map(|m| format!("{} ({})", m.id, m.served())).collect();
        if self.cfg.strata.auto_presets {
            info!("Strata presets listed as models: {}", if listed.is_empty() { "none".into() } else { listed.join(", ") });
        }
        if sc.models.iter().any(|m| m.key.is_some()) && self.cfg.strata.client_api_key.as_deref().is_none_or(str::is_empty) {
            warn!(
                "Strata serves with an API key but [strata] client_api_key is not set: the proxy's Strata port \
                 adds the key for anyone who can reach it"
            );
        }
        *self.strata.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(sc);
        self.persist();
    }

    /// Log a progress line and broadcast it to all waiting requests.
    pub fn say(&self, msg: impl Into<String>) {
        let msg = msg.into();
        info!("{msg}");
        let _ = self.progress.send(msg); // no listeners is fine
    }

    /// Subscribe to progress lines (do this before starting to wait).
    pub fn subscribe(&self) -> ProgressRx {
        self.progress.subscribe()
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn persist(&self) {
        let _one_at_a_time = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Snapshot after taking the lock, so the last writer saves the newest cache.
        let cache = self.state().cache.clone();
        let tmp = self.cache_path.with_extension("json.tmp");
        // It holds the Strata models' API keys: readable by the proxy only.
        let write = |b: Vec<u8>| -> std::io::Result<()> {
            use std::io::Write;
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            let mut f = o.open(&tmp)?;
            #[cfg(unix)]
            f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?; // an older file
            f.write_all(&b)
        };
        let res = serde_json::to_vec_pretty(&cache)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(write(b)?))
            .and_then(|_| Ok(std::fs::rename(&tmp, &self.cache_path)?));
        if let Err(e) = res {
            warn!("could not save cache: {e:#}");
        }
    }

    /// Count a request `backend` is answering, until the returned guard drops.
    pub fn upstream(self: &Arc<Self>, backend: Backend) -> Upstream {
        self.state().busy[backend.idx()] += 1;
        Upstream { ctl: self.clone(), backend }
    }

    /// With `finish_answers_before_switch`: before stopping `backend` to make
    /// room for another model, let the answers it is still streaming finish (a
    /// visible step), so a switch doesn't cut a reply off. Gives up after
    /// SWITCH_WAIT_SECS. Without it, the switch stops the backend at once.
    async fn let_answers_finish(&self, backend: Backend) {
        if !self.cfg.power.finish_answers_before_switch {
            return;
        }
        let n = self.state().busy[backend.idx()];
        if n == 0 {
            return;
        }
        let label = format!(
            "Waiting for {n} {} answer{} to finish first",
            backend.name(),
            if n == 1 { "" } else { "s" }
        );
        let wait = async {
            while self.state().busy[backend.idx()] > 0 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        };
        let r = self
            .step_limited(&label, Some(SWITCH_WAIT_SECS), async {
                tokio::time::timeout(Duration::from_secs(SWITCH_WAIT_SECS), wait)
                    .await
                    .map_err(|_| anyhow!("still running after {}; stopping {} anyway", fmt_secs(SWITCH_WAIT_SECS), backend.name()))
            })
            .await;
        if let Err(e) = r {
            warn!("{e:#}");
        }
    }

    pub fn activity(self: &Arc<Self>, backend: Option<Backend>) -> Activity {
        let mut st = self.state();
        st.inflight += 1;
        if st.eject_suspend_at.take().is_some() {
            drop(st);
            self.say("⏹ New request: cancelled the pending sleep from Eject");
            st = self.state();
        }
        if backend == Some(Backend::Strata) {
            st.strata_last_used = Some(Instant::now());
        }
        if backend == Some(Backend::Basalt) {
            st.basalt_last_used = Some(Instant::now());
        }
        st.update_idle();
        Activity {
            ctl: self.clone(),
            backend,
        }
    }

    // ---------------------------------------------------------------- models

    /// The Strata models: `[[strata.models]]`, then the presets found on the
    /// PC. The first is the default.
    pub fn strata_ids(&self) -> Vec<String> {
        self.sc().models.iter().map(|m| m.id.clone()).collect()
    }

    /// The Strata model an id stands for: an alias or the image model of a
    /// Strata server stands for that server's model; any other id for itself.
    pub fn strata_canonical(&self, id: &str) -> String {
        // A name with spaces (old chats, curl): the id it is listed under.
        if let Some(m) = self.sc().model(id) {
            return m.id.clone();
        }
        let (served, current) = {
            let st = self.state();
            let served = st.cache.strata_aliases.get(id).cloned();
            (served, st.strata_running.clone().or_else(|| st.strata_loaded.clone()))
        };
        let Some(served) = served else { return id.to_string() };
        // An alias names the id Strata reports; the model with that served id
        // (the running one first, when several presets serve the same model).
        let sc = self.sc();
        if sc.model(&served).is_some() {
            return served;
        }
        let first = sc.models_serving(&served).next().map(|m| m.id.clone());
        match current {
            Some(c) if sc.served(&c) == served => c,
            _ => first.unwrap_or(served),
        }
    }

    /// Is this a Strata model (as opposed to an Ollama one)? Its aliases count.
    pub fn is_strata_model(&self, id: &str) -> bool {
        let id = self.strata_canonical(id);
        self.cfg.strata.enabled && self.strata_ids().contains(&id)
    }

    /// Eject the Strata model (`model` = only if that one is loaded).
    pub fn mark_strata_unloaded(&self, model: Option<&str>) {
        let mut st = self.state();
        if model.is_some_and(|m| st.strata_loaded.as_deref() != Some(m)) {
            return;
        }
        if let Some(m) = st.strata_loaded.take() {
            info!("Strata model {m} ejected");
        }
        // The model is out of memory now: not "ready" any more until a load or
        // a /health probe says otherwise (a stale `strata_ready` would make a
        // preheat skip the reload it needs).
        st.strata_warm = false;
        st.update_idle();
    }

    /// Remember how a chat used an Ollama model (options, keep_alive) for later preheats.
    pub fn remember_ollama_request(&self, model: &str, options: Option<&Value>, keep_alive: Option<&Value>) {
        let entry = json!({ "options": options, "keep_alive": keep_alive });
        let changed = {
            let mut st = self.state();
            let key = normalize_tag(model);
            if st.cache.ollama_last_request.get(&key) == Some(&entry) {
                false
            } else {
                st.cache.ollama_last_request.insert(key, entry);
                true
            }
        };
        if changed {
            self.persist();
        }
    }

    /// What a preheat of `model` should ask for: its last chat's options and
    /// keep_alive, with `num_ctx` overridden when given.
    pub fn preheat_want(&self, model: &str, num_ctx: Option<u64>) -> Want {
        let last = self.state().cache.ollama_last_request.get(&normalize_tag(model)).cloned();
        let mut options = last.as_ref().and_then(|l| l.get("options")).filter(|o| o.is_object()).cloned();
        if let Some(n) = num_ctx {
            options.get_or_insert_with(|| json!({}))["num_ctx"] = json!(n);
        }
        Want {
            model: Some(model.to_string()),
            options,
            keep_alive: last.and_then(|l| l.get("keep_alive").cloned()).filter(|k| !k.is_null()),
            coexist: false,
        }
    }

    /// A Strata request carried an Ollama-style keep_alive.
    pub fn set_strata_keep_alive(&self, k: KeepAlive) {
        let mut st = self.state();
        if k != KeepAlive::Unload {
            st.strata_keep = Some(k);
        }
    }

    // --------------------------------------------------------------- basalt models

    /// The Basalt models: `[[basalt.models]]`, then the ones in Basalt's config on the PC.
    pub fn basalt_ids(&self) -> Vec<String> {
        self.bc().models.iter().map(|m| m.id.clone()).collect()
    }

    /// The proxy id Basalt's alias `id` stands for (spaces become dashes).
    pub fn basalt_canonical(&self, id: &str) -> String {
        self.bc().model(id).map(|m| m.id.clone()).unwrap_or_else(|| id.to_string())
    }

    /// Is this a Basalt model (as opposed to an Ollama/Strata one)?
    pub fn is_basalt_model(&self, id: &str) -> bool {
        let id = self.basalt_canonical(id);
        self.cfg.basalt.enabled && self.bc().models.iter().any(|m| m.id == id)
    }

    /// Basalt's API key as read from its key file on the PC (None: no key).
    fn basalt_key(&self) -> Option<String> {
        self.state().cache.basalt_api_key.clone().filter(|k| !k.trim().is_empty())
    }

    fn basalt_req(&self, client: &reqwest::Client, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let key = self.basalt_key();
        self.basalt_req_with(client, method, path, key.as_deref())
    }

    fn basalt_req_with(&self, client: &reqwest::Client, method: reqwest::Method, path: &str, key: Option<&str>) -> reqwest::RequestBuilder {
        let rb = client.request(method, format!("{}{}", self.cfg.basalt.url, path));
        match key {
            Some(k) => rb.bearer_auth(k),
            None => rb,
        }
    }

    /// Basalt uses the same auth as Strata: Bearer (added here) and x-api-key.
    fn basalt_auth(&self, headers: &mut reqwest::header::HeaderMap) {
        if let Some(k) = self.basalt_key() {
            headers.remove(reqwest::header::AUTHORIZATION);
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&k) {
                headers.insert("x-api-key", v);
            }
        }
    }

    /// Eject Basalt model(s): `model` = only that one (a proxy id), None = all loaded.
    pub fn mark_basalt_unloaded(&self, model: Option<&str>) {
        let mut st = self.state();
        match model {
            None => {
                if !st.basalt_loaded.is_empty() {
                    info!("Basalt models ejected: {}", st.basalt_loaded.join(", "));
                }
                st.basalt_loaded.clear();
            }
            Some(id) => {
                let before = st.basalt_loaded.len();
                st.basalt_loaded.retain(|m| m != id);
                if st.basalt_loaded.len() != before {
                    info!("Basalt model {id} ejected");
                }
            }
        }
        st.update_idle();
    }

    /// A Basalt request carried an Ollama-style keep_alive.
    pub fn set_basalt_keep_alive(&self, k: KeepAlive) {
        let mut st = self.state();
        if k != KeepAlive::Unload {
            st.basalt_keep = Some(k);
        }
    }

    /// llama.cpp-style residency for a Basalt model id: loaded / loading / unloaded.
    pub fn basalt_status(&self, id: &str) -> &'static str {
        let id = self.basalt_canonical(id);
        let st = self.state();
        if st.basalt_loading.as_deref() == Some(id.as_str()) {
            return "loading";
        }
        match st.basalt_statuses.get(&id).map(String::as_str) {
            Some("loading") => "loading",
            Some("loaded") => "loaded",
            _ if st.basalt_loaded.contains(&id) => "loaded",
            _ => "unloaded",
        }
    }

    // --------------------------------------------------------------- basalt discovery

    /// Does the proxy need to read Basalt's setup from the PC?
    fn reads_basalt_setup(&self) -> bool {
        let c = &self.cfg.basalt;
        c.enabled && (c.auto_discover || c.api_key_file.is_some())
    }

    /// Read Basalt's config file (models, port) and key file on the PC over SSH.
    pub async fn read_basalt_setup(&self) -> Result<()> {
        if !self.reads_basalt_setup() {
            return Ok(());
        }
        let r = self.read_basalt_setup_once().await;
        if r.is_err() {
            self.state().basalt_last_discovery = Instant::now().checked_sub(PRESET_REFRESH - Duration::from_secs(60));
        }
        r
    }

    async fn read_basalt_setup_once(&self) -> Result<()> {
        let base = &self.cfg.basalt;
        self.state().basalt_last_discovery = Some(Instant::now());
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let tilde = |s: &str| match s.strip_prefix("~/") {
            Some(rest) => format!("~/{}", quote(rest)),
            None => quote(s),
        };
        let mut script = format!("cat {}", tilde(&base.config_path));
        if base.api_key_file.is_some() {
            script.push_str(&format!("; echo '@@key@@'; cat {} 2>/dev/null; true", tilde(base.api_key_file.as_deref().unwrap())));
        }
        let out = self.remote.run(&script, Duration::from_secs(60)).await.context("reading Basalt's config")?;
        let (text, key_text) = match out.split_once("@@key@@") {
            Some((cfg, key)) => (cfg, Some(key)),
            None => (out.as_str(), None),
        };
        let (found, port) = parse_basalt_config(text).with_context(|| format!("{} gave no model list", base.config_path))?;
        let mut skipped = Vec::new();
        let mut found = found;
        if base.auto_discover {
            let want_port = reqwest::Url::parse(&base.url).ok().and_then(|u| u.port_or_known_default());
            if let (Some(p), Some(w)) = (port, want_port) {
                if p != w as u64 {
                    skipped.push(format!(
                        "{} serves on port {p}, the proxy expects {w} ([basalt] url)",
                        base.config_path
                    ));
                    found.clear();
                }
            }
        } else {
            found.clear();
        }
        let key = key_text.and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()).map(String::from));
        self.apply_basalt_setup(found, key, skipped);
        Ok(())
    }

    /// Use what was read from the PC (and log what changed).
    fn apply_basalt_setup(&self, found: Vec<FoundBasalt>, key: Option<String>, skipped: Vec<String>) {
        let changed = {
            let mut st = self.state();
            let key_changed = key.is_some() && st.cache.basalt_api_key != key;
            let changed = st.cache.basalt_presets != found || key_changed;
            if changed {
                st.cache.basalt_presets = found.clone();
                if key.is_some() {
                    st.cache.basalt_api_key = key.clone();
                }
            }
            if st.basalt_skipped != skipped {
                for s in &skipped {
                    warn!("Basalt model not usable: {s}");
                }
            }
            st.basalt_skipped = skipped;
            changed
        };
        if !changed {
            return;
        }
        let bc = effective_basalt(&self.cfg.basalt, &found);
        let listed: Vec<String> = bc.models.iter().filter(|m| m.discovered).map(|m| m.id.clone()).collect();
        if self.cfg.basalt.auto_discover {
            info!("Basalt models listed: {}", if listed.is_empty() { "none".into() } else { listed.join(", ") });
        }
        if bc.models.iter().any(|_| key.is_some()) && self.cfg.basalt.client_api_key.as_deref().is_none_or(str::is_empty) {
            warn!(
                "Basalt serves with an API key but [basalt] client_api_key is not set: the proxy's Basalt port \
                 adds the key for anyone who can reach it"
            );
        }
        *self.basalt.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(bc);
        self.persist();
    }

    // --------------------------------------------------------------- basalt probes

    /// Basalt is up: it answers /health as itself. There is no port check alone:
    /// Strata defaults to the same port, so the fingerprint matters.
    async fn basalt_alive(&self) -> bool {
        matches!(self.probe_basalt().await, BasaltProbe::Ready | BasaltProbe::Answering(_))
    }

    async fn basalt_alive_patient(&self) -> bool {
        if self.basalt_alive().await {
            return true;
        }
        let was_up = {
            let st = self.state();
            st.basalt_up
        };
        if !was_up {
            return false;
        }
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if self.basalt_alive().await {
                debug!("Basalt missed a probe but answers again");
                return true;
            }
        }
        false
    }

    async fn probe_basalt(&self) -> BasaltProbe {
        match self.basalt_req(&self.probe, reqwest::Method::GET, "/health").send().await {
            Ok(r) if r.status().is_success() || r.status().as_u16() == 503 => {
                let code = r.status().as_u16();
                let v: Value = r.json().await.unwrap_or_default();
                if v.get("service").and_then(Value::as_str) == Some("basalt") {
                    if code == 503 {
                        BasaltProbe::Answering(503)
                    } else {
                        BasaltProbe::Ready
                    }
                } else {
                    BasaltProbe::NotBasalt
                }
            }
            Ok(r) if r.status().as_u16() == 401 => BasaltProbe::Unauthorized(401),
            Ok(r) if r.status().as_u16() == 403 => {
                let text = r.text().await.unwrap_or_default();
                if text.to_lowercase().contains("host") {
                    BasaltProbe::HostRefused(crate::api::error_text(&text))
                } else {
                    BasaltProbe::Unauthorized(403)
                }
            }
            Ok(r) => BasaltProbe::Answering(r.status().as_u16()),
            Err(e) if e.is_timeout() && !e.is_connect() => BasaltProbe::Answering(0),
            Err(e) => BasaltProbe::Down(if e.is_timeout() {
                "connection timed out".into()
            } else if e.is_connect() {
                "connection refused or unreachable".into()
            } else {
                e.to_string()
            }),
        }
    }

    /// Refresh Basalt's model list and loaded set from its /v1/models. Returns liveness.
    async fn refresh_basalt(&self) -> bool {
        if !matches!(self.probe_basalt().await, BasaltProbe::Ready | BasaltProbe::Answering(_)) {
            return false;
        }
        let bc = self.bc();
        let r = self.basalt_req(&self.probe, reqwest::Method::GET, "/v1/models").send().await;
        let data = match r {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            _ => return false,
        };
        let rows: Vec<Value> = data
            .as_ref()
            .and_then(|d| d.get("data"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut statuses: HashMap<String, String> = HashMap::new();
        let mut loaded: Vec<String> = Vec::new();
        for row in &rows {
            let Some(served) = row.get("id").and_then(Value::as_str) else { continue };
            let id = bc
                .model(served)
                .map(|m| m.id.clone())
                .or_else(|| bc.models_serving(served).next().map(|m| m.id.clone()))
                .unwrap_or_else(|| served.to_string());
            let status = row
                .pointer("/status/value")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| {
                    if row.get("loaded").and_then(Value::as_bool) == Some(true) {
                        "loaded".into()
                    } else if row.get("loaded").and_then(Value::as_bool) == Some(false) {
                        "unloaded".into()
                    } else {
                        "unloaded".into()
                    }
                });
            if status == "loaded" && !loaded.contains(&id) {
                loaded.push(id.clone());
            }
            statuses.insert(id, status);
        }
        let changed = {
            let mut st = self.state();
            st.basalt_up = true;
            let was_loading = st.basalt_loading.clone();
            if was_loading.as_ref().is_some_and(|m| loaded.contains(m)) {
                st.basalt_loading = None;
            }
            let before = st.cache.basalt_models.clone();
            let mut kept: Vec<Value> = Vec::new();
            for row in &rows {
                let mut row = row.clone();
                if let Some(o) = row.as_object_mut() {
                    o.remove("status");
                }
                kept.push(row);
            }
            st.cache.basalt_models = kept;
            let loaded_changed = st.basalt_loaded != loaded;
            st.basalt_loaded = loaded;
            st.basalt_statuses = statuses;
            if loaded_changed {
                st.update_idle();
            }
            st.cache.basalt_models != before || loaded_changed
        };
        if changed {
            self.persist();
        }
        true
    }

    /// POST /v1/load: Basalt swaps the model in and answers once it is loaded.
    async fn basalt_load_model(&self, id: &str) -> Result<()> {
        let alias = self.bc().served(id).to_string();
        let r = self
            .basalt_req(&self.http, reqwest::Method::POST, "/v1/load")
            .timeout(Duration::from_secs(self.cfg.basalt.ready_timeout_secs))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&json!({ "model": alias }))
            .send()
            .await
            .context("Basalt stopped answering")?;
        if !r.status().is_success() {
            let code = r.status();
            let text = r.text().await.unwrap_or_default();
            bail!("Basalt answered HTTP {} loading {id}: {}", code.as_u16(), crate::api::error_text(&text));
        }
        self.refresh_basalt().await;
        let st = self.state();
        if st.basalt_loaded.iter().any(|m| m == id) {
            return Ok(());
        }
        match st.basalt_statuses.get(id).map(String::as_str) {
            Some("failed") => bail!("Basalt reported {id} as failed to load"),
            _ => Ok(()),
        }
    }

    /// POST /v1/unload for `ids` (proxy ids), after an eject with `unload_on_eject`.
    pub async fn basalt_unload_model(&self, ids: &[String]) {
        if !self.cfg.basalt.unload_on_eject || !self.state().basalt_up {
            return;
        }
        let bc = self.bc();
        for id in ids {
            let alias = bc.served(id);
            let r = self
                .basalt_req(&self.probe, reqwest::Method::POST, "/v1/unload")
                .timeout(Duration::from_secs(30))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .json(&json!({ "model": alias }))
                .send()
                .await;
            match r {
                Ok(r) if r.status().is_success() => {
                    let mut st = self.state();
                    st.basalt_loaded.retain(|m| m != id);
                    if let Some(s) = st.basalt_statuses.get_mut(id) {
                        *s = "unloaded".into();
                    }
                    info!("Basalt unloaded {id}: its VRAM is free (the server keeps running)");
                }
                Ok(r) if r.status().as_u16() == 409 => info!("Basalt is busy with a request: {id} stays loaded"),
                Ok(r) => warn!("Basalt /v1/unload: HTTP {}", r.status()),
                Err(e) => warn!("Basalt /v1/unload failed: {e}"),
            }
        }
    }

    /// Basalt's /metrics (for the extension's monitor and /proxy/basalt-metrics).
    pub async fn basalt_metrics(&self) -> Result<Value> {
        let r = self
            .basalt_req(&self.probe, reqwest::Method::GET, "/metrics")
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("reading Basalt's metrics")?;
        if !r.status().is_success() {
            bail!("Basalt answered HTTP {} for /metrics", r.status().as_u16());
        }
        r.json().await.context("Basalt's /metrics was not JSON")
    }

    /// One GET on the probe client like `basalt_metrics`: the client's 2s connect
    /// timeout plus a 10s per-request timeout, with Basalt's key attached.
    fn basalt_probe_get(&self, path: &'static str) -> impl Future<Output = Result<Value>> + '_ {
        async move {
            let r = self
                .basalt_req(&self.probe, reqwest::Method::GET, path)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .with_context(|| format!("reading Basalt's {path}"))?;
            if !r.status().is_success() {
                bail!("Basalt answered HTTP {} for {path}", r.status().as_u16());
            }
            r.json().await.with_context(|| format!("Basalt's {path} was not JSON"))
        }
    }

    /// Basalt's /api/monitor and /slots as one object (for the extension's
    /// monitor): both read on the probe client at the same time — one failing
    /// fails both (all-or-nothing).
    pub async fn basalt_monitor(&self) -> Result<Value> {
        let (monitor, slots) =
            tokio::try_join!(self.basalt_probe_get("/api/monitor"), self.basalt_probe_get("/slots"))?;
        Ok(json!({ "monitor": monitor, "slots": slots }))
    }

    /// A read (GET, HEAD) passed to Basalt as it is: one attempt.
    pub async fn basalt_read(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        mut headers: reqwest::header::HeaderMap,
    ) -> reqwest::Result<reqwest::Response> {
        self.basalt_auth(&mut headers);
        self.basalt_req(&self.http, method, path_and_query).headers(headers).send().await
    }

    /// Forward a request to Basalt unchanged (except auth). Basalt queues swaps
    /// itself, but answers 503 while starting: keep retrying, as its Retry-After
    /// says, and show the wait with Basalt's reason.
    pub async fn basalt_forward(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        mut headers: reqwest::header::HeaderMap,
        body: bytes::Bytes,
        model: Option<String>,
    ) -> reqwest::Result<reqwest::Response> {
        self.basalt_auth(&mut headers);
        let deadline = Instant::now() + Duration::from_secs(self.cfg.basalt.ready_timeout_secs);
        let every = Duration::from_secs(self.cfg.ui.progress_interval_secs.max(1));
        let label = "Waiting for Basalt";
        let limit = format!(" (gives up after {})", fmt_secs(self.cfg.basalt.ready_timeout_secs));
        let mut waiting: Option<(Instant, Instant)> = None;
        let mut last_reason: Option<String> = None;
        loop {
            let rb = self
                .basalt_req(&self.http, method.clone(), path_and_query)
                .headers(headers.clone())
                .body(body.clone());
            let resp = match rb.send().await {
                Ok(r) => r,
                Err(e) => {
                    if let Some((since, _)) = waiting {
                        self.state().basalt_loading = None;
                        self.say(format!("✗ {label} failed after {}s: Basalt stopped answering", since.elapsed().as_secs()));
                    }
                    return Err(e);
                }
            };
            let unavailable = resp.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE;
            if !unavailable || Instant::now() > deadline {
                if resp.status().is_success() && method == reqwest::Method::POST {
                    if let Some(m) = &model {
                        let mut st = self.state();
                        if !st.basalt_loaded.contains(m) {
                            st.basalt_loaded.push(m.clone());
                        }
                        st.basalt_statuses.insert(m.clone(), "loaded".into());
                        st.basalt_last_used = Some(Instant::now());
                        if st.basalt_loading.as_ref() == Some(m) {
                            st.basalt_loading = None;
                        }
                    }
                }
                if let Some((since, _)) = waiting {
                    self.state().basalt_loading = None;
                    if unavailable {
                        self.say(format!(
                            "✗ {label} failed after {}s: still unavailable after {}",
                            since.elapsed().as_secs(),
                            fmt_secs(self.cfg.basalt.ready_timeout_secs)
                        ));
                    } else {
                        self.say(format!("✓ {label} ({}s)", since.elapsed().as_secs()));
                        self.say("Ready.");
                    }
                }
                return Ok(resp);
            }
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(1)
                .clamp(1, 15);
            let reason = crate::api::error_text(&resp.text().await.unwrap_or_default());
            let reason = Some(reason).filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "HTTP 503".into());
            match &mut waiting {
                None => {
                    if let Some(m) = &model {
                        self.state().basalt_loading = Some(m.clone());
                    }
                    self.say(format!("{label}: {reason}…{limit}"));
                    waiting = Some((Instant::now(), Instant::now()));
                    last_reason = Some(reason);
                }
                Some((since, last)) => {
                    if last_reason.as_ref() != Some(&reason) {
                        self.say(format!("   ↳ {reason}"));
                        last_reason = Some(reason);
                    }
                    if last.elapsed() >= every {
                        *last = Instant::now();
                        self.say(format!("⏳ {label}… {}s{limit}", since.elapsed().as_secs()));
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(retry_after).min(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(100))).await;
        }
    }

    /// An Ollama model was ejected: it no longer counts as loaded, even while
    /// Ollama still lists it as it unloads.
    pub fn forget_ollama_loaded(&self, model: &str) {
        let mut st = self.state();
        st.ollama_ejected.insert(normalize_tag(model), Instant::now());
        let ps = std::mem::take(&mut st.ollama_ps);
        st.set_ollama_ps(ps);
    }

    /// Ollama's running models as Open WebUI should see them (none while the PC sleeps).
    pub fn ollama_ps_visible(&self) -> Vec<Value> {
        let st = self.state();
        if st.host_up { st.ollama_ps.clone() } else { vec![] }
    }

    // --------------------------------------------------------------- probes

    async fn host_reachable(&self) -> bool {
        let addr = (self.cfg.pc.host.as_str(), self.cfg.probe_port());
        matches!(
            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr)).await,
            Ok(Ok(_))
        )
    }

    async fn ollama_alive(&self) -> bool {
        self.probe
            .get(format!("{}/api/version", self.cfg.ollama.url))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// The key of the Strata server that runs now (or is starting), from its run config.
    fn strata_key(&self) -> Option<String> {
        let id = {
            let st = self.state();
            st.strata_loading.clone().filter(|s| !s.is_empty()).or_else(|| st.strata_running.clone())
        };
        self.sc().key_for(id.as_deref()).map(String::from)
    }

    fn strata_req(&self, client: &reqwest::Client, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let key = self.strata_key();
        self.strata_req_with(client, method, path, key.as_deref())
    }

    fn strata_req_with(&self, client: &reqwest::Client, method: reqwest::Method, path: &str, key: Option<&str>) -> reqwest::RequestBuilder {
        let rb = client.request(method, format!("{}{}", self.cfg.strata.url, path));
        match key {
            Some(k) => rb.bearer_auth(k),
            None => rb,
        }
    }

    /// Strata's server is up: it answers at all, and what answers is Strata
    /// (Basalt holds the same default port). A 503 (its engine restarting)
    /// counts as up; strata_forward waits that out, visibly.
    async fn strata_alive(&self) -> bool {
        !matches!(self.probe_strata().await, StrataProbe::Down(_) | StrataProbe::NotStrata)
    }

    /// Like strata_alive, but a Strata the proxy saw running gets a few more
    /// seconds: a busy server (a long generation, parallel tool-call requests)
    /// can miss one probe, and that is no reason to start it again.
    async fn strata_alive_patient(&self) -> bool {
        if self.strata_alive().await {
            return true;
        }
        let was_up = {
            let st = self.state();
            st.strata_up && st.strata_running.is_some()
        };
        if !was_up {
            return false;
        }
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if self.strata_alive().await {
                debug!("Strata missed a probe but answers again");
                return true;
            }
        }
        false
    }

    /// Whether [strata] url and [basalt] url point at the same host:port. They
    /// default to the same port, and only one server can listen there: while
    /// the proxy knows Basalt runs on it, an answer that carries no
    /// fingerprint (a keyed Basalt 401s before it can identify itself) is
    /// Basalt's too.
    fn strata_basalt_share_port(&self) -> bool {
        let (Ok(a), Ok(b)) = (reqwest::Url::parse(&self.cfg.strata.url), reqwest::Url::parse(&self.cfg.basalt.url)) else {
            return false;
        };
        a.host_str().is_some_and(|h| b.host_str().is_some_and(|h2| h.eq_ignore_ascii_case(h2)))
            && a.port_or_known_default() == b.port_or_known_default()
    }

    /// What answers on Strata's port. Strata and Basalt default to the same
    /// port, so the answer is checked for who it is: Basalt lists its models
    /// as `"owned_by": "basalt"`, and while the proxy knows Basalt runs on
    /// this port, an answer without a fingerprint (a keyed Basalt 401s before
    /// it can identify itself) is Basalt's too.
    async fn probe_strata(&self) -> StrataProbe {
        let basalt_there = self.state().basalt_up && self.strata_basalt_share_port();
        match self.strata_req(&self.probe, reqwest::Method::GET, "/v1/models").send().await {
            Ok(r) if r.status().is_success() => {
                let v: Value = r.json().await.unwrap_or_default();
                let basalt = v
                    .get("data")
                    .and_then(Value::as_array)
                    .is_some_and(|rows| rows.iter().any(|m| m.get("owned_by").and_then(Value::as_str) == Some("basalt")));
                if basalt {
                    StrataProbe::NotStrata
                } else {
                    StrataProbe::Ready
                }
            }
            // A keyed Basalt answers 401 before its fingerprint: while the
            // proxy knows Basalt runs on this port, that 401 is its.
            Ok(_) if basalt_there => StrataProbe::NotStrata,
            Ok(r) if r.status().as_u16() == 403 => {
                let text = r.text().await.unwrap_or_default();
                if text.contains("DNS rebinding") {
                    StrataProbe::HostRefused(crate::api::error_text(&text))
                } else {
                    StrataProbe::Unauthorized(403)
                }
            }
            Ok(r) if r.status().as_u16() == 401 => StrataProbe::Unauthorized(401),
            Ok(r) => StrataProbe::Answering(r.status().as_u16()),
            // Connected, but no answer in time: the server is up and busy
            // (e.g. loading weights). Only failing to connect means down.
            Err(e) if e.is_timeout() && !e.is_connect() => StrataProbe::Answering(0),
            Err(e) => StrataProbe::Down(if e.is_timeout() {
                "connection timed out".into()
            } else if e.is_connect() {
                "connection refused or unreachable".into()
            } else {
                e.to_string()
            }),
        }
    }

    /// Forward a request to Strata unchanged (except auth). Strata answers 503
    /// when it can't take a request right now (its engine restarting after a
    /// crash, the GPU still held by another program, `min_free_vram_mib`): keep
    /// retrying, as its Retry-After says, and show the wait with Strata's reason.
    pub async fn strata_forward(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        mut headers: reqwest::header::HeaderMap,
        body: bytes::Bytes,
    ) -> reqwest::Result<reqwest::Response> {
        self.strata_auth(&mut headers);
        let deadline = Instant::now() + Duration::from_secs(self.cfg.strata.ready_timeout_secs);
        let every = Duration::from_secs(self.cfg.ui.progress_interval_secs.max(1));
        let label = "Waiting for Strata";
        let limit = format!(" (gives up after {})", fmt_secs(self.cfg.strata.ready_timeout_secs));
        let mut waiting: Option<(Instant, Instant)> = None; // (since, last note)
        let mut last_reason: Option<String> = None;
        loop {
            let rb = self
                .strata_req(&self.http, method.clone(), path_and_query)
                .headers(headers.clone())
                .body(body.clone());
            let resp = match rb.send().await {
                Ok(r) => r,
                Err(e) => {
                    if let Some((since, _)) = waiting {
                        self.state().strata_loading = None;
                        self.say(format!("✗ {label} failed after {}s: Strata stopped answering", since.elapsed().as_secs()));
                    }
                    return Err(e);
                }
            };
            let unavailable = resp.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE;
            if !unavailable || Instant::now() > deadline {
                // A generation answered: the model is in memory.
                if resp.status().is_success() && method == reqwest::Method::POST {
                    self.state().strata_warm = true;
                }
                if let Some((since, _)) = waiting {
                    self.state().strata_loading = None;
                    if unavailable {
                        self.say(format!(
                            "✗ {label} failed after {}s: still unavailable after {}",
                            since.elapsed().as_secs(),
                            fmt_secs(self.cfg.strata.ready_timeout_secs)
                        ));
                    } else {
                        self.say(format!("✓ {label} ({}s)", since.elapsed().as_secs()));
                        self.say("Ready.");
                    }
                }
                return Ok(resp);
            }
            // Strata says how long to wait (1 s for an engine start, 15 s for a busy GPU).
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(1)
                .clamp(1, 15);
            let reason = crate::api::error_text(&resp.text().await.unwrap_or_default());
            let reason = Some(reason).filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "HTTP 503".into());
            match &mut waiting {
                None => {
                    {
                        let mut st = self.state();
                        st.strata_loading = Some(st.strata_running.clone().or_else(|| st.strata_loaded.clone()).unwrap_or_default());
                    }
                    self.say(format!("{label}: {reason}…{limit}"));
                    waiting = Some((Instant::now(), Instant::now()));
                    last_reason = Some(reason);
                }
                Some((since, last)) => {
                    if last_reason.as_ref() != Some(&reason) {
                        self.say(format!("   ↳ {reason}"));
                        last_reason = Some(reason);
                    }
                    if last.elapsed() >= every {
                        *last = Instant::now();
                        self.say(format!("⏳ {label}… {}s{limit}", since.elapsed().as_secs()));
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(retry_after).min(deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(100))).await;
        }
    }

    /// POST /proxy/purge: forget the cached model lists (and model details) of
    /// the given backends, then read them again from whatever runs now.
    /// Returns how many models each list held.
    pub async fn purge_cache(&self, ollama: bool, strata: bool, basalt: bool) -> (usize, usize, usize) {
        let counts = {
            let mut st = self.state();
            (
                if ollama { st.cache.forget_ollama() } else { 0 },
                if strata { st.cache.forget_strata() } else { 0 },
                if basalt { st.cache.forget_basalt() } else { 0 },
            )
        };
        info!("model cache purged ({} Ollama, {} Strata, {} Basalt entries)", counts.0, counts.1, counts.2);
        if strata {
            // Found presets are forgotten too; read again below if the PC is awake.
            *self.strata.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(effective_strata(&self.cfg.strata, &[], &HashMap::new()));
            self.state().last_discovery = None;
        }
        if basalt {
            *self.basalt.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(effective_basalt(&self.cfg.basalt, &[]));
            self.state().basalt_last_discovery = None;
        }
        self.persist();
        if strata && self.state().host_up {
            if let Err(e) = self.read_strata_setup().await {
                warn!("could not read the Strata setup: {e:#}");
            }
        }
        if basalt && self.state().host_up {
            if let Err(e) = self.read_basalt_setup().await {
                warn!("could not read the Basalt setup: {e:#}");
            }
        }
        let (o_up, s_up, b_up) = {
            let st = self.state();
            (st.ollama_up, st.strata_up, st.basalt_up)
        };
        if ollama && o_up && self.cfg.ollama.enabled {
            self.refresh_ollama().await;
        }
        if strata && s_up && self.cfg.strata.enabled {
            self.refresh_strata().await;
        }
        if basalt && b_up && self.cfg.basalt.enabled {
            self.refresh_basalt().await;
        }
        counts
    }

    /// With a Strata key configured, the proxy authenticates (OpenAI-style
    /// Bearer, added by strata_req, and Anthropic-style x-api-key); the
    /// client's own values go.
    fn strata_auth(&self, headers: &mut reqwest::header::HeaderMap) {
        if let Some(k) = self.strata_key() {
            headers.remove(reqwest::header::AUTHORIZATION);
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&k) {
                headers.insert("x-api-key", v);
            }
        }
    }

    /// A read (GET, HEAD) passed to Strata as it is: one attempt, no waiting out
    /// 503s, and it never changes what the proxy thinks is loaded.
    pub async fn strata_read(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        mut headers: reqwest::header::HeaderMap,
    ) -> reqwest::Result<reqwest::Response> {
        self.strata_auth(&mut headers);
        self.strata_req(&self.http, method, path_and_query).headers(headers).send().await
    }

    /// Refresh the cached Ollama model list now (after pull/create/delete, …).
    pub async fn refresh_models(&self) {
        if self.cfg.ollama.enabled && self.state().ollama_up {
            self.refresh_ollama().await;
        }
    }

    /// Refresh tags, running models and model details from Ollama. Returns liveness.
    async fn refresh_ollama(&self) -> bool {
        let url = &self.cfg.ollama.url;
        let get = |p: &str| {
            let rb = self.probe.get(format!("{url}{p}"));
            async move {
                let r = rb.send().await.ok()?;
                if !r.status().is_success() {
                    return None;
                }
                r.json::<Value>().await.ok()
            }
        };
        let Some(version) = get("/api/version").await else {
            return false;
        };
        let tags = get("/api/tags").await;
        let ps = get("/api/ps").await;

        let models: Option<Vec<Value>> = tags
            .as_ref()
            .and_then(|t| t.get("models"))
            .and_then(Value::as_array)
            .cloned();

        // Fetch /api/show for new or changed models so it can be answered offline.
        let mut new_show = Vec::new();
        if let Some(models) = &models {
            for m in models {
                let (Some(name), digest) = (
                    m.get("name").and_then(Value::as_str),
                    m.get("digest").and_then(Value::as_str).unwrap_or(""),
                ) else {
                    continue;
                };
                let known = self
                    .state()
                    .cache
                    .show
                    .get(&normalize_tag(name))
                    .map(|e| e.digest == digest)
                    .unwrap_or(false);
                if known {
                    continue;
                }
                let r = self
                    .probe
                    .post(format!("{url}/api/show"))
                    .json(&json!({ "model": name }))
                    .send()
                    .await;
                if let Ok(r) = r {
                    if let Ok(data) = r.json::<Value>().await {
                        if data.get("error").is_none() {
                            new_show.push((normalize_tag(name), digest.to_string(), data));
                        }
                    }
                }
            }
        }

        let changed = {
            let mut st = self.state();
            let before = st.cache.clone();
            st.ollama_up = true;
            if let Some(v) = version.get("version").and_then(Value::as_str) {
                st.cache.ollama_version = Some(v.to_string());
            }
            if let Some(models) = models {
                let names: Vec<String> = models
                    .iter()
                    .filter_map(|m| m.get("name").and_then(Value::as_str).map(normalize_tag))
                    .collect();
                st.cache.show.retain(|k, _| names.contains(k));
                // Forget the remembered request settings of models that are gone.
                st.cache.ollama_last_request.retain(|k, _| names.contains(k));
                st.cache.ollama_models = models;
            }
            for (name, digest, data) in new_show {
                st.cache.show.insert(name, ShowEntry { digest, data });
            }
            if let Some(ps) = ps.as_ref().and_then(|p| p.get("models")).and_then(Value::as_array) {
                st.set_ollama_ps(ps.clone());
            }
            st.update_idle();
            st.cache != before
        };
        if changed {
            self.persist();
        }
        true
    }

    /// Just Ollama's running models (quick).
    async fn refresh_ps(&self) {
        let r = self
            .probe
            .get(format!("{}/api/ps", self.cfg.ollama.url))
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        let r = match r {
            Ok(r) => r,
            // Nothing listens: Ollama was stopped behind the proxy's back (or
            // crashed). Down now, so this request starts it again instead of
            // failing against it until the health checks notice.
            Err(e) if e.is_connect() => {
                let mut st = self.state();
                if st.ollama_up {
                    info!("Ollama doesn't answer any more: it will be started again");
                }
                st.ollama_up = false;
                st.ollama_ps.clear();
                st.update_idle();
                return;
            }
            Err(_) => return,
        };
        if !r.status().is_success() {
            return;
        }
        if let Ok(v) = r.json::<Value>().await {
            if let Some(ps) = v.get("models").and_then(Value::as_array) {
                self.state().set_ollama_ps(ps.clone());
            }
        }
    }

    /// Strata stopped behind the proxy's back (or crashed): report it down.
    fn strata_gone(&self) {
        let mut st = self.state();
        if st.strata_up {
            info!("Strata doesn't answer any more: it will be started again");
        }
        st.strata_up = false;
        st.strata_loaded = None;
        st.strata_running = None;
        st.strata_live.clear();
        st.strata_warm = false;
        st.update_idle();
    }

    /// Strata's `GET /health` (no key needed): `Some(true)` when its model is
    /// in memory, `Some(false)` when not (unloaded, a `lazy_load` start, the
    /// engine restarting), `None` when it doesn't answer in time — or when
    /// what answers is Basalt: it holds the same default port and its
    /// /health has a `loaded` field of its own.
    async fn strata_health(&self, timeout: Duration) -> Option<bool> {
        let r = self.strata_req(&self.probe, reqwest::Method::GET, "/health").timeout(timeout).send().await.ok()?;
        let code = r.status().as_u16();
        if !matches!(code, 200..=299 | 503) {
            return None;
        }
        let v: Value = r.json().await.unwrap_or_default();
        if v.get("service").and_then(Value::as_str) == Some("basalt") {
            return None;
        }
        match code {
            c if (200..300).contains(&c) => v.get("loaded").and_then(Value::as_bool),
            _ => Some(false),
        }
    }

    /// Track whether Strata's model is in memory from its /health.
    async fn update_strata_health(&self, timeout: Duration) -> Option<bool> {
        let health = self.strata_health(timeout).await;
        if let Some(loaded) = health {
            let mut st = self.state();
            if st.strata_warm != loaded {
                st.strata_warm = loaded;
                if loaded {
                    info!("Strata reports its model as loaded (/health)");
                } else if st.strata_up {
                    info!("Strata reports its model as not loaded (/health)");
                }
            }
        }
        health
    }

    /// POST /v1/load: Strata loads its model now and answers once it is in memory.
    async fn strata_load_model(&self) -> Result<()> {
        let r = self
            .strata_req(&self.http, reqwest::Method::POST, "/v1/load")
            .timeout(Duration::from_secs(self.cfg.strata.ready_timeout_secs))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .context("Strata stopped answering")?;
        if r.status().is_success() {
            self.state().strata_warm = true;
            info!("Strata loaded its model (/v1/load)");
            return Ok(());
        }
        let code = r.status();
        let text = r.text().await.unwrap_or_default();
        bail!("Strata answered HTTP {}: {}", code.as_u16(), crate::api::error_text(&text))
    }

    /// POST /v1/unload (Strata 0.2), after an eject with `unload_on_eject`: the
    /// GPU memory is freed while the server keeps running; the next request
    /// loads the model again.
    pub async fn strata_unload_model(&self, model: Option<&str>) {
        if !self.cfg.strata.unload_on_eject || !self.state().strata_up {
            return;
        }
        let r = self
            .strata_req(&self.probe, reqwest::Method::POST, "/v1/unload")
            .timeout(Duration::from_secs(30))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await;
        let what = model.unwrap_or("its model");
        match r {
            Ok(r) if r.status().is_success() => {
                self.state().strata_warm = false;
                info!("Strata unloaded {what}: its GPU memory is free (the server keeps running)");
            }
            Ok(r) if r.status().as_u16() == 409 => info!("Strata is busy with a request: {what} stays loaded"),
            Ok(r) => warn!("Strata /v1/unload: HTTP {}", r.status()),
            Err(e) => warn!("Strata /v1/unload failed: {e}"),
        }
    }

    async fn refresh_strata(&self) -> bool {
        let sc = self.sc();
        let mut r = self
            .strata_req(&self.probe, reqwest::Method::GET, "/v1/models")
            .send()
            .await;
        // The key of the model the proxy thinks runs doesn't fit: another model
        // runs (started outside the proxy, or the proxy restarted) and models
        // have keys of their own. Try each configured key.
        let refused = |r: &reqwest::Result<reqwest::Response>| r.as_ref().is_ok_and(|r| matches!(r.status().as_u16(), 401 | 403));
        // The key that worked instead of the expected one (Some(None): no key).
        let mut fitting: Option<Option<String>> = None;
        if refused(&r) {
            let tried = self.strata_key();
            for key in sc.known_keys() {
                if key == tried.as_deref() {
                    continue;
                }
                r = self.strata_req_with(&self.probe, reqwest::Method::GET, "/v1/models", key).send().await;
                if !refused(&r) {
                    fitting = Some(key.map(String::from));
                    break;
                }
            }
        }
        let data = match r {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            _ => return false,
        };
        let mut models = data
            .as_ref()
            .and_then(|d| d.get("data"))
            .and_then(Value::as_array)
            .cloned();
        // Basalt holds the same default port and answers /v1/models, but its
        // rows are Basalt's, not Strata's: never cache them as Strata's.
        if let Some(list) = models.as_mut() {
            list.retain(|m| m.get("owned_by").and_then(Value::as_str) != Some("basalt"));
            if list.is_empty() {
                return false;
            }
        }
        // Strata 0.2 marks each model "loaded" or "unloaded" (after /v1/unload or
        // its own idle unload). Note which, then keep only the lasting metadata.
        let unloaded: Vec<String> = models
            .iter()
            .flatten()
            .filter(|m| m.pointer("/status/value").and_then(Value::as_str) == Some("unloaded"))
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(String::from))
            .collect();
        for m in models.iter_mut().flatten() {
            if let Some(o) = m.as_object_mut() {
                o.remove("status");
            }
        }
        // Its aliases (each listed under its own id, `"alias_of"` the model) and its
        // image model (for /v1/images/generations) stand for the model it serves.
        let id_of = |m: &Value| m.get("id").and_then(Value::as_str).map(String::from);
        let image_only = |m: &Value| {
            m.pointer("/architecture/output_modalities")
                .and_then(Value::as_array)
                .is_some_and(|o| !o.is_empty() && !o.iter().any(|x| x == "text"))
        };
        let primary = models.iter().flatten().find(|m| m.get("alias_of").is_none() && !image_only(m)).and_then(id_of);
        let aliases: Vec<(String, String)> = models
            .iter()
            .flatten()
            .filter_map(|m| {
                let of = match m.get("alias_of").and_then(Value::as_str) {
                    Some(a) => a.to_string(),
                    None if image_only(m) => primary.clone()?,
                    None => return None,
                };
                Some((id_of(m)?, of))
            })
            .collect();
        let changed = {
            let mut st = self.state();
            st.strata_up = true;
            if st.inflight == 0 {
                if let Some(m) = st.strata_loaded.clone().filter(|m| unloaded.iter().any(|u| u == sc.served(m))) {
                    info!("Strata reports {m} unloaded: reporting it as ejected");
                    st.strata_loaded = None;
                    st.strata_warm = false;
                    st.update_idle();
                }
            }
            let live: Vec<String> = models
                .iter()
                .flatten()
                .filter_map(id_of)
                .filter(|id| !aliases.iter().any(|(a, _)| a == id))
                .collect();
            let mut aliases_changed = false;
            // Rows Basalt answered on the shared port are never Strata's: drop
            // them (an older proxy may have cached them).
            if st.cache.strata_models.iter().any(|e| e.get("owned_by").and_then(Value::as_str) == Some("basalt")) {
                st.cache.strata_models.retain(|e| e.get("owned_by").and_then(Value::as_str) != Some("basalt"));
                aliases_changed = true;
            }
            // Forget aliases the model no longer has (and their cached entries).
            if let Some(p) = &primary {
                let stale: Vec<String> = st
                    .cache
                    .strata_aliases
                    .iter()
                    .filter(|(a, of)| *of == p && !aliases.iter().any(|(x, _)| x == *a))
                    .map(|(a, _)| a.clone())
                    .collect();
                for a in stale {
                    st.cache.strata_aliases.remove(&a);
                    st.cache.strata_models.retain(|e| e.get("id").and_then(Value::as_str) != Some(a.as_str()));
                    aliases_changed = true;
                }
            }
            for (a, of) in aliases {
                aliases_changed |= st.cache.strata_aliases.insert(a, of.clone()).as_ref() != Some(&of);
            }
            // Started outside the proxy (or switched there, e.g. another
            // `strata launch`): learn which model it serves. Not while the proxy
            // starts one itself (it sets it then).
            // Matched by the id Strata reports; two presets of the same model
            // report the same id, and then the key that fits tells them apart.
            let fits = |m: &StrataModel| fitting.as_ref().is_none_or(|k| m.key == *k);
            let other = st.strata_running.as_ref().is_some_and(|r| {
                !live.is_empty() && (!live.iter().any(|l| l == sc.served(r)) || sc.model(r).is_some_and(|m| !fits(m)))
            });
            if (st.strata_running.is_none() || other) && st.strata_loading.is_none() {
                let found = live.iter().find_map(|l| sc.models_serving(l).find(|m| fits(m)).map(|m| m.id.clone()));
                if other {
                    info!("Strata now serves {} (switched outside the proxy)", found.as_deref().unwrap_or("another model"));
                    st.strata_loaded = None;
                    st.strata_keep = None;
                    st.update_idle();
                }
                st.strata_running = found;
            }
            st.strata_live = live;
            // The running model's own metadata (its context size can differ from
            // another preset of the same model), for listing it while it's off.
            // Forget entries for models the configuration no longer has.
            st.cache.strata_meta.retain(|id, _| sc.model(id).is_some());
            let mut meta_changed = false;
            if let Some(r) = st.strata_running.clone() {
                let served = sc.served(&r).to_string();
                if let Some(e) = models.iter().flatten().find(|e| e.get("id").and_then(Value::as_str) == Some(served.as_str())) {
                    meta_changed = st.cache.strata_meta.insert(r, e.clone()).as_ref() != Some(e);
                }
            }
            // Remember each served model's metadata (context size, modalities, …), keep the others.
            meta_changed | aliases_changed | match models {
                Some(m) => {
                    let before = st.cache.strata_models.clone();
                    for entry in m {
                        let id = entry.get("id").cloned();
                        st.cache.strata_models.retain(|e| e.get("id") != id.as_ref());
                        st.cache.strata_models.push(entry);
                    }
                    st.cache.strata_models != before
                }
                None => false,
            }
        };
        if changed {
            self.persist();
        }
        true
    }

    // ------------------------------------------------------------ commands

    async fn run_cmd(&self, what: &str, cmd: &str) -> Result<()> {
        if cmd.trim().is_empty() {
            bail!("no command configured to {what}");
        }
        // Generous: a Strata profile's stop drains and waits up to ~40 s for the server to end.
        match self.remote.run(cmd, Duration::from_secs(120)).await {
            Ok(_) => Ok(()),
            // A start command that runs the server in the foreground (or keeps
            // the SSH session's output open) never returns.
            Err(e) if what.starts_with("start") && e.chain().any(|c| c.is::<tokio::time::error::Elapsed>()) => Err(anyhow!(
                "could not {what}: {e:#}. A start command must return once the server is started: \
                 use a Strata profile (`profile = …`, started with `strata runtime start`), a systemd \
                 service, or background it with its output redirected, e.g. nohup <cmd> >/dev/null 2>&1 &"
            )),
            Err(e) => Err(e.context(format!("could not {what}"))),
        }
    }

    /// Right after wake sshd may not accept logins yet, so retry a few times.
    async fn run_cmd_retry(&self, what: &str, cmd: &str) -> Result<()> {
        let mut last = None;
        for attempt in 0..4 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            match self.run_cmd(what, cmd).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!("{e:#}");
                    // Retry only when SSH couldn't connect (sshd not up yet right
                    // after a wake). A command that ran and failed, or hung until
                    // its timeout, won't do better the second time.
                    let ssh_down = e.chain().any(|c| c.downcast_ref::<ExitError>().is_some_and(|x| x.is_connection_failure()));
                    if !ssh_down {
                        return Err(e);
                    }
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap())
    }

    /// Stop whichever Strata instance runs, with that model's stop command.
    async fn stop_strata(&self) -> Result<()> {
        let running = self.state().strata_running.clone();
        let sc = self.sc();
        let mut cmd = sc.stop_cmd_for(running.as_deref());
        // A preset deleted on the PC while it ran: its profile is launch-<name>.
        if let Some(r) = running.as_deref().filter(|r| sc.model(r).is_none()) {
            let guess = sc.runtime_cmd("stop", &preset_profile(r));
            cmd = if cmd.is_empty() { format!("{guess}; true") } else { format!("{guess}; {cmd}") };
        }
        let r = self.run_cmd("stop Strata", &cmd).await;
        let mut st = self.state();
        st.strata_up = false;
        st.strata_loaded = None;
        st.strata_running = None;
        st.strata_live.clear();
        st.strata_keep = None;
        st.strata_warm = false;
        r
    }

    /// Stop Basalt's server: its configured stop command, or — with none —
    /// SIGTERM to the process the default start command detached.
    async fn stop_basalt(&self) -> Result<()> {
        let r = self.run_cmd("stop Basalt", &self.cfg.basalt.stop_command()).await;
        let mut st = self.state();
        st.basalt_up = false;
        st.basalt_loaded.clear();
        st.basalt_loading = None;
        st.basalt_statuses.clear();
        r
    }

    /// Run one transition step: announce it, report an elapsed-time counter
    /// every `ui.progress_interval_secs`, then report the result.
    async fn step<T>(&self, label: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
        self.step_limited(label, None, fut).await
    }

    /// Like `step`, and the counter shows when the step gives up.
    async fn step_limited<T>(&self, label: &str, limit_secs: Option<u64>, fut: impl Future<Output = Result<T>>) -> Result<T> {
        let limit = limit_secs.map(|l| format!(" (gives up after {})", fmt_secs(l))).unwrap_or_default();
        self.say(format!("{label}…{limit}"));
        let start = Instant::now();
        let every = Duration::from_secs(self.cfg.ui.progress_interval_secs.max(1));
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        tokio::pin!(fut);
        loop {
            tokio::select! {
                r = &mut fut => {
                    let secs = start.elapsed().as_secs();
                    match &r {
                        Ok(_) => self.say(format!("✓ {label} ({secs}s)")),
                        Err(e) => self.say(format!("✗ {label} failed after {secs}s: {e:#}")),
                    }
                    return r;
                }
                _ = tick.tick() => self.say(format!("⏳ {label}… {}s{limit}", start.elapsed().as_secs())),
            }
        }
    }

    async fn wait_for<F, Fut>(&self, what: &str, timeout_secs: u64, check: F) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = bool>,
    {
        let start = Instant::now();
        loop {
            if check().await {
                return Ok(());
            }
            if start.elapsed().as_secs() >= timeout_secs {
                bail!("{what} was not ready after {timeout_secs}s");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// What starts Strata for model `id`.
    fn strata_supervisor(&self, id: Option<&str>) -> Supervisor {
        match self.sc().profile_for(id) {
            Some(p) => Supervisor::Profile(p.to_string()),
            None => supervisor_of_cmd(&self.sc().start_cmd_for(id)),
        }
    }

    /// If the service has already stopped or failed: its state and last log lines.
    async fn service_failure(&self, sup: &Supervisor) -> Option<String> {
        match sup {
            Supervisor::Systemd { user, unit } => self.unit_failure(*user, unit).await,
            Supervisor::Profile(p) => self.profile_failure(p).await,
            Supervisor::Plain => None,
        }
    }

    /// The newest line of the service's log, if it can be read.
    async fn service_last_line(&self, sup: &Supervisor) -> Option<String> {
        match sup {
            Supervisor::Systemd { user, unit } => self.unit_last_line(*user, unit).await,
            Supervisor::Profile(p) => self.profile_last_line(p).await,
            Supervisor::Plain => None,
        }
    }

    /// The newest line of a Strata profile's server log
    /// ($XDG_STATE_HOME/strata/runtime/<profile>.server.log, where `strata runtime` writes it).
    async fn profile_last_line(&self, profile: &str) -> Option<String> {
        let cmd = format!(
            "tail -n 1 \"${{XDG_STATE_HOME:-$HOME/.local/state}}/strata/runtime/{profile}.server.log\" 2>/dev/null || true"
        );
        let out = self.remote.run(&cmd, Duration::from_secs(15)).await.ok()?;
        let line = out.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
        Some(line.chars().take(200).collect())
    }

    /// `strata runtime status --profile NAME`: a failed, lost or stopped
    /// runtime, with the server's last log lines when Strata reports them.
    async fn profile_failure(&self, profile: &str) -> Option<String> {
        let out = self
            .remote
            .run(&self.sc().runtime_cmd("status", profile), Duration::from_secs(30))
            .await
            .ok()?;
        let v: Value = serde_json::from_str(out.trim()).ok()?;
        let state = v.get("state").and_then(Value::as_str)?;
        if !matches!(state, "failed" | "stale" | "stopped") {
            return None;
        }
        let error = v.get("error").and_then(Value::as_str).unwrap_or(state);
        let code = v
            .get("engine_exit_code")
            .and_then(Value::as_i64)
            .map(|c| format!(", engine exit code {c}"))
            .unwrap_or_default();
        let tail: Vec<String> = v
            .get("log_tail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(12)
            .rev()
            .map(|l| format!("│ {}", l.chars().take(240).collect::<String>()))
            .collect();
        Some(if tail.is_empty() {
            format!("Strata's profile {profile} is {state} ({error}{code})")
        } else {
            format!("Strata's profile {profile} is {state} ({error}{code}). Its last log lines:\n{}", tail.join("\n"))
        })
    }

    /// If the systemd unit has already stopped: its state and last log lines.
    async fn unit_failure(&self, user: bool, unit: &str) -> Option<String> {
        let u = if user { "--user " } else { "" };
        let state = self
            .remote
            .run(&format!("systemctl {u}is-active '{unit}' || true"), Duration::from_secs(15))
            .await
            .ok()?;
        let state = state.trim();
        if !matches!(state, "failed" | "inactive") {
            return None;
        }
        let logs = self
            .remote
            .run(
                &format!("journalctl {u}-u '{unit}' -n 12 --no-pager -o cat 2>/dev/null || true"),
                Duration::from_secs(15),
            )
            .await
            .unwrap_or_default();
        let logs: Vec<String> = logs.lines().filter(|l| !l.trim().is_empty()).map(|l| format!("│ {l}")).collect();
        Some(if logs.is_empty() {
            format!("the service {unit} is {state}")
        } else {
            format!("the service {unit} is {state}. Its last log lines:\n{}", logs.join("\n"))
        })
    }

    /// Last line of a systemd unit's log.
    async fn unit_last_line(&self, user: bool, unit: &str) -> Option<String> {
        let u = if user { "--user " } else { "" };
        let out = self
            .remote
            .run(&format!("journalctl {u}-u '{unit}' -n 1 --no-pager -o cat 2>/dev/null || true"), Duration::from_secs(15))
            .await
            .ok()?;
        let line = out.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
        Some(line.chars().take(200).collect())
    }

    /// What listens on `url`'s port on the PC (via `ss`), to explain why the
    /// proxy can't connect.
    async fn diagnose_port(&self, url: &str) -> PortDiag {
        let Ok(u) = reqwest::Url::parse(url) else { return PortDiag::Unknown };
        let (Some(host), Some(port)) = (u.host_str(), u.port_or_known_default()) else {
            return PortDiag::Unknown;
        };
        let cmd = format!("ss -ltnH 'sport = :{port}' 2>/dev/null | awk '{{print $4}}'; echo __ss_ok");
        let Ok(out) = self.remote.run(&cmd, Duration::from_secs(15)).await else { return PortDiag::Unknown };
        if !out.contains("__ss_ok") {
            return PortDiag::Unknown;
        }
        let addrs: Vec<String> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != "__ss_ok")
            .map(String::from)
            .collect();
        if addrs.is_empty() {
            return PortDiag::NotListening(port);
        }
        let want = host.trim_matches(|c| c == '[' || c == ']');
        let is_ip = want.parse::<std::net::IpAddr>().is_ok();
        let reachable = !is_ip
            || addrs.iter().any(|a| {
                let h = a.rsplit_once(':').map_or(a.as_str(), |(h, _)| h);
                let h = h.trim_matches(|c| c == '[' || c == ']');
                let h = h.split('%').next().unwrap_or(h);
                matches!(h, "0.0.0.0" | "*" | "::") || h == want
            });
        PortDiag::Listening { addrs, reachable, port, host: want.to_string() }
    }

    /// Run `start_cmd`, then wait until `check` reports the API up, for up to
    /// `timeout_secs`. While waiting, show the service's newest log line, fail
    /// fast if it dies, and explain a port the proxy can't reach.
    #[allow(clippy::too_many_arguments)]
    async fn start_and_wait<F, Fut>(
        &self,
        what: &str,
        start_cmd: &str,
        sup: &Supervisor,
        url: &str,
        timeout_secs: u64,
        check: F,
    ) -> Result<()>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Wait>>,
    {
        if let Err(e) = self.run_cmd_retry(&format!("start {what}"), start_cmd).await {
            // Strata's runtime is already up for this profile (its server
            // restarting, or busy and slow to accept): wait for it to answer
            // instead of failing, and never stop it as a failed start.
            if !already_running(&format!("{e:#}")) {
                return Err(e);
            }
            info!("{what} is already running (its runtime says so); waiting for it to answer");
        }
        let start = Instant::now();
        let mut last_unit_check = Instant::now();
        // First log line after a few seconds, then every LOG_LINE_EVERY.
        let mut last_log_check = Instant::now() - LOG_LINE_EVERY + Duration::from_secs(4);
        let mut last_log: Option<String> = None;
        let diag_every = Duration::from_secs((timeout_secs / 2).clamp(1, 15));
        let mut next_diag = Instant::now() + diag_every;
        let mut last_diag_note: Option<String> = None;
        let mut unreachable_seen = 0;
        loop {
            let why_down = match check().await? {
                Wait::Up => return Ok(()),
                Wait::Down(why) => why,
            };
            if start.elapsed().as_secs() >= timeout_secs {
                let hint = last_diag_note.map(|n| format!(" ({n})")).unwrap_or_default();
                bail!("{what} did not answer at {url} within {}: {why_down}{hint}", fmt_secs(timeout_secs));
            }
            if last_unit_check.elapsed() >= UNIT_CHECK_EVERY {
                last_unit_check = Instant::now();
                if let Some(why) = self.service_failure(sup).await {
                    bail!("{what} stopped while starting: {why}");
                }
            }
            if last_log_check.elapsed() >= LOG_LINE_EVERY {
                last_log_check = Instant::now();
                if let Some(line) = self.service_last_line(sup).await {
                    if last_log.as_ref() != Some(&line) {
                        self.say(format!("   ↳ {line}"));
                        last_log = Some(line);
                    }
                }
            }
            if Instant::now() >= next_diag {
                next_diag = Instant::now() + diag_every;
                match self.diagnose_port(url).await {
                    PortDiag::NotListening(port) => {
                        let note = format!("nothing listens on port {port} on the PC yet");
                        if last_diag_note.as_ref() != Some(&note) {
                            self.say(format!("   ↳ {note}"));
                            last_diag_note = Some(note);
                        }
                    }
                    PortDiag::Listening { addrs, reachable: false, port, host } => {
                        bail!(
                            "{what} listens on {} on the PC, but the proxy connects to {host}:{port}. \
                             It has to listen on all interfaces: `strata profile set <profile> host=0.0.0.0` \
                             (or Access \"Your network\" in `strata launch`)",
                            addrs.join(", ")
                        );
                    }
                    PortDiag::Listening { addrs, reachable: true, port, .. } => {
                        unreachable_seen += 1;
                        if unreachable_seen >= 2 {
                            bail!(
                                "{what} listens on {} on the PC, but the proxy can't connect to {url} \
                                 ({why_down}). A firewall on the PC probably blocks port {port}; on Fedora: \
                                 sudo firewall-cmd --permanent --add-port={port}/tcp && sudo firewall-cmd --reload",
                                addrs.join(", ")
                            );
                        }
                    }
                    PortDiag::Unknown => {}
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn wake_host(&self) -> Result<()> {
        let mac = wol::parse_mac(&self.cfg.pc.mac)?;
        let start = Instant::now();
        let timeout = Duration::from_secs(self.cfg.pc.wake_timeout_secs);
        let resend = Duration::from_secs(self.cfg.pc.wol_resend_secs.max(1));
        loop {
            if let Err(e) = wol::send(&mac, &self.cfg.pc.wol_targets).await {
                warn!("{e:#}");
            }
            let round = Instant::now();
            while round.elapsed() < resend {
                if self.host_reachable().await {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if start.elapsed() >= timeout {
                bail!("{} did not wake up within {}s", self.cfg.pc.name, timeout.as_secs());
            }
        }
    }

    /// Load `model` the way the request will use it: same `options` (num_ctx,
    /// num_gpu, …) and `keep_alive`, so the request finds it loaded instead of
    /// making Ollama load it a second time.
    async fn ollama_preload(&self, model: &str, want: &Want) -> Result<()> {
        let mut body = json!({ "model": model, "stream": false });
        if let Some(o) = want.options.as_ref().filter(|o| o.as_object().is_some_and(|m| !m.is_empty())) {
            body["options"] = o.clone();
        }
        // An empty request with keep_alive 0 is Ollama's *unload* command: it
        // returns at once without loading anything. So a keep_alive of 0 (from
        // the request, meaning "unload after this reply", or from the config)
        // must not be used for the preload.
        let not_zero = |ka: &Value| KeepAlive::parse(ka) != Some(KeepAlive::Unload);
        let cfg_ka = self.cfg.ollama.keep_alive.as_ref().map(|k| json!(k)).filter(not_zero);
        if let Some(ka) = want.keep_alive.clone().filter(not_zero).or(cfg_ka) {
            body["keep_alive"] = ka;
        }
        let resp = self
            .http
            .post(format!("{}/api/generate", self.cfg.ollama.url))
            .timeout(Duration::from_secs(self.cfg.ollama.load_timeout_secs))
            .json(&body)
            .send()
            .await
            .context("loading model in Ollama")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Ollama could not load {model} ({status}): {text}");
        }
        Ok(())
    }

    // ---------------------------------------------------------- transitions

    pub fn is_ready_for(&self, backend: Backend, want: &Want) -> bool {
        let model = want.model.as_deref();
        let st = self.state();
        let excl = self.cfg.power.exclusive_backends;
        // While suspending, the services are being torn down: never "ready";
        // the request waits for the suspend and then wakes the PC again.
        if !st.checked || !st.host_up || st.phase == "suspending" {
            return false;
        }
        // A backend being stopped for a switch isn't ready either: a request
        // that reached it now would be cut off (or keep the switch waiting).
        // It waits for the switch, then gets its backend back.
        let leaving = match backend {
            Backend::Ollama => st.phase == "stopping ollama",
            Backend::Strata => matches!(st.phase, "stopping strata" | "switching strata model"),
            Backend::Basalt => st.phase == "stopping basalt",
        };
        if leaving {
            return false;
        }
        match backend {
            Backend::Ollama => {
                st.ollama_up
                    && (!excl || want.coexist || !st.strata_up)
                    && model.is_none_or(|m| st.ollama_ready(m, want.num_ctx()))
            }
            Backend::Strata => {
                let ollama_in_the_way = st.ollama_up && (!self.cfg.power.embeddings_keep_strata || st.ollama_blocks_gpu());
                st.strata_up
                    && st.strata_warm
                    && (!excl || !ollama_in_the_way)
                    && model.is_none_or(|m| st.strata_loaded.as_deref() == Some(m))
            }
            Backend::Basalt => {
                let ollama_in_the_way = st.ollama_up && (!self.cfg.power.embeddings_keep_strata || st.ollama_blocks_gpu());
                let strata_in_the_way = st.strata_up;
                st.basalt_up
                    && (!excl || (!ollama_in_the_way && !strata_in_the_way))
                    && model.is_none_or(|m| st.basalt_loaded.iter().any(|x| x.as_str() == m))
            }
        }
    }

    /// Make sure the PC is awake, the right service runs and (if given) the model is loaded.
    ///
    /// The transition runs in its own task: if the client gives up (timeout,
    /// closed tab), the wake/start/load still completes and the state stays
    /// consistent, instead of being cancelled halfway through.
    pub async fn ensure_ready(self: &Arc<Self>, backend: Backend, model: Option<&str>) -> Result<()> {
        self.ensure_ready_for(backend, Want::model(model)).await
    }

    pub async fn ensure_ready_for(self: &Arc<Self>, backend: Backend, want: Want) -> Result<()> {
        // The cached /api/ps can be a poll interval old (Ollama unloads models on
        // its own keep_alive): check it now, so a load is never silent.
        if backend == Backend::Ollama && want.model.is_some() && self.state().ollama_up {
            self.refresh_ps().await;
        }
        // Likewise Strata may have unloaded its model by itself (its own
        // `idle_unload_s`): ask its /health, so the reload is a visible step.
        // No answer, and nothing listens: stopped behind the proxy's back.
        if backend == Backend::Strata
            && self.state().strata_up
            && self.update_strata_health(Duration::from_millis(1500)).await.is_none()
            && !self.strata_alive_patient().await
        {
            self.strata_gone();
        }
        // Basalt's router may have swapped/unloaded behind our back: refresh its
        // loaded set now, so a load is never silent (and a dead server is restarted).
        if backend == Backend::Basalt && self.state().basalt_up {
            if !self.refresh_basalt().await && !self.basalt_alive_patient().await {
                let mut st = self.state();
                if st.basalt_up {
                    info!("Basalt doesn't answer any more: it will be started again");
                }
                st.basalt_up = false;
                st.basalt_loaded.clear();
                st.basalt_statuses.clear();
                st.update_idle();
            }
        }
        if self.is_ready_for(backend, &want) {
            return Ok(());
        }
        let me = self.clone();
        let task = tokio::spawn(async move {
            let _guard = match me.transition.try_lock() {
                Ok(g) => g,
                Err(_) => {
                    let phase = me.state().phase;
                    if phase != "idle" {
                        me.say(format!("⏳ Waiting for the current operation to finish ({phase})…"));
                    }
                    me.transition.lock().await
                }
            };
            // Whoever held the lock may have done exactly this already.
            if me.is_ready_for(backend, &want) {
                return Ok(());
            }
            me.state().phase = "starting";
            let res = me.ensure_ready_locked(backend, &want).await;
            let mut st = me.state();
            st.checked |= res.is_ok(); // it probed everything it relies on
            st.phase = "idle";
            st.strata_loading = None;
            if backend == Backend::Basalt {
                st.basalt_loading = None;
            }
            st.last_error = res.as_ref().err().map(|e| format!("{e:#}"));
            if res.is_err() {
                st.error_count += 1;
            }
            st.update_idle();
            res
        });
        task.await.map_err(|e| anyhow!("transition task failed: {e}"))?
    }

    async fn ensure_ready_locked(&self, backend: Backend, want: &Want) -> Result<()> {
        let c = &self.cfg;
        let model = want.model.as_deref();
        if !self.host_reachable().await {
            self.state().phase = "waking";
            self.step_limited(&format!("💤 Waking {} (Wake-on-LAN)", c.pc.name), Some(c.pc.wake_timeout_secs), self.wake_host())
                .await?;
            self.state().cache.woken_by_proxy = true;
            self.persist();
        }
        self.state().host_up = true;

        match backend {
            Backend::Ollama => {
                // Model management and (optionally) embeddings run next to Strata.
                if c.power.exclusive_backends && !want.coexist && self.cfg.strata.enabled && self.strata_alive().await {
                    self.state().phase = "stopping strata";
                    self.let_answers_finish(Backend::Strata).await;
                    // A failed stop is reported but not fatal.
                    let _ = self.step("Stopping Strata", self.stop_strata()).await;
                }
                if c.power.exclusive_backends && !want.coexist && c.basalt.enabled && self.basalt_alive().await {
                    self.state().phase = "stopping basalt";
                    self.let_answers_finish(Backend::Basalt).await;
                    let _ = self.step("Stopping Basalt", self.stop_basalt()).await;
                }
                if !self.ollama_alive().await {
                    self.state().phase = "starting ollama";
                    self.step_limited(
                        "Starting Ollama",
                        Some(c.ollama.ready_timeout_secs),
                        self.start_and_wait("Ollama", &c.ollama.start_cmd, &supervisor_of_cmd(&c.ollama.start_cmd), &c.ollama.url, c.ollama.ready_timeout_secs, || async {
                            Ok(if self.ollama_alive().await { Wait::Up } else { Wait::Down("no answer".into()) })
                        }),
                    )
                    .await?;
                }
                self.refresh_ollama().await;
                if let Some(m) = model {
                    let (loaded, ctx_now) = {
                        let st = self.state();
                        let e = ps_entry(&st.ollama_ps, m);
                        (e.is_some(), e.and_then(|e| e.get("context_length")).and_then(Value::as_u64))
                    };
                    if !self.state().ollama_ready(m, want.num_ctx()) {
                        self.state().phase = "loading model";
                        let label = match (want.num_ctx(), loaded, ctx_now) {
                            (Some(n), true, Some(old)) => format!("Reloading {m} with context {n} (was {old})"),
                            (Some(n), _, _) => format!("Loading {m} (context {n})"),
                            _ => format!("Loading {m}"),
                        };
                        self.step_limited(&label, Some(c.ollama.load_timeout_secs), self.ollama_preload(m, want))
                            .await?;
                        // Loaded again after an eject: it counts as loaded again.
                        self.state().ollama_ejected.remove(&normalize_tag(m));
                        self.refresh_ollama().await;
                        // Remember what this num_ctx really gives, so a capped value
                        // doesn't look like a different context on every message.
                        if let Some(n) = want.num_ctx() {
                            let got = {
                                let st = self.state();
                                ps_entry(&st.ollama_ps, m).and_then(|e| e.get("context_length")).and_then(Value::as_u64)
                            };
                            if let Some(got) = got {
                                self.state().ctx_seen.insert(normalize_tag(m), (n, got));
                                if got != n {
                                    self.say(format!(
                                        "ℹ️ Ollama runs {m} with context {got} (asked for {n}; Ollama caps it to what the model supports)"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            Backend::Strata => {
                if c.power.exclusive_backends && c.basalt.enabled && self.basalt_alive().await {
                    self.state().phase = "stopping basalt";
                    self.let_answers_finish(Backend::Basalt).await;
                    let _ = self.step("Stopping Basalt", self.stop_basalt()).await;
                }
                let ollama_in_the_way = c.power.exclusive_backends
                    && c.ollama.enabled
                    && self.ollama_alive().await
                    && (!c.power.embeddings_keep_strata || {
                        self.refresh_ollama().await;
                        self.state().ollama_blocks_gpu()
                    });
                if ollama_in_the_way {
                    self.state().phase = "stopping ollama";
                    self.let_answers_finish(Backend::Ollama).await;
                    let _ = self.step("Stopping Ollama", self.run_cmd("stop Ollama", &c.ollama.stop_cmd)).await;
                    let mut st = self.state();
                    st.ollama_up = false;
                    st.ollama_ps.clear();
                }
                // After a wake: read the models' run configs (keys, served ids) and
                // the presets before starting anything.
                if self.state().last_discovery.is_none() {
                    if let Err(e) = self.read_strata_setup().await {
                        warn!("could not read the Strata setup: {e:#}");
                    }
                }
                let id = match model {
                    Some(m) => Some(m.to_string()),
                    None => self.strata_ids().into_iter().next(),
                };
                let Some(id_ref) = id.as_deref() else {
                    bail!("no Strata model: none is configured and no usable `strata launch` preset was found (see the proxy log)");
                };
                if self.sc().model(id_ref).is_none() {
                    bail!("unknown Strata model '{id_ref}' (known: {})", self.strata_ids().join(", "));
                }
                // A specific model was asked for and Strata runs another one: switch.
                if let Some(want) = model {
                    if self.strata_alive().await {
                        self.refresh_strata().await;
                        let (live, running) = {
                            let st = self.state();
                            (st.strata_live.clone(), st.strata_running.clone())
                        };
                        // Unknown (e.g. it doesn't list models yet, or rejects our key):
                        // don't trust it to be the right model; restart it.
                        // Matched by the id Strata reports (`served_id`). Two presets
                        // of the same model report the same id: then what the
                        // proxy started tells them apart.
                        let target = self.sc().served(want).to_string();
                        let serving = match running.as_deref() {
                            Some(r) if r == want => live.is_empty() || live.contains(&target),
                            Some(_) => false,
                            None => live.contains(&target),
                        };
                        if !serving {
                            let from = running.or_else(|| live.first().cloned()).unwrap_or_else(|| "another model".into());
                            self.state().phase = "switching strata model";
                            self.say(format!("🔁 Switching Strata model: {from} → {want}"));
                            self.let_answers_finish(Backend::Strata).await;
                            let stopped = self.step(&format!("Stopping Strata ({from})"), self.stop_strata()).await;
                            // Wait for the old instance to release the port; never send
                            // requests for the new model to the old one.
                            let gone = self
                                .wait_for("the old Strata instance to stop", 60, || async { !self.strata_alive().await })
                                .await;
                            if gone.is_err() {
                                let why = stopped.err().map(|e| format!(": {e:#}")).unwrap_or_default();
                                bail!("could not stop Strata ({from}) to switch to {want}{why}");
                            }
                        }
                    }
                }
                if !self.strata_alive_patient().await {
                    {
                        let mut st = self.state();
                        st.phase = "starting strata";
                        st.strata_loading = Some(id.clone().unwrap_or_default());
                        st.strata_warm = false;
                    }
                    let label = format!("Starting Strata ({})", id.as_deref().unwrap_or("default model"));
                    let start_cmd = self.sc().start_cmd_for(id.as_deref());
                    let sup = self.strata_supervisor(id.as_deref());
                    let r = self
                        .step_limited(
                            &label,
                            Some(self.cfg.strata.ready_timeout_secs),
                            self.start_and_wait("Strata", &start_cmd, &sup, &self.cfg.strata.url, self.cfg.strata.ready_timeout_secs, || async {
                                match self.probe_strata().await {
                                    StrataProbe::Ready => Ok(Wait::Up),
                                    StrataProbe::Answering(code) => {
                                        debug!("Strata is up but answered {code} (0 = busy); continuing");
                                        Ok(Wait::Up)
                                    }
                                    StrataProbe::NotStrata => Err(anyhow!(
                                        "something else answers on {} but is not Strata: Basalt defaults to \
                                         the same port. Stop it, or give the two backends different ports \
                                         ([strata] url / [basalt] url)",
                                        self.cfg.strata.url
                                    )),
                                    StrataProbe::Unauthorized(code) => Err(anyhow!(
                                        "Strata rejected the proxy's API key (HTTP {code}): the proxy sends the key \
                                         from the model's run config, and its server uses another one (e.g. \
                                         STRATA_API_KEY in its environment). A server started by a start_cmd must \
                                         serve without a key"
                                    )),
                                    StrataProbe::HostRefused(why) => Err(anyhow!(
                                        "Strata refuses the host name in [strata] url ({}): {why}. Use the PC's IP \
                                         address in [strata] url, or add the name to \"allowed_hosts\" in the model's \
                                         Strata config (or STRATA_ALLOWED_HOSTS), or serve it with an API key \
                                         (strata launch --preset NAME --api-key KEY --save-preset NAME)",
                                        self.cfg.strata.url
                                    )),
                                    StrataProbe::Down(why) => Ok(Wait::Down(why)),
                                }
                            }),
                        )
                        .await;
                    self.state().strata_loading = None;
                    if let Err(e) = r {
                        // Don't leave a half-started instance behind for the next request.
                        self.state().strata_running = id.clone();
                        if let Err(stop) = self.stop_strata().await {
                            debug!("stopping the failed Strata instance: {stop:#}");
                        }
                        return Err(e);
                    }
                    self.state().strata_running = id.clone();
                }
                self.refresh_strata().await;
                // Strata runs but its model isn't in memory (after an eject, its own
                // idle unload, a `lazy_load` start): load it now, as a visible step.
                if self.update_strata_health(Duration::from_secs(5)).await == Some(false) {
                    let what = id.as_deref().unwrap_or("the model");
                    self.state().strata_loading = Some(id.clone().unwrap_or_default());
                    let loaded = self
                        .step_limited(&format!("Loading {what} into memory"), Some(self.cfg.strata.ready_timeout_secs), self.strata_load_model())
                        .await;
                    self.state().strata_loading = None;
                    // Not fatal (e.g. the GPU is still busy): a request then waits
                    // for Strata itself, and a preheat leaves it for the next one.
                    if let Err(e) = loaded {
                        warn!("loading the Strata model: {e:#}");
                    }
                }
                // No model asked for: whatever already runs is fine, and is what's loaded.
                let id = if model.is_none() { self.state().strata_running.clone().or(id) } else { id };
                if let Some(want) = id.as_deref() {
                    let live = self.state().strata_live.clone();
                    let target = self.sc().served(want).to_string();
                    if !live.is_empty() && !live.contains(&target) {
                        self.say(format!(
                            "⚠️ Strata is running but reports [{}], not '{target}' ('{want}'). For a model with a start_cmd, its id must be the one its server reports.",
                            live.join(", ")
                        ));
                    }
                }
                let mut st = self.state();
                st.strata_up = true;
                if id.is_some() {
                    st.strata_loaded = id;
                }
                st.strata_last_used = Some(Instant::now());
                // Otherwise strata_forward says it once Strata answers.
                let warm = st.strata_warm;
                drop(st);
                if warm {
                    self.say("Ready.");
                }
                return Ok(());
            }
            Backend::Basalt => {
                // Stop the other backends first (they share the GPU and, for
                // Strata, the same default port).
                if c.power.exclusive_backends && c.strata.enabled && self.strata_alive().await {
                    self.state().phase = "stopping strata";
                    self.let_answers_finish(Backend::Strata).await;
                    let _ = self.step("Stopping Strata", self.stop_strata()).await;
                }
                let ollama_in_the_way = c.power.exclusive_backends
                    && c.ollama.enabled
                    && self.ollama_alive().await
                    && (!c.power.embeddings_keep_strata || {
                        self.refresh_ollama().await;
                        self.state().ollama_blocks_gpu()
                    });
                if ollama_in_the_way {
                    self.state().phase = "stopping ollama";
                    self.let_answers_finish(Backend::Ollama).await;
                    let _ = self.step("Stopping Ollama", self.run_cmd("stop Ollama", &c.ollama.stop_cmd)).await;
                    let mut st = self.state();
                    st.ollama_up = false;
                    st.ollama_ps.clear();
                }
                // After a wake: read Basalt's config (models, port) and key
                // file before starting anything.
                if self.state().basalt_last_discovery.is_none() {
                    if let Err(e) = self.read_basalt_setup().await {
                        warn!("could not read the Basalt setup: {e:#}");
                    }
                }
                let bc = self.bc();
                let id = match model {
                    Some(m) => Some(self.basalt_canonical(m)),
                    None => bc.models.first().map(|m| m.id.clone()),
                };
                let Some(id_ref) = id.as_deref() else {
                    bail!("no Basalt model: none is configured and none was found in {} on the PC (see the proxy log)", c.basalt.config_path);
                };
                if bc.model(id_ref).is_none() {
                    bail!("unknown Basalt model '{id_ref}' (known: {})", self.basalt_ids().join(", "));
                }
                if !self.basalt_alive_patient().await {
                    self.state().phase = "starting basalt";
                    // Watched as whatever the start command runs: a unit named
                    // by a systemctl/systemd-run command, or — the default
                    // detaches Basalt over plain SSH — by its port alone, its
                    // output going to its log on the PC.
                    let sup = supervisor_of_cmd(&bc.start_command());
                    let r = self
                        .step_limited(
                            "Starting Basalt",
                            Some(c.basalt.ready_timeout_secs),
                            self.start_and_wait("Basalt", &bc.start_command(), &sup, &c.basalt.url, c.basalt.ready_timeout_secs, || async {
                                match self.probe_basalt().await {
                                    BasaltProbe::Ready | BasaltProbe::Answering(_) => Ok(Wait::Up),
                                    BasaltProbe::Unauthorized(code) => Err(anyhow!(
                                        "Basalt rejected the proxy's API key (HTTP {code}): the proxy sends the key \
                                         from [basalt] api_key_file on the PC, and its server uses another one"
                                    )),
                                    BasaltProbe::HostRefused(why) => Err(anyhow!(
                                        "Basalt refuses the host name in [basalt] url ({}): {why}. Use the PC's IP \
                                         address in [basalt] url, or add the name to \"allowed-host\" in Basalt's \
                                         server config",
                                        self.cfg.basalt.url
                                    )),
                                    BasaltProbe::NotBasalt => Err(anyhow!(
                                        "something else answers on {} but is not Basalt (its /health has no \
                                         \"service\": \"basalt\"). Strata defaults to the same port: stop it, or \
                                         give Basalt its own port in its config and [basalt] url",
                                        self.cfg.basalt.url
                                    )),
                                    BasaltProbe::Down(why) => Ok(Wait::Down(why)),
                                }
                            }),
                        )
                        .await;
                    if let Err(e) = r {
                        if let Err(stop) = self.stop_basalt().await {
                            debug!("stopping the failed Basalt instance: {stop:#}");
                        }
                        // With the default start command Basalt runs detached
                        // and has no unit to query: point at its log, where its
                        // output went.
                        if bc.start_cmd.trim().is_empty() {
                            return Err(anyhow!("{e:#}. Basalt's server log on the PC: {}", bc.serve_log()));
                        }
                        return Err(e);
                    }
                }
                self.refresh_basalt().await;
                // Load the asked-for model (or, with none asked for, the first
                // one when nothing is loaded yet): Basalt's router swaps it in.
                let target = {
                    let st = self.state();
                    match model {
                        Some(_) => id.clone(),
                        None => st.basalt_loaded.first().cloned().or_else(|| id.clone()),
                    }
                };
                if let Some(want_id) = target.as_deref() {
                    if !self.state().basalt_loaded.iter().any(|m| m == want_id) {
                        self.state().basalt_loading = Some(want_id.to_string());
                        let loaded = self
                            .step_limited(&format!("Loading {want_id} into memory"), Some(c.basalt.ready_timeout_secs), self.basalt_load_model(want_id))
                            .await;
                        self.state().basalt_loading = None;
                        // Not fatal (e.g. the GPU is still busy): a request then
                        // waits for Basalt itself.
                        if let Err(e) = loaded {
                            warn!("loading the Basalt model: {e:#}");
                        }
                    }
                }
                let mut st = self.state();
                st.basalt_up = true;
                st.basalt_last_used = Some(Instant::now());
                drop(st);
                return Ok(());
            }
        }
        self.say("Ready.");
        Ok(())
    }

    /// After an eject from Open WebUI: if `eject_suspends` is on and nothing
    /// else is loaded, suspend the PC after `eject_grace_secs` unless a new
    /// request arrives first.
    pub fn after_eject(&self) {
        let c = &self.cfg.power;
        if !c.eject_suspends {
            return;
        }
        let mut st = self.state();
        if st.keep_awake {
            info!("eject: keep-awake is on, the PC stays awake");
            return;
        }
        if st.host_up && !st.ollama_holds_model() && st.strata_loaded.is_none() && st.basalt_loaded.is_empty() {
            info!("eject: suspending {} in {}s unless something new is loaded", self.cfg.pc.name, c.eject_grace_secs);
            st.eject_suspend_at = Some(Instant::now() + Duration::from_secs(c.eject_grace_secs));
        }
    }

    /// `/proxy/keep-awake`: cancel the sleep countdown — while the flag is on the
    /// PC is never auto-suspended (no idle suspend, no eject fuse) until it sleeps
    /// or the countdown is resumed. Resuming starts a fresh idle countdown.
    /// Returns whether a pending eject sleep was cancelled.
    pub fn set_keep_awake(&self, on: bool) -> bool {
        let mut st = self.state();
        st.keep_awake = on;
        let cancelled_eject = st.eject_suspend_at.take().is_some();
        if !on {
            st.idle_since = None; // count down from now, not from the stale timer
            st.update_idle();
        }
        cancelled_eject
    }

    /// llama.cpp-style residency for a Strata model id: loaded / loading / unloaded.
    pub fn strata_status(&self, id: &str) -> &'static str {
        let id = &self.strata_canonical(id);
        let st = self.state();
        let running_it = st.host_up && st.strata_up && st.strata_loaded.as_deref() == Some(id);
        if st.strata_loading.as_deref() == Some(id) || (running_it && !st.strata_warm) {
            "loading" // started, but its model isn't loaded yet (per /health)
        } else if running_it {
            "loaded"
        } else {
            "unloaded"
        }
    }

    /// Stop the services and suspend the PC. Caller must hold the transition lock.
    async fn suspend_locked(&self, force: bool) {
        let c = &self.cfg;
        {
            let mut st = self.state();
            st.phase = "suspending";
        }
        self.say(format!("😴 Putting {} to sleep{}…", self.cfg.pc.name, if force { " (requested)" } else { " (idle)" }));
        if c.power.stop_services_before_suspend {
            if c.ollama.enabled && !c.ollama.stop_cmd.trim().is_empty() {
                let _ = self.step("Stopping Ollama", self.run_cmd("stop Ollama", &c.ollama.stop_cmd)).await;
            }
            let running = self.state().strata_running.clone();
            if self.cfg.strata.enabled && !self.sc().stop_cmd_for(running.as_deref()).trim().is_empty() {
                let _ = self.step("Stopping Strata", self.stop_strata()).await;
            }
            if self.cfg.basalt.enabled && self.state().basalt_up {
                let _ = self.step("Stopping Basalt", self.stop_basalt()).await;
            }
        }
        if !force && self.state().inflight > 0 {
            info!("a request arrived while stopping services; not suspending");
            self.state().phase = "idle";
            return;
        }
        // Only now that we are really going to sleep: report the backends down.
        // (Marking them down before the stop attempts would leave a stale "down"
        // state behind if the suspend is aborted or does not take effect.)
        {
            let mut st = self.state();
            st.ollama_up = false;
            st.strata_up = false;
            st.basalt_up = false;
            st.ollama_ps.clear();
            st.strata_loaded = None;
            st.basalt_loaded.clear();
        }
        // The SSH session usually dies as the machine goes down; that's expected.
        if let Err(e) = self.remote.run(&c.power.suspend_cmd, Duration::from_secs(20)).await {
            debug!("suspend command: {e:#}");
        }
        let start = Instant::now();
        let mut down = false;
        while start.elapsed() < Duration::from_secs(60) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !self.host_reachable().await {
                down = true;
                break;
            }
        }
        {
            let mut st = self.state();
            if down {
                st.mark_down();
                drop(st);
                self.say(format!("💤 {} is asleep", self.cfg.pc.name));
                st = self.state();
            } else {
                warn!("the PC is still reachable 60s after the suspend command");
                st.last_error = Some("suspend did not take effect".into());
                st.error_count += 1;
                st.idle_since = Some(Instant::now()); // retry after another idle period
                // The backends may still be running: let the next monitor tick
                // probe them again instead of trusting the flags we just cleared.
                st.checked = false;
            }
            st.phase = "idle";
        }
        self.persist();
    }

    /// Wake the PC without starting a backend. Like any wake by the proxy, it
    /// goes back to sleep after `idle_shutdown_secs` if nothing gets loaded.
    pub async fn ensure_awake(self: &Arc<Self>) -> Result<()> {
        {
            let st = self.state();
            if st.host_up && st.phase != "suspending" {
                return Ok(());
            }
        }
        let me = self.clone();
        let task = tokio::spawn(async move {
            let _guard = me.transition.lock().await;
            if !me.host_reachable().await {
                me.state().phase = "waking";
                let r = me
                    .step_limited(&format!("💤 Waking {} (Wake-on-LAN)", me.cfg.pc.name), Some(me.cfg.pc.wake_timeout_secs), me.wake_host())
                    .await;
                me.state().phase = "idle";
                if let Err(e) = r {
                    {
                        let mut st = me.state();
                        st.last_error = Some(format!("{e:#}"));
                        st.error_count += 1;
                    }
                    return Err(e);
                }
                me.state().cache.woken_by_proxy = true;
                me.persist();
            }
            let mut st = me.state();
            st.host_up = true;
            st.update_idle();
            Ok(())
        });
        task.await.map_err(|e| anyhow!("wake task failed: {e}"))?
    }

    pub async fn suspend_now(&self) {
        let _g = self.transition.lock().await;
        self.suspend_locked(true).await;
    }

    // -------------------------------------------------------------- monitor

    pub async fn monitor(self: Arc<Self>) {
        let mut iv = tokio::time::interval(Duration::from_secs(self.cfg.power.poll_interval_secs.max(1)));
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            iv.tick().await;
            // Skip while a wake/load/suspend is in progress; it owns the state.
            let Ok(_g) = self.transition.try_lock() else {
                continue;
            };
            self.tick().await;
        }
    }

    async fn tick(&self) {
        let c = &self.cfg;
        if !self.host_reachable().await {
            let (was_up, down) = {
                let mut st = self.state();
                st.host_fails += 1;
                (st.host_up, !st.host_up || st.host_fails >= DOWN_AFTER_FAILED_POLLS)
            };
            if down {
                self.state().mark_down();
                if was_up {
                    self.persist();
                }
            } else {
                debug!("PC did not answer a health check; waiting for more failures before marking it down");
            }
            return;
        }
        let first_seen = {
            let mut st = self.state();
            st.host_fails = 0;
            let first = !st.host_up;
            st.host_up = true;
            first
        };
        if first_seen {
            info!("{} is awake", self.cfg.pc.name);
        }
        // The Strata setup (presets, run configs): on every wake, and every 10 min while awake.
        let due = self.reads_strata_setup() && self.state().last_discovery.is_none_or(|t| t.elapsed() >= PRESET_REFRESH);
        let mut discovery_ok = true;
        if due {
            discovery_ok = match self.read_strata_setup().await {
                Ok(()) => true,
                Err(e) => {
                    warn!("could not read the Strata setup: {e:#}");
                    false
                }
            };
        }
        // Basalt's config (models, port) and key file: on every wake, and every 10 min while awake.
        let due_b = self.reads_basalt_setup() && self.state().basalt_last_discovery.is_none_or(|t| t.elapsed() >= PRESET_REFRESH);
        if due_b {
            discovery_ok &= match self.read_basalt_setup().await {
                Ok(()) => true,
                Err(e) => {
                    warn!("could not read the Basalt setup: {e:#}");
                    false
                }
            };
        }
        let o = c.ollama.enabled && self.refresh_ollama().await;
        // Strata answering 503 (its engine restarting) is up, just not ready.
        let s = self.cfg.strata.enabled && (self.refresh_strata().await || self.strata_alive().await);
        if s {
            self.update_strata_health(Duration::from_secs(5)).await;
        }
        let b = self.cfg.basalt.enabled && self.refresh_basalt().await;
        let mut idle_ejected: Option<String> = None;
        let mut idle_ejected_basalt: Vec<String> = Vec::new();
        let should_suspend = {
            let mut st = self.state();
            // A backend busy with a request may answer health checks slowly;
            // only count failures while it is idle, and only act on a streak.
            let busy = st.inflight > 0;
            if o {
                st.ollama_fails = 0;
            } else if c.ollama.enabled && st.ollama_up && !busy {
                st.ollama_fails += 1;
            }
            if !o && (!st.ollama_up || st.ollama_fails >= DOWN_AFTER_FAILED_POLLS) {
                st.ollama_up = false;
                st.ollama_ps.clear();
            }
            if s {
                st.strata_fails = 0;
            } else if self.cfg.strata.enabled && st.strata_up && !busy {
                st.strata_fails += 1;
            }
            if !s && (!st.strata_up || st.strata_fails >= DOWN_AFTER_FAILED_POLLS) {
                st.strata_up = false;
                st.strata_loaded = None;
                st.strata_running = None;
                st.strata_live.clear();
                st.strata_warm = false;
            }
            if b {
                st.basalt_fails = 0;
            } else if self.cfg.basalt.enabled && st.basalt_up && !busy {
                st.basalt_fails += 1;
            }
            if !b && (!st.basalt_up || st.basalt_fails >= DOWN_AFTER_FAILED_POLLS) {
                st.basalt_up = false;
                st.basalt_loaded.clear();
                st.basalt_statuses.clear();
            }
            if let (Some(m), Some(t)) = (&st.strata_loaded, st.strata_last_used) {
                let limit = match st.strata_keep {
                    Some(KeepAlive::Forever) => None,
                    Some(KeepAlive::For(d)) => Some(d),
                    // Unload is applied when its request ends; until then, the default.
                    Some(KeepAlive::Unload) | None => Some(Duration::from_secs(self.sc().idle_unload_secs_for(m))),
                };
                if let Some(limit) = limit.filter(|l| st.inflight == 0 && t.elapsed() >= *l) {
                    info!("Strata unused for {}: reporting its model as ejected", fmt_secs(limit.as_secs()));
                    idle_ejected = st.strata_loaded.take();
                    st.strata_keep = None;
                }
            }
            if !st.basalt_loaded.is_empty() {
                let any_expired = st.basalt_last_used.is_some_and(|t| {
                    let limit = match st.basalt_keep {
                        Some(KeepAlive::Forever) => None,
                        Some(KeepAlive::For(d)) => Some(d),
                        Some(KeepAlive::Unload) | None => Some(Duration::from_secs(self.bc().idle_unload_secs_for(&st.basalt_loaded[0]))),
                    };
                    limit.is_some_and(|l| st.inflight == 0 && t.elapsed() >= l)
                });
                if any_expired {
                    info!("Basalt unused: reporting its loaded model(s) as ejected");
                    idle_ejected_basalt = std::mem::take(&mut st.basalt_loaded);
                    st.basalt_keep = None;
                }
            }
            st.update_idle();
            let nothing_loaded = !st.ollama_holds_model() && st.strata_loaded.is_none() && st.basalt_loaded.is_empty();
            if !nothing_loaded {
                st.eject_suspend_at = None;
            }
            // A failed discovery leaves the model list stale: don't claim the
            // proxy has verified everything it relies on.
            st.checked = discovery_ok;
            // Keep-awake cancels every countdown: no eject fuse, no idle suspend.
            if st.keep_awake {
                false
            } else {
                let eject_due = st.eject_suspend_at.is_some_and(|t| Instant::now() >= t) && st.inflight == 0;
                if eject_due {
                    st.eject_suspend_at = None;
                }
                eject_due
                    || c.power.auto_suspend
                    && st.inflight == 0
                    && (st.cache.woken_by_proxy || !c.power.only_suspend_if_woken_by_proxy)
                    && st
                        .idle_since
                        .map(|t| t.elapsed() >= Duration::from_secs(c.power.idle_shutdown_secs))
                        .unwrap_or(false)
            }
        };
        if let Some(m) = idle_ejected {
            self.strata_unload_model(Some(&m)).await;
        }
        if !idle_ejected_basalt.is_empty() {
            self.basalt_unload_model(&idle_ejected_basalt).await;
        }
        if should_suspend {
            self.suspend_locked(false).await;
        }
    }

    pub fn status(&self) -> Value {
        let st = self.state();
        let c = &self.cfg;
        let idle_for = st.idle_since.map(|t| t.elapsed().as_secs());
        let may_suspend = !st.keep_awake
            && c.power.auto_suspend
            && (st.cache.woken_by_proxy || !c.power.only_suspend_if_woken_by_proxy);
        json!({
            "pc_name": self.cfg.pc.name,
            "host_up": st.host_up,
            "ollama_up": st.ollama_up,
            "strata_up": st.strata_up,
            "basalt_up": st.basalt_up,
            "basalt_loaded": st.basalt_loaded,
            "basalt_loading": st.basalt_loading.is_some(),
            "basalt_loading_model": st.basalt_loading,
            "basalt_ready": st.basalt_up && !st.basalt_loaded.is_empty(),
            "phase": st.phase,
            "woken_by_proxy": st.cache.woken_by_proxy,
            "inflight": st.inflight,
            "ollama_loaded": st.ollama_ps.iter().filter_map(|m| m.get("name").cloned()).collect::<Vec<_>>(),
            "strata_loaded": st.strata_loaded,
            "strata_running": st.strata_running,
            "strata_loading": st.strata_loading.is_some(),
            "strata_ready": st.strata_up && st.strata_warm && st.strata_loading.is_none(),
            // Models that answer right away: Ollama's loaded ones, Strata's
            // once its weights are loaded, and Basalt's loaded ones.
            "ready_models": st.ollama_ps.iter().filter_map(|m| m.get("name").cloned())
                .chain(st.strata_loaded.clone().filter(|_| st.strata_up && st.strata_warm && st.strata_loading.is_none()).map(Value::from))
                .chain(st.basalt_loaded.clone().into_iter().filter(|_| st.basalt_up).map(Value::from))
                .collect::<Vec<_>>(),
            "strata_loading_model": st.strata_loading,
            "strata_keep_alive": match st.strata_keep {
                Some(KeepAlive::Forever) => json!("forever"),
                Some(KeepAlive::For(d)) => json!(d.as_secs()),
                Some(KeepAlive::Unload) => json!(0),
                None => Value::Null,
            },
            "eject_suspend_in_secs": st.eject_suspend_at.map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
            "keep_awake": st.keep_awake,
            "idle_for_secs": idle_for,
            "suspend_in_secs": idle_for
                .filter(|_| may_suspend)
                .map(|s| c.power.idle_shutdown_secs.saturating_sub(s)),
            "last_error": st.last_error,
            "error_count": st.error_count,
            "cached_models": {
                "ollama": st.cache.ollama_models.iter().filter_map(|m| m.get("name").cloned()).collect::<Vec<_>>(),
                "strata": self.sc().models.iter().map(|m| json!(m.id)).collect::<Vec<_>>(),
                "basalt": self.bc().models.iter().map(|m| json!(m.id)).collect::<Vec<_>>(),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strata_aliases_are_not_models() {
        let dir = std::env::temp_dir().join(format!("owp-test-{}", std::process::id()));
        let text = format!(
            "data_dir = {:?}\n[pc]\nhost = \"127.0.0.1\"\nmac = \"AA:BB:CC:DD:EE:FF\"\nexec = \"local\"\n\
             [[strata.models]]\nid = \"big\"\nprofile = \"big\"\n",
            dir.display().to_string()
        );
        let mut cfg: Config = toml::from_str(&text).unwrap();
        cfg.finalize().unwrap();
        let ctl = Controller::new(cfg).unwrap();
        {
            let mut st = ctl.state();
            st.cache.strata_models = vec![json!({"id": "big"}), json!({"id": "big-alias"}), json!({"id": "img"})];
            st.cache.strata_aliases.insert("big-alias".into(), "big".into());
            st.cache.strata_aliases.insert("img".into(), "big".into());
        }
        assert_eq!(ctl.strata_ids(), vec!["big".to_string()]);
        assert!(ctl.is_strata_model("big-alias"));
        assert_eq!(ctl.status()["cached_models"]["strata"], json!(["big"]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn systemd_unit_parsing() {
        assert_eq!(systemd_unit("systemctl --user start ollama@gpu0"), Some((true, "ollama@gpu0".into())));
        assert_eq!(systemd_unit("sudo systemctl start ollama"), Some((false, "ollama".into())));
        assert_eq!(systemd_unit("systemctl --user start 'ollama@x.y'"), Some((true, "ollama@x.y".into())));
        assert_eq!(systemd_unit("/usr/bin/systemctl --user --no-block start ollama"), Some((true, "ollama".into())));
        assert_eq!(systemd_unit("~/bin/run-ollama.sh"), None);
        assert_eq!(systemd_unit("curl -X POST http://x/start"), None);
        assert_eq!(systemd_unit("systemctl --user start $(evil)"), None);
        // systemd-run: a start command can still run a transient unit.
        assert_eq!(
            systemd_unit("cd ~/x && systemd-run --user --collect --unit=switchyard-basalt --property=WorkingDirectory=$PWD '/b/basalt' serve --config '/b/c.json'"),
            Some((true, "switchyard-basalt".into()))
        );
        assert_eq!(systemd_unit("systemd-run --unit=foo.service true"), Some((false, "foo.service".into())));
        assert_eq!(systemd_unit("systemd-run --unit=$(evil) true"), None);
    }

    #[test]
    fn run_configs_read_like_strata_does() {
        assert_eq!(served_name(&json!({"model_name": "qwen-coder-iq4_xs", "arch": "qwen35moe"})), "qwen-coder-iq4_xs");
        assert_eq!(served_name(&json!({"arch": "qwen35moe"})), "qwen3.6-35b-a3b");
        assert_eq!(served_name(&json!({})), "qwen3.8-flash-next");
        assert_eq!(run_config_key(&json!({"api_key": "sk-1"})), Some("sk-1".into()));
        assert_eq!(run_config_key(&json!({"api_key": " k1 , k2"})), Some("k1".into()));
        assert_eq!(run_config_key(&json!({"api_key": ["", "k3"]})), Some("k3".into()));
        assert_eq!(run_config_key(&json!({"api_key": "none"})), None);
        assert_eq!(run_config_key(&json!({})), None);
        assert_eq!(json_in("noise\n{\"a\": 1}\n"), Some(json!({"a": 1})));
        assert_eq!(json_in("no json"), None);
    }

    #[test]
    fn found_presets_join_the_config() {
        let toml = "[pc]\nhost = \"h\"\nmac = \"AA:BB:CC:DD:EE:FF\"\n\
                    [[strata.models]]\nid = \"mine\"\npreset = \"Coder\"\n\
                    [[strata.models]]\nid = \"my  server\"\nstart_cmd = \"x\"\nstop_cmd = \"y\"\n";
        let mut cfg: Config = toml::from_str(toml).unwrap();
        cfg.finalize().unwrap();
        let found = |name: &str| FoundPreset { name: name.into(), profile: preset_profile(name) };
        let run: HashMap<String, RunInfo> = [
            ("launch-coder", "coder", Some("ck")),
            ("launch-big-64k", "big", None),
            ("launch-big-128k", "big", Some("k")),
        ]
        .into_iter()
        .map(|(p, s, k)| (p.to_string(), RunInfo { served: s.into(), key: k.map(String::from) }))
        .collect();
        let mut sc = effective_strata(&cfg.strata, &[found("Coder"), found("Big 64K"), found("Big 128K")], &run);
        // a configured id with spaces too; its own server still gets the id as written
        let srv = sc.models.remove(1);
        assert_eq!((srv.id.as_str(), srv.name.as_deref(), srv.served()), ("my-server", Some("my  server"), "my  server"));
        let ids: Vec<&str> = sc.models.iter().map(|m| m.id.as_str()).collect();
        // the configured Coder entry wins; Open WebUI refuses ids with spaces
        assert_eq!(ids, ["mine", "Big-64K", "Big-128K"]);
        assert_eq!(sc.models[2].name.as_deref(), Some("Big 128K")); // shown as named
        assert_eq!(sc.models[0].name, None);
        assert_eq!(sc.model("Big 128K").map(|m| m.id.as_str()), Some("Big-128K")); // old name still found
        assert_eq!(sc.served("mine"), "coder"); // a configured preset gets its run config too
        assert_eq!(sc.key_for(Some("mine")), Some("ck"));
        assert_eq!(sc.profile_for(Some("Big 128K")), Some("launch-big-128k"));
        assert_eq!(sc.served("Big 64K"), "big");
        assert_eq!(sc.models_serving("big").count(), 2);
        assert_eq!(sc.key_for(Some("Big 128K")), Some("k"));
        assert_eq!(sc.key_for(Some("Big 64K")), None);
        assert_eq!(sc.known_keys(), [Some("ck"), None, Some("k")]);
        // without auto_presets only the configured models
        cfg.strata.auto_presets = false;
        assert_eq!(effective_strata(&cfg.strata, &[found("Big 64K")], &run).models.len(), 2);
    }

    #[test]
    fn registry_ports_are_not_tags() {
        assert_eq!(normalize_tag("registry.local:5000/llama3"), "registry.local:5000/llama3:latest");
        assert_eq!(normalize_tag("registry.local:5000/llama3:8b"), "registry.local:5000/llama3:8b");
        assert_eq!(normalize_tag("hf.co/unsloth/Qwen3-GGUF:Q4_K_M"), "hf.co/unsloth/Qwen3-GGUF:Q4_K_M");
        assert_eq!(normalize_tag("hf.co/unsloth/Qwen3-GGUF"), "hf.co/unsloth/Qwen3-GGUF:latest");
    }

    #[test]
    fn tag_matching() {
        let ps = vec![json!({"name": "qwen3:latest", "model": "qwen3:latest", "context_length": 8192})];
        assert!(ps_entry(&ps, "qwen3").is_some());
        assert!(ps_entry(&ps, "qwen3:latest").is_some());
        assert!(ps_entry(&ps, "qwen3:8b").is_none());
        // context size must match when the request asks for one
        assert!(ps_ready(&ps, "qwen3", None, None));
        assert!(ps_ready(&ps, "qwen3", Some(8192), None));
        assert!(!ps_ready(&ps, "qwen3", Some(32768), None));
        // Ollama capped 32768 to 8192 last time: that is what 32768 gives
        assert!(ps_ready(&ps, "qwen3", Some(32768), Some(&(32768, 8192))));
        assert!(!ps_ready(&ps, "qwen3", Some(65536), Some(&(32768, 8192))));
        let old = vec![json!({"name": "qwen3:latest"})]; // Ollama without context_length
        assert!(ps_ready(&old, "qwen3", Some(32768), None));
    }

    #[test]
    fn old_cache_files_still_load() {
        // A cache.json written before ollama_last_request existed keeps its model list.
        let old = r#"{"ollama_version":"0.12.6","ollama_models":[{"name":"m:latest"}],"strata_models":[],"show":{},"woken_by_proxy":true}"#;
        let c: Cache = serde_json::from_str(old).unwrap();
        assert_eq!(c.ollama_models.len(), 1);
        assert!(c.woken_by_proxy && c.ollama_last_request.is_empty());
    }

    #[test]
    fn keep_alive_parsing() {
        use KeepAlive::*;
        assert_eq!(KeepAlive::parse(&json!(0)), Some(Unload));
        assert_eq!(KeepAlive::parse(&json!("0")), Some(Unload));
        assert_eq!(KeepAlive::parse(&json!("0s")), Some(Unload));
        assert_eq!(KeepAlive::parse(&json!(-1)), Some(Forever));
        assert_eq!(KeepAlive::parse(&json!("-1m")), Some(Forever));
        assert_eq!(KeepAlive::parse(&json!(300)), Some(For(Duration::from_secs(300))));
        assert_eq!(KeepAlive::parse(&json!("30m")), Some(For(Duration::from_secs(1800))));
        assert_eq!(KeepAlive::parse(&json!("1h30m")), Some(For(Duration::from_secs(5400))));
        assert_eq!(KeepAlive::parse(&json!("1.5h")), Some(For(Duration::from_secs(5400))));
        assert_eq!(KeepAlive::parse(&json!("soon")), None);
        assert_eq!(KeepAlive::parse(&json!("5")), Some(For(Duration::from_secs(5))));
        assert_eq!(KeepAlive::parse(&json!(null)), None);
        assert_eq!(KeepAlive::parse(&json!("NaN")), None);
        assert_eq!(KeepAlive::parse(&json!("inf")), Some(Forever));
        assert_eq!(KeepAlive::parse(&json!(1e300)), Some(Forever));
        assert_eq!(KeepAlive::parse(&json!("1e300h")), None);
    }

    #[test]
    fn idle_tracking() {
        let mut st = State { host_up: true, ..Default::default() };
        st.update_idle();
        assert!(st.idle_since.is_some());
        st.inflight = 1;
        st.update_idle();
        assert!(st.idle_since.is_none());
        st.inflight = 0;
        st.strata_loaded = Some("x".into());
        st.update_idle();
        assert!(st.idle_since.is_none());
        st.mark_down();
        assert!(st.strata_loaded.is_none() && !st.host_up);
    }

    #[test]
    fn basalt_configs_read_like_basalt_does() {
        // `//` comments are allowed outside strings; a `//` inside a string is data.
        let text = r#"{
            // one model, 262K
            "version": 2,
            "models": [
                {"model": "/mnt/SSD/basalt-models/Qwen4-35B-A3B-NVFP4.basalt", "alias": "qwen4", "max-context": 262144},
                {"model": "models/Big 128K.basalt"}  // no alias: the file name is the alias
            ],
            "server": {"host": "0.0.0.0", "port": 8080}
        }"#;
        let (found, port) = parse_basalt_config(text).unwrap();
        assert_eq!(port, Some(8080));
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].alias, "qwen4");
        assert_eq!(found[0].context, Some(262144));
        assert_eq!(found[1].alias, "Big 128K");
        assert_eq!(found[1].context, None);
        let kept = strip_json_comments(r#"{"a": "http://x//y"} // note"#);
        assert!(kept.contains("http://x//y"), "{kept}");
        assert_eq!(parse_basalt_config("not json"), None);
        assert_eq!(parse_basalt_config(r#"{"version": 2}"#), None); // no models: refused
    }

    #[test]
    fn basalt_effective_models_carry_aliases() {
        let base = BasaltConfig::default();
        let found = vec![
            FoundBasalt { alias: "qwen4".into(), context: Some(262144) },
            FoundBasalt { alias: "Big 128K".into(), context: None },
        ];
        let bc = effective_basalt(&base, &found);
        let ids: Vec<&str> = bc.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["qwen4", "Big-128K"]);
        assert_eq!(bc.served("qwen4"), "qwen4");
        assert_eq!(bc.served("Big-128K"), "Big 128K");
        assert_eq!(bc.models[1].name.as_deref(), Some("Big 128K"));
        assert_eq!(bc.models[0].context, Some(262144));
        assert!(bc.models.iter().all(|m| m.discovered));
        // A configured entry for the same alias wins (not duplicated).
        let mut base2 = base.clone();
        base2.models.push(BasaltModel {
            id: "mine".into(),
            params: Default::default(),
            idle_unload_secs: Some(60),
            served_id: Some("qwen4".into()),
            discovered: false,
            name: None,
            context: None,
        });
        let bc2 = effective_basalt(&base2, &found);
        assert_eq!(bc2.models.len(), 2);
        assert_eq!(bc2.models[0].idle_unload_secs, Some(60));
    }
}
