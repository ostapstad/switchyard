use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the proxy serves the Ollama API. Point Open WebUI's Ollama connection here.
    #[serde(default = "d_listen")]
    pub listen: String,
    /// Where the model cache, SSH known_hosts and key copy are kept.
    #[serde(default = "d_data_dir")]
    pub data_dir: PathBuf,
    /// Required as `Authorization: Bearer <key>` (or `X-API-Key`) on /proxy/*.
    /// Unset = no authentication (fine on a trusted LAN only).
    #[serde(default)]
    pub control_api_key: Option<String>,
    pub pc: PcConfig,
    #[serde(default)]
    pub ollama: OllamaConfig,
    #[serde(default)]
    pub strata: StrataConfig,
    #[serde(default)]
    pub basalt: BasaltConfig,
    #[serde(default)]
    pub power: PowerConfig,
    #[serde(default)]
    pub ui: UiConfig,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExecMode {
    /// Run control commands on the PC over SSH (normal operation).
    #[default]
    Ssh,
    /// Run control commands locally with `sh -c` (testing, or proxy on the PC itself).
    Local,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcConfig {
    /// What the proxy calls the PC in its messages (chat progress, status, replies).
    #[serde(default = "d_pc_name")]
    pub name: String,
    /// IP or hostname of the AI PC.
    pub host: String,
    /// MAC address of the AI PC's wired NIC, e.g. "AA:BB:CC:DD:EE:FF".
    pub mac: String,
    /// Where magic packets are sent (host:port). Subnet broadcast is most reliable.
    #[serde(default = "d_wol_targets")]
    pub wol_targets: Vec<String>,
    #[serde(default = "d_5")]
    pub wol_resend_secs: u64,
    #[serde(default = "d_180")]
    pub wake_timeout_secs: u64,
    #[serde(default)]
    pub ssh_user: String,
    #[serde(default = "d_22")]
    pub ssh_port: u16,
    /// Private key used to log into the PC (mounted into the container).
    #[serde(default)]
    pub ssh_key: Option<PathBuf>,
    #[serde(default)]
    pub ssh_extra_args: Vec<String>,
    #[serde(default)]
    pub exec: ExecMode,
    /// TCP port used to decide whether the PC is awake. Defaults to ssh_port.
    #[serde(default)]
    pub probe_port: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OllamaConfig {
    pub enabled: bool,
    /// Defaults to http://<pc.host>:11434
    pub url: String,
    pub start_cmd: String,
    pub stop_cmd: String,
    /// Key clients (Open WebUI's Ollama connection, "Key" field) must send as
    /// `Authorization: Bearer <key>` on the Ollama API port. Unset = open, like Ollama.
    pub client_api_key: Option<String>,
    /// How long to wait for the Ollama API after starting the service.
    pub ready_timeout_secs: u64,
    /// How long a model load may take.
    pub load_timeout_secs: u64,
    /// keep_alive used when the proxy preloads a model (None = Ollama default).
    pub keep_alive: Option<String>,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            url: String::new(),
            client_api_key: None,
            start_cmd: "sudo systemctl start ollama".into(),
            stop_cmd: "sudo systemctl stop ollama".into(),
            ready_timeout_secs: 120,
            load_timeout_secs: 900,
            keep_alive: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StrataConfig {
    pub enabled: bool,
    /// Where the proxy serves Strata's OpenAI-compatible API. Add this as a
    /// separate "OpenAI API" connection in Open WebUI: http://<server>:8090/v1
    pub listen: String,
    /// Strata on the PC. Defaults to http://<pc.host>:8080
    pub url: String,
    /// Key clients (Open WebUI) must send to the proxy's Strata port.
    /// Unset = the port is open to anyone who can reach it.
    pub client_api_key: Option<String>,
    /// The `strata` command on the PC (Strata 0.2's Terminal).
    pub cli: String,
    /// List every `strata launch` preset on the PC as a model, under its preset
    /// name (read over SSH on each wake). `[[strata.models]]` entries win.
    pub auto_presets: bool,
    /// Extra models, or settings for presets: one running at a time.
    pub models: Vec<StrataModel>,
    /// Strata loads its weights when it starts, which can take several minutes.
    pub ready_timeout_secs: u64,
    /// After this long without requests the proxy ejects the model (and with
    /// `unload_on_eject`, Strata frees the GPU); this starts the idle-suspend timer.
    pub idle_unload_secs: u64,
    /// On an eject (Open WebUI's Eject button, /proxy/eject, the idle timer),
    /// ask Strata to unload its model (POST /v1/unload): the GPU memory is freed
    /// while the server keeps running, and the next request loads the model again.
    pub unload_on_eject: bool,
    /// Request fields removed before forwarding. Strata ignores fields it
    /// doesn't know, so this is only for fields you want gone, e.g. a sampling
    /// parameter Open WebUI sends that should come from the model's `params`.
    pub drop_params: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrataModel {
    /// The model's id in Open WebUI (for a preset: its name).
    pub id: String,
    /// The `strata launch` preset that serves it (its profile is `launch-<name>`).
    #[serde(default)]
    pub preset: Option<String>,
    /// Or a Strata profile (`strata profile create NAME --from-config …`).
    #[serde(default)]
    pub profile: Option<String>,
    /// Or a command that starts another server serving this model (its `id` is
    /// then the one that server reports; it must serve without a key).
    #[serde(default)]
    pub start_cmd: Option<String>,
    /// Stops it (required with `start_cmd`).
    #[serde(default)]
    pub stop_cmd: Option<String>,
    /// Default request parameters for this model (temperature, top_p, top_k,
    /// max_tokens, chat_template_kwargs, …), like an Ollama Modelfile's
    /// PARAMETERs: added to each request that doesn't set them itself.
    #[serde(default)]
    pub params: serde_json::Map<String, serde_json::Value>,
    /// Overrides `[strata] idle_unload_secs` for this model.
    #[serde(default)]
    pub idle_unload_secs: Option<u64>,
    /// The id its server reports in /v1/models (from its run config).
    #[serde(skip)]
    pub served_id: Option<String>,
    /// The API key its server uses (from its run config); None: no key.
    #[serde(skip)]
    pub key: Option<String>,
    /// Found by `auto_presets` (not written in the config).
    #[serde(skip)]
    pub discovered: bool,
    /// The name shown in Open WebUI when it differs from `id` (a preset or id
    /// with spaces: Open WebUI refuses whitespace in model ids).
    #[serde(skip)]
    pub name: Option<String>,
}

/// A model id Open WebUI accepts: whitespace runs become "-" ("Big 128K" → "Big-128K").
pub fn model_id(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join("-")
}

impl StrataModel {
    /// The id Strata reports for this model in /v1/models.
    pub fn served(&self) -> &str {
        self.served_id.as_deref().filter(|s| !s.is_empty()).unwrap_or(&self.id)
    }
}

impl StrataConfig {
    /// The model with this id; a name with spaces finds its id ("Big 128K": "Big-128K").
    pub fn model(&self, id: &str) -> Option<&StrataModel> {
        self.models.iter().find(|m| m.id == id).or_else(|| {
            let id = model_id(id);
            self.models.iter().find(|m| m.id == id)
        })
    }

    /// The id Strata reports for model `id`.
    pub fn served<'a>(&'a self, id: &'a str) -> &'a str {
        self.model(id).map(StrataModel::served).unwrap_or(id)
    }

    /// The models Strata reports as `served` (several presets can serve the same model).
    pub fn models_serving<'a>(&'a self, served: &'a str) -> impl Iterator<Item = &'a StrataModel> + 'a {
        self.models.iter().filter(move |m| m.served() == served)
    }

    /// The Strata profile that runs `id` (None for a model with its own start_cmd).
    pub fn profile_for(&self, id: Option<&str>) -> Option<&str> {
        let m = self.model(id?)?;
        if m.start_cmd.as_deref().is_some_and(|c| !c.trim().is_empty()) {
            return None;
        }
        m.profile.as_deref()
    }

    /// `strata runtime <action> --profile NAME …` (profile names are [a-z0-9_-]).
    pub fn runtime_cmd(&self, action: &str, profile: &str) -> String {
        match action {
            "start" => format!("{} runtime start --profile {profile} --wait 0", self.cli),
            "stop" => format!("{} runtime stop --profile {profile} --wait 90", self.cli),
            _ => format!("{} runtime status --profile {profile} --output json || true", self.cli),
        }
    }

    pub fn start_cmd_for(&self, id: Option<&str>) -> String {
        if let Some(c) = id.and_then(|i| self.model(i)).and_then(|m| m.start_cmd.as_deref()).filter(|c| !c.trim().is_empty()) {
            return c.to_string();
        }
        self.profile_for(id).map(|p| self.runtime_cmd("start", p)).unwrap_or_default()
    }

    /// The key the proxy sends while `id` runs (from its run config). None: no key.
    pub fn key_for(&self, id: Option<&str>) -> Option<&str> {
        self.model(id?)?.key.as_deref()
    }

    /// Every key a model's server uses (each once), and no key.
    pub fn known_keys(&self) -> Vec<Option<&str>> {
        let mut out: Vec<Option<&str>> = Vec::new();
        for k in self.models.iter().map(|m| m.key.as_deref()).chain([None]) {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        out
    }

    pub fn idle_unload_secs_for(&self, id: &str) -> u64 {
        self.model(id).and_then(|m| m.idle_unload_secs).unwrap_or(self.idle_unload_secs)
    }

    /// Default request parameters for `id` (empty if none).
    pub fn params_for(&self, id: &str) -> Option<&serde_json::Map<String, serde_json::Value>> {
        self.model(id).map(|m| &m.params).filter(|p| !p.is_empty())
    }

    /// How to stop `id` (or, unknown which runs, whatever may run).
    pub fn stop_cmd_for(&self, id: Option<&str>) -> String {
        if let Some(m) = id.and_then(|i| self.model(i)) {
            if let Some(c) = m.stop_cmd.as_deref().filter(|c| !c.trim().is_empty()) {
                return c.to_string();
            }
            if let Some(p) = self.profile_for(id) {
                return self.runtime_cmd("stop", p);
            }
        }
        // Not known which model runs: stop every one (stopping one that isn't
        // running is harmless).
        let mut cmds: Vec<String> = Vec::new();
        for m in &self.models {
            let cmd = match (m.stop_cmd.as_deref().filter(|c| !c.trim().is_empty()), m.profile.as_deref()) {
                (Some(c), _) => c.to_string(),
                (None, Some(p)) => self.runtime_cmd("stop", p),
                _ => continue,
            };
            if !cmds.contains(&cmd) {
                cmds.push(cmd);
            }
        }
        if cmds.is_empty() {
            return String::new();
        }
        cmds.push("true".into());
        cmds.join("; ")
    }
}

/// Quote a filesystem path for `sh`: a leading `~/` stays unquoted so the shell expands it.
fn shell_word(s: &str) -> String {
    fn quoted(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
    match s.strip_prefix("~/") {
        Some(rest) => format!("~/{}", quoted(rest)),
        None => quoted(s),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BasaltConfig {
    pub enabled: bool,
    /// Where the proxy serves Basalt's OpenAI-compatible API. Add this as a
    /// separate "OpenAI API" connection in Open WebUI: http://<server>:8091/v1
    pub listen: String,
    /// Basalt on the PC. Defaults to http://<pc.host>:8080 (the same port as
    /// Strata's default: the backends are exclusive, and the proxy tells the
    /// two servers apart by their /health fingerprints).
    pub url: String,
    /// Key clients (Open WebUI) must send to the proxy's Basalt port.
    pub client_api_key: Option<String>,
    /// The `basalt` binary on the PC (its `serve` command runs the server).
    pub cli: String,
    /// Basalt's own config file on the PC (`basalt_config.json`): the proxy
    /// reads its `models` on each wake when `auto_discover` is on.
    pub config_path: String,
    /// A file on the PC holding Basalt's `--api-key-file` key (one line). The
    /// proxy passes it to the server at start and reads it during discovery
    /// to authenticate upstream. Unset: Basalt serves without a key.
    pub api_key_file: Option<String>,
    /// How to start Basalt. Empty: started over plain SSH — `cli serve
    /// --config config_path` detached (`nohup`) in its folder, its output in
    /// `serve_log()`, the SSH command returning at once (Basalt has no daemon
    /// of its own). A command that starts a unit (`systemctl … start <unit>`,
    /// `systemd-run … --unit=<unit>`) is watched as that unit while Basalt
    /// starts; any other command is watched by its port alone, and `stop_cmd`
    /// has to stop that server itself.
    pub start_cmd: String,
    /// How to stop Basalt. Empty: SIGTERM to the server the default start
    /// command runs (Basalt's own handler then shuts its engine down cleanly),
    /// waited for, and forced after 30 s.
    pub stop_cmd: String,
    /// List every model in Basalt's config file on the PC as a model.
    pub auto_discover: bool,
    /// Optional per-model settings for discovered (or configured) models.
    pub models: Vec<BasaltModel>,
    /// Limit for starting Basalt and loading a model through its router.
    pub ready_timeout_secs: u64,
    /// After this long without requests the proxy ejects the loaded model(s).
    pub idle_unload_secs: u64,
    /// On an eject, ask Basalt to unload (POST /v1/unload): VRAM is freed
    /// while the server keeps running.
    pub unload_on_eject: bool,
    /// Request fields removed before forwarding.
    pub drop_params: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasaltModel {
    /// The model's id in Open WebUI (its Basalt alias; spaces become "-").
    pub id: String,
    /// Default request parameters for this model (like a Strata model's).
    #[serde(default)]
    pub params: serde_json::Map<String, serde_json::Value>,
    /// Overrides `[basalt] idle_unload_secs` for this model.
    #[serde(default)]
    pub idle_unload_secs: Option<u64>,
    /// The alias its Basalt server reports (from the PC's config file).
    #[serde(skip)]
    pub served_id: Option<String>,
    /// Found in Basalt's config on the PC (not written here).
    #[serde(skip)]
    pub discovered: bool,
    /// The alias shown in Open WebUI when it differs from `id` (spaces).
    #[serde(skip)]
    pub name: Option<String>,
    /// The model's context length (from Basalt's config or its /v1/models).
    #[serde(skip)]
    pub context: Option<u64>,
}

impl BasaltModel {
    /// The alias Basalt reports for this model.
    pub fn served(&self) -> &str {
        self.served_id.as_deref().filter(|s| !s.is_empty()).unwrap_or(&self.id)
    }
}

impl BasaltConfig {
    /// The model with this id; a name with spaces finds its id ("Big 128K": "Big-128K").
    pub fn model(&self, id: &str) -> Option<&BasaltModel> {
        self.models.iter().find(|m| m.id == id).or_else(|| {
            let id = model_id(id);
            self.models.iter().find(|m| m.id == id)
        })
    }

    /// The alias Basalt reports for model `id`.
    pub fn served<'a>(&'a self, id: &'a str) -> &'a str {
        self.model(id).map(BasaltModel::served).unwrap_or(id)
    }

    /// The models Basalt reports as `served` (aliases can repeat across entries).
    pub fn models_serving<'a>(&'a self, served: &'a str) -> impl Iterator<Item = &'a BasaltModel> + 'a {
        self.models.iter().filter(move |m| m.served() == served)
    }

    pub fn idle_unload_secs_for(&self, id: &str) -> u64 {
        self.model(id).and_then(|m| m.idle_unload_secs).unwrap_or(self.idle_unload_secs)
    }

    /// Default request parameters for `id` (empty if none).
    pub fn params_for(&self, id: &str) -> Option<&serde_json::Map<String, serde_json::Value>> {
        self.model(id).map(|m| &m.params).filter(|p| !p.is_empty())
    }

    /// The directory holding Basalt's config (and its `bin/` and `.venv/`).
    fn config_dir(&self) -> &str {
        match self.config_path.rfind('/') {
            Some(0) => "/",
            Some(i) => &self.config_path[..i],
            None => ".",
        }
    }

    /// Where the default start command sends Basalt's server output: a log
    /// next to Basalt's config, rewritten on every start.
    pub fn serve_log(&self) -> String {
        format!("{}/switchyard-basalt.log", self.config_dir())
    }

    /// How to start Basalt: the configured command, or — plain SSH, no unit —
    /// `cli serve --config config_path` in its folder, detached: `nohup`
    /// keeps it past the SSH session (and a proxy restart), the redirects
    /// keep the SSH channel from hanging on it, and the subshell returns at
    /// once. Its output goes to `serve_log()`.
    pub fn start_command(&self) -> String {
        if !self.start_cmd.trim().is_empty() {
            return self.start_cmd.clone();
        }
        let key = self
            .api_key_file
            .as_deref()
            .filter(|f| !f.trim().is_empty())
            .map(|f| format!(" --api-key-file {}", shell_word(f)))
            .unwrap_or_default();
        format!(
            "( cd {} && exec nohup {} serve --config {}{} ) </dev/null > {} 2>&1 &",
            shell_word(self.config_dir()),
            shell_word(&self.cli),
            shell_word(&self.config_path),
            key,
            shell_word(&self.serve_log()),
        )
    }

    /// How to stop Basalt: the configured command, or — matching the plain
    /// start — SIGTERM to the server process, whose own handler shuts the
    /// engine down cleanly (the same stop `systemctl` gave the old unit).
    /// The pattern asks for `--engine-bin`, a flag only Basalt's server takes
    /// (Strata's shares the `serve.server` module name); the bracketed first
    /// letters keep pkill/pgrep from matching the shell running them. Wait
    /// up to 30 s, then force.
    pub fn stop_command(&self) -> String {
        if !self.stop_cmd.trim().is_empty() {
            return self.stop_cmd.clone();
        }
        "pkill -TERM -f '[s]erve\\.server.*--engine-bin' 2>/dev/null; i=0; \
         while pgrep -f '[s]erve\\.server.*--engine-bin|[b]in/basalt --serve' >/dev/null 2>&1 && [ $i -lt 30 ]; do sleep 1; i=$((i+1)); done; \
         pkill -KILL -f '[s]erve\\.server.*--engine-bin|[b]in/basalt --serve' 2>/dev/null; true"
            .to_string()
    }
}

impl Default for BasaltConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "0.0.0.0:8091".into(),
            url: String::new(),
            client_api_key: None,
            cli: "~/Projects/Basalt-Ampere/bin/basalt".into(),
            config_path: "~/Projects/Basalt-Ampere/basalt_config.json".into(),
            api_key_file: None,
            start_cmd: String::new(),
            stop_cmd: String::new(),
            auto_discover: true,
            models: Vec::new(),
            ready_timeout_secs: 900,
            idle_unload_secs: 1800,
            unload_on_eject: true,
            drop_params: Vec::new(),
        }
    }
}

impl Default for StrataConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "0.0.0.0:8090".into(),
            url: String::new(),
            client_api_key: None,
            cli: "~/.local/bin/strata".into(),
            auto_presets: true,
            models: Vec::new(),
            ready_timeout_secs: 900,
            idle_unload_secs: 1800,
            unload_on_eject: true,
            drop_params: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PowerConfig {
    pub poll_interval_secs: u64,
    /// Suspend the PC once nothing has been loaded for this long.
    pub idle_shutdown_secs: u64,
    pub auto_suspend: bool,
    pub suspend_cmd: String,
    pub stop_services_before_suspend: bool,
    /// Never suspend a PC that someone else woke up (e.g. you, to play games).
    pub only_suspend_if_woken_by_proxy: bool,
    /// Only one of Ollama/Strata runs at a time (they share the GPU).
    pub exclusive_backends: bool,
    /// Treat Open WebUI's Eject button as "put the AI PC to sleep": after an
    /// eject leaves nothing loaded, stop the services and suspend.
    pub eject_suspends: bool,
    /// Grace period after an eject; a new request in this window cancels the suspend.
    pub eject_grace_secs: u64,
    /// Ollama embedding requests (RAG uploads, search) run next to a running
    /// Strata instead of stopping it. Embedding models are small.
    pub embeddings_keep_strata: bool,
    /// Ollama model management (pull, create, copy, delete, push) starts Ollama
    /// next to a running Strata instead of stopping Strata. It needs no GPU.
    pub model_management_keeps_strata: bool,
    /// Before stopping a backend to switch to another (Ollama ↔ Strata, or
    /// another Strata model), let the answers it is still streaming finish
    /// (up to 10 min). false: the switch stops it at once, cutting them off.
    pub finish_answers_before_switch: bool,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: 10,
            idle_shutdown_secs: 600,
            auto_suspend: true,
            suspend_cmd: "sudo systemctl suspend".into(),
            stop_services_before_suspend: true,
            only_suspend_if_woken_by_proxy: true,
            exclusive_backends: true,
            eject_suspends: true,
            eject_grace_secs: 10,
            embeddings_keep_strata: true,
            model_management_keeps_strata: true,
            finish_answers_before_switch: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiConfig {
    /// Stream wake/start/load progress into the chat as "thinking" text, so the
    /// first message shows what is happening instead of a silent spinner.
    pub stream_wake_progress: bool,
    /// How often a running step reports its elapsed time (chat and logs).
    pub progress_interval_secs: u64,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { stream_wake_progress: true, progress_interval_secs: 5 }
    }
}

fn d_listen() -> String {
    "0.0.0.0:11434".into()
}
fn d_data_dir() -> PathBuf {
    "/data".into()
}
fn d_pc_name() -> String {
    "AI PC".into()
}

fn d_wol_targets() -> Vec<String> {
    vec!["255.255.255.255:9".into()]
}
fn d_5() -> u64 {
    5
}
fn d_180() -> u64 {
    180
}
fn d_22() -> u16 {
    22
}

/// The profile `strata launch` saves a preset as: `launch-` + the preset name
/// made safe (Strata's own rule: lowercase a-z 0-9 _ -, starting with a letter,
/// at most 48 characters).
pub fn preset_profile(preset: &str) -> String {
    let lower = preset.to_lowercase();
    let mut text = String::new();
    for c in lower.chars() {
        let ok = c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
        let c = if ok { c } else { '-' };
        if c == '-' && text.ends_with('-') {
            continue;
        }
        text.push(c);
    }
    let mut text = text.trim_matches(|c| c == '-' || c == '_').to_string();
    if text.is_empty() {
        text = "launch".into();
    }
    if !text.starts_with(|c: char| c.is_ascii_lowercase()) {
        text.insert(0, 'l');
    }
    text.truncate(48);
    format!("launch-{text}")
}

/// Strata's profile names: a lowercase letter, then up to 63 of a-z 0-9 _ -.
fn check_profile(p: &str) -> Result<()> {
    let mut chars = p.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && p.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !ok {
        bail!("Strata profile '{p}': a profile name is a lowercase letter, then a-z, 0-9, _ or - (as `strata profile create` takes)");
    }
    Ok(())
}

/// Options of earlier versions, with what replaced them, so an old config
/// gets an explanation instead of a bare "unknown field".
fn check_removed_options(text: &str) -> Result<()> {
    let v: toml::Value = toml::from_str(text)?;
    let keys_note = "Strata's keys are read from each model's run config on the PC, so the config has none";
    let single = "use [[strata.models]] entries, or the presets auto_presets finds";
    let strata_removed: [(&str, &str); 7] = [
        ("api_key", keys_note),
        ("single_api_key", keys_note),
        ("profile", single),
        ("preset", single),
        ("start_cmd", "give the model a [[strata.models]] entry with start_cmd and stop_cmd"),
        ("stop_cmd", "give the model a [[strata.models]] entry with start_cmd and stop_cmd"),
        ("fallback_models", single),
    ];
    let model_removed: [(&str, &str); 2] = [
        ("api_key", keys_note),
        ("served_id", "the id Strata reports is read from the model's run config"),
    ];
    let mut found = Vec::new();
    if let Some(strata) = v.get("strata").and_then(toml::Value::as_table) {
        for (k, why) in strata_removed {
            if strata.contains_key(k) {
                found.push(format!("[strata] {k} was removed: {why}"));
            }
        }
        for m in strata.get("models").and_then(toml::Value::as_array).into_iter().flatten() {
            for (k, why) in model_removed {
                if m.get(k).is_some() {
                    let id = m.get("id").and_then(toml::Value::as_str).unwrap_or("?");
                    found.push(format!("[[strata.models]] '{id}': {k} was removed: {why}"));
                }
            }
        }
    }
    if !found.is_empty() {
        bail!("{} (delete these lines)", found.join("; "));
    }
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        check_removed_options(&text).with_context(|| format!("in {}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.finalize()?;
        Ok(cfg)
    }

    pub fn finalize(&mut self) -> Result<()> {
        self.pc.name = self.pc.name.trim().to_string();
        if self.pc.name.is_empty() {
            self.pc.name = d_pc_name();
        }
        crate::wol::parse_mac(&self.pc.mac)?;
        if self.ollama.url.is_empty() {
            self.ollama.url = format!("http://{}:11434", self.pc.host);
        }
        if self.strata.url.is_empty() {
            self.strata.url = format!("http://{}:8080", self.pc.host);
        }
        if self.basalt.url.is_empty() {
            self.basalt.url = format!("http://{}:8080", self.pc.host);
        }
        self.ollama.url = self.ollama.url.trim_end_matches('/').to_string();
        self.strata.url = self.strata.url.trim_end_matches('/').to_string();
        self.basalt.url = self.basalt.url.trim_end_matches('/').to_string();
        if !self.ollama.enabled && !self.strata.enabled && !self.basalt.enabled {
            bail!("at least one of [ollama], [strata] or [basalt] must be enabled");
        }
        if self.strata.enabled {
            let mut seen = std::collections::HashSet::new();
            for m in &mut self.strata.models {
                if m.id.trim().is_empty() {
                    bail!("[[strata.models]] entries need an `id`");
                }
                // Open WebUI refuses model ids with whitespace (it can't save
                // their settings): "Big 128K" is listed as "Big-128K".
                if m.id.chars().any(char::is_whitespace) {
                    let shown = m.id.trim().to_string();
                    if m.start_cmd.is_some() && m.served_id.is_none() {
                        m.served_id = Some(shown.clone()); // its server reports the id as written
                    }
                    m.id = model_id(&shown);
                    m.name = Some(shown);
                }
                if !seen.insert(m.id.clone()) {
                    bail!("[[strata.models]] id '{}' is listed twice", m.id);
                }
                // `preset = "Office"` is the profile `launch-office`.
                if let Some(p) = m.preset.take() {
                    if m.profile.is_some() {
                        bail!("Strata model '{}': set `preset` or `profile`, not both", m.id);
                    }
                    m.profile = Some(preset_profile(&p));
                }
                let has_cmd = |c: &Option<String>| c.as_deref().is_some_and(|c| !c.trim().is_empty());
                match (m.profile.as_deref(), has_cmd(&m.start_cmd)) {
                    (Some(_), true) => bail!("Strata model '{}': set `preset`/`profile` or `start_cmd`, not both", m.id),
                    (None, false) => bail!("Strata model '{}' needs a `preset`, a `profile` or a `start_cmd`", m.id),
                    (None, true) if !has_cmd(&m.stop_cmd) => bail!("Strata model '{}': a `start_cmd` needs a `stop_cmd`", m.id),
                    (Some(p), _) => check_profile(p)?,
                    _ => {}
                }
            }
            if self.strata.models.is_empty() && !self.strata.auto_presets {
                tracing::warn!("[strata] has no models and auto_presets is off: no Strata model can be used");
            }
        }
        if self.basalt.enabled {
            let mut seen = std::collections::HashSet::new();
            for m in &mut self.basalt.models {
                if m.id.trim().is_empty() {
                    bail!("[[basalt.models]] entries need an `id`");
                }
                // Same rule as Strata models: Open WebUI refuses ids with whitespace.
                if m.id.chars().any(char::is_whitespace) {
                    let shown = m.id.trim().to_string();
                    m.served_id = Some(shown.clone()); // Basalt reports the alias as written
                    m.id = model_id(&shown);
                    m.name = Some(shown);
                }
                if !seen.insert(m.id.clone()) {
                    bail!("[[basalt.models]] id '{}' is listed twice", m.id);
                }
            }
            if self.basalt.models.is_empty() && !self.basalt.auto_discover {
                tracing::warn!("[basalt] has no models and auto_discover is off: no Basalt model can be used");
            }
        }
        match self.control_api_key.as_deref() {
            None | Some("") => tracing::warn!(
                "control_api_key is not set: /proxy/* endpoints are unauthenticated"
            ),
            Some(k) if k.len() < 24 => tracing::warn!("control_api_key is short; use e.g. `openssl rand -hex 32`"),
            _ => {}
        }
        if self.pc.wol_targets.is_empty() {
            bail!("[pc] wol_targets must not be empty");
        }
        Ok(())
    }

    pub fn probe_port(&self) -> u16 {
        self.pc.probe_port.unwrap_or(self.pc.ssh_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(strata: &str) -> Result<Config> {
        let text = format!("[pc]\nhost = \"10.0.0.5\"\nmac = \"AA:BB:CC:DD:EE:FF\"\n{strata}\n");
        check_removed_options(&text)?;
        let mut cfg: Config = toml::from_str(&text)?;
        cfg.finalize()?;
        Ok(cfg)
    }

    #[test]
    fn strata_models() {
        let c = load("[[strata.models]]\nid = \"a\"\npreset = \"Big 128K\"\n[[strata.models]]\nid = \"b\"\nstart_cmd = \"x\"\nstop_cmd = \"y\"").unwrap();
        assert!(c.strata.auto_presets);
        assert_eq!(c.strata.profile_for(Some("a")), Some("launch-big-128k"));
        assert_eq!(c.strata.start_cmd_for(Some("b")), "x");
        assert_eq!(c.strata.stop_cmd_for(Some("b")), "y");
        assert_eq!(
            c.strata.stop_cmd_for(None),
            "~/.local/bin/strata runtime stop --profile launch-big-128k --wait 90; y; true"
        );
        assert!(load("[[strata.models]]\nid = \"a\"").is_err()); // nothing to start it with
        assert!(load("[[strata.models]]\nid = \"a\"\nstart_cmd = \"x\"").is_err()); // no stop_cmd
        assert!(load("[[strata.models]]\nid = \"a\"\npreset = \"P\"\nstart_cmd = \"x\"").is_err());
    }

    #[test]
    fn removed_options_are_explained() {
        for old in ["[strata]\napi_key = \"k\"", "[strata]\nsingle_api_key = true", "[strata]\nprofile = \"p\"",
                    "[[strata.models]]\nid = \"a\"\npreset = \"A\"\napi_key = \"k\""] {
            let e = format!("{:#}", load(old).unwrap_err());
            assert!(e.contains("was removed"), "{old}: {e}");
        }
    }

    #[test]
    fn preset_names_become_strata_profiles() {
        // the same rule as strata_cli/launch/settings.py slug()
        assert_eq!(preset_profile("Office"), "launch-office");
        assert_eq!(preset_profile("IQ3_XXS 128K"), "launch-iq3_xxs-128k");
        assert_eq!(preset_profile("  Coder // big  "), "launch-coder-big");
        assert_eq!(preset_profile("128k chat"), "launch-l128k-chat");
        assert_eq!(preset_profile("!!!"), "launch-launch");
    }

    #[test]
    fn basalt_starts_and_stops_over_plain_ssh_by_default() {
        let c = BasaltConfig::default();
        let start = c.start_command();
        assert!(start.contains("nohup") && start.contains("serve --config"), "{start}");
        assert!(!start.contains("systemctl") && !start.contains("systemd-run"), "{start}");
        assert!(start.ends_with('&'), "the SSH command must return at once: {start}");
        assert_eq!(c.serve_log(), "~/Projects/Basalt-Ampere/switchyard-basalt.log");
        let stop = c.stop_command();
        assert!(stop.contains("pkill -TERM") && stop.contains("[s]erve"), "{stop}");
        // Strata's server shares the serve.server module name: the pattern
        // must ask for Basalt's own --engine-bin flag or it would kill Strata.
        assert!(stop.contains("--engine-bin"), "{stop}");
        assert!(!stop.contains("systemctl"), "{stop}");
        // Configured commands still win.
        let c = BasaltConfig { start_cmd: "custom start".into(), stop_cmd: "custom stop".into(), ..Default::default() };
        assert_eq!(c.start_command(), "custom start");
        assert_eq!(c.stop_command(), "custom stop");
    }
}
