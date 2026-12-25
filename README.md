# switchyard

**Let your AI PC sleep. Wake it only when you chat.**

switchyard sits between [Open WebUI](https://github.com/open-webui/open-webui) and a separate GPU machine running [Ollama](https://ollama.com), Strata and/or Basalt. Open WebUI keeps showing your models while that PC is suspended. Your first message wakes it over Wake-on-LAN, starts the right model server, loads the model and answers, with every step shown live in the chat. When nothing has been used for a while, or you press **Eject**, the PC goes back to sleep.

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-2021-orange.svg)
![Docker](https://img.shields.io/badge/docker-compose-2496ED.svg)

```
                            ┌──────────────── server (always on) ────────────────┐
 Open WebUI ─(Ollama API)──▶│ :11434 ┐                                           │
 Open WebUI ─(OpenAI API)──▶│ :8090/:8091 ┴─ switchyard ── cached model lists    │
 Shortcuts / curl ─────────▶│ /proxy/*  (API key)          wake / sleep logic    │
                            └───────────────┬───────────────────────┬────────────┘
                              Wake-on-LAN (MAC)          SSH: start/stop, suspend
                                            ▼                       ▼
                            ┌──────────────── AI PC (sleeps) ────────────────────┐
                            │ Ollama :11434  Strata :8080 (presets)  Basalt :8080 (router) │
                            └────────────────────────────────────────────────────┘
```

## Contents

- [Features](#features)
- [How it works](#how-it-works)
- [Requirements](#requirements)
- [Installation](#installation)
  - [1. The AI PC](#1-the-ai-pc)
  - [2. The server](#2-the-server)
  - [3. Open WebUI](#3-open-webui)
- [Configuration](#configuration)
- [Using it from Open WebUI](#using-it-from-open-webui)
- [Control API and curl](#control-api-and-curl)
- [Tinycast extension (.tcext)](#tinycast-extension-tcext)
- [Tinycast and Shortcuts on a Mac](#tinycast-and-shortcuts-on-a-mac)
- [Apple Shortcuts](#apple-shortcuts)
- [Remote access with Caddy](#remote-access-with-caddy)
- [API reference](#api-reference)
- [Troubleshooting](#troubleshooting)
- [Development](#development)
- [Limitations](#limitations)
- [License](#license)

---

## Features

- 💤 **Models stay listed while the PC sleeps.** Ollama's models and their details, and your Strata presets, are cached on disk.
- ⏰ **Wake on first use.** A chat sends a Wake-on-LAN packet, waits for the PC, starts Ollama or Strata over SSH, loads the model and answers.
- 🪨 **Basalt models too.** Like Strata's, they are found by themselves: the proxy reads Basalt's config file on the PC, Basalt's router swaps models in as requests name them, and the proxy adds the same wake, eject and keep-alive handling on its own port (`:8091`).
- 🧩 **Your `strata launch` presets are your models.** The proxy reads them from the PC, with their API keys, and lists each one under its name (spaces become dashes in the id, which Open WebUI requires: `Big 128K` is listed as `Big-128K`, shown as `Big 128K`). Picking another one in Open WebUI switches Strata to it. Nothing about Strata models or keys goes in the config.
- 🔁 **One GPU, two backends.** Ollama and Strata never run at the same time (except next to small embedding models and model downloads); the proxy stops one before starting the other.
- 💬 **Live progress in the chat.** Whatever a message waits for (the wake, a backend switch, a model load, a sleep in progress) appears as "thinking" text with a counter, followed by the answer.
- 🟢 **Native Open WebUI controls.** Ollama keeps its own API: model list, Loaded indicator, Eject, model info, downloads. Strata gets the same Loaded indicator, Eject and Load buttons through Open WebUI's llama.cpp provider.
- ⏏️ **Eject means sleep.** Ejecting the last loaded model suspends the PC after a short grace period.
- 😴 **Idle sleep that respects you.** Nothing loaded for a while: services stopped, PC suspended. A PC you woke yourself (to play a game, say) is never put to sleep on its own.
- ⏹️ **Keep-awake cancels the countdown.** The menu bar (or `POST /proxy/keep-awake`) stops the sleep countdown: no idle suspend, no eject fuse. The PC stays awake until you sleep it or resume the countdown.
- 🎛️ **Open WebUI's settings take effect** on both backends: sampling parameters, context length, keep-alive, thinking, tools, custom parameters, headers.
- 📱 **Remote control** for scripts and Apple Shortcuts: wake, preheat a model, eject, sleep, keep awake, status, every reply readable as plain text.

---

## How it works

| When… | the proxy… |
|---|---|
| Open WebUI lists models | answers from its cache on both ports. Never wakes the PC. |
| the PC wakes (and every 10 min while it's awake) | reads the Strata setup over SSH: the `strata launch` presets and each model's run config (the id its server reports, its API key). It also reads Basalt's config file and key file the same way. |
| you send the first message | wakes the PC (Wake-on-LAN, then waits for SSH), stops the other backend, starts this one, loads the model, then forwards your message unchanged. |
| you pick another Strata preset | stops the running one and starts the new one. A Basalt model is picked by Basalt's own router (one reload inside the same server). |
| an Ollama chat asks for another context size (`num_ctx`) | reloads the model with it, shown as a step. |
| Ollama gets an embedding request or a model download while Strata runs | starts Ollama next to Strata instead of stopping it. |
| you press **Eject** | ejects the model (Strata and Basalt also free their GPU memory and keep running), then suspends the PC after `eject_grace_secs` unless something new arrives. |
| nothing is loaded for `idle_shutdown_secs` | stops Ollama and Strata and suspends the PC (only if the proxy woke it). |
| keep-awake is on (`/proxy/keep-awake`) | neither countdown fires: no idle suspend, no eject fuse. A pending eject sleep is cancelled at once. |
| a Strata model is unused for `idle_unload_secs` | treats it as ejected, which starts the idle timer. |
| Strata or Ollama was stopped behind the proxy's back | starts it again with the next request. |
| someone switches Strata by hand on the PC | notices it within a poll and reports the new model as running. |
| a request arrives while the PC is going to sleep | waits for the suspend, then wakes the PC again. |
| the client gives up mid-wake | finishes the wake and load anyway, so the next message finds the model ready. |

Selecting a model in Open WebUI sends nothing to the backend, so the wake happens with your **first message**. To warm up in advance, use a [preheat](#control-api-and-curl) (a curl command or an [Apple Shortcut](#apple-shortcuts)).

### Live progress

A streaming chat shows what it waits for in the collapsible thinking block, then the model's own answer below a divider:

```
💤 Waking the AI PC (Wake-on-LAN)… (gives up after 3 min)
⏳ 💤 Waking the AI PC (Wake-on-LAN)… 5s (gives up after 3 min)
✓ 💤 Waking the AI PC (Wake-on-LAN) (9s)
Stopping Ollama…
✓ Stopping Ollama (2s)
Starting Strata (Coder)… (gives up after 15 min)
⏳ Starting Strata (Coder)… 5s (gives up after 15 min)
   ↳ (the newest line of Strata's server log)
✓ Starting Strata (Coder) (81s)
Ready.
────────────
(the model's own thinking and answer)
```

| Situation | What you see |
|---|---|
| PC asleep | `💤 Waking the AI PC (Wake-on-LAN)…` |
| Other backend running | `Stopping Ollama…` / `Stopping Strata…` |
| Service not running | `Starting Ollama…` / `Starting Strata (<model>)…` / `Starting Basalt`, with its newest log line every 10 s |
| Another Strata preset running | `🔁 Switching Strata model: <old> → <new>`, then the stop and start |
| Ollama model not loaded, or with another context | `Loading <model> (context 32768)…` / `Reloading <model> with context 32768 (was 16384)…` |
| Strata's model unloaded (after an eject, its own idle unload) | `Loading <model> into memory…` |
| Strata answers `503` (engine restarting, GPU busy) | `Waiting for Strata: <Strata's reason>…`, retried until it answers |
| The backend to be stopped is still answering (with `finish_answers_before_switch`) | `Waiting for 1 Strata answer to finish first…` |
| A wake started elsewhere (a Shortcut, another chat) | the same steps, joined midway |
| PC going to sleep | `😴 Putting the AI PC to sleep…`, then the wake |
| Message during an Eject's grace period | `⏹ New request: cancelled the pending sleep from Eject` |
| Something fails | `✗ <step> failed after 4s: <reason>`, e.g. the crashed server's last log lines; the chat then gets the error |
| Everything ready | nothing extra, just the answer |

Progress needs a **streaming** request, which is Open WebUI's default. It covers Ollama chats and generations, Ollama's model downloads (as status lines in the download box) and Strata's and Basalt's streaming requests — with either API type, **Chat Completions** or **Responses**. Other requests wait just as well, without the text.

---

## Requirements

- **AI PC**: Linux with systemd; Wake-on-LAN enabled in the BIOS/UEFI and on the network card; an SSH server; Ollama, Strata 0.2.3 or newer (the Terminal: `strata launch`) and/or Basalt (a Blackwell build, or a fork for your card).
- **Server**: always on, with Docker and Docker Compose, in the **same LAN** as the PC (Wake-on-LAN broadcasts don't cross routers).
- **Open WebUI**: a current version whose OpenAI connections have the **Provider** option.

Only one of Ollama and Strata? Set `enabled = false` for the other one.

---

## Installation

### 1. The AI PC

**Wake-on-LAN.** Enable it in the BIOS/UEFI ("Wake on LAN", "Power on by PCI-E"), then on the network card:

```bash
sudo ethtool <iface> | grep Wake-on                                     # "g" = enabled
nmcli connection modify <connection> 802-3-ethernet.wake-on-lan magic   # keep it enabled (NetworkManager)
```

Note the card's MAC address (`ip link show <iface>`) and the PC's IP address. Give the PC a fixed address in your router.

**Ollama** (skip if you only use Strata): make it listen on the network, and let the proxy decide when it runs:

```bash
sudo systemctl edit ollama
#   [Service]
#   Environment="OLLAMA_HOST=0.0.0.0:11434"
sudo systemctl daemon-reload
sudo systemctl disable --now ollama
```

**Strata** (skip if you only use Ollama): one `strata launch` preset per model setup you want in Open WebUI (a model with a context size, pictures on or off, …):

1. Run `strata launch` and make your choices. Under **Access**, choose **My local network**, port **8080**. Every preset uses the same port: only one runs at a time.
2. **Save** it as a preset (e.g. `Coder`, `Big 128K`), let it start once, then stop it with `strata launch --stop`. The first start creates the profile (`launch-coder`) that the proxy will start and stop.

The same from the command line:

```bash
strata launch --model <model> --context 128k --access lan --port 8080 --save-preset "Big 128K" --no-tui
strata launch --stop
strata launch --list-presets           # what the proxy will find
```

That's all the proxy needs: it finds the presets, and the API key `strata launch` made for each one, over SSH. A preset with Access "This computer only" or "Cloudflare tunnel" serves on the PC only and is left out (the proxy log says so).

**Basalt** (skip if you only use Ollama/Strata): build or unpack Basalt (see its docs) into a folder — the examples below use `~/Projects/Basalt-Ampere` — and put your packs and a `basalt_config.json` there. One server lists every model in that file and swaps between them (`max-loaded-models` defaults to 1); the proxy reads that file on each wake and manages the server over plain SSH — no unit, nothing installed on the PC: it runs `bin/basalt serve` detached (`nohup`), with the output in `switchyard-basalt.log` next to the config. Start it once by hand to check it works (`./bin/basalt serve --config basalt_config.json`, then stop it); the proxy starts it from then on. If your Basalt needs an API key, set `[basalt] api_key_file` (the proxy passes `--api-key-file` at start and reads the same file on discovery to send the key upstream). Basalt's `host` must answer the proxy (use `0.0.0.0` with a key, and the PC's port in `[basalt] url`; the default `8080` is Strata's port too — the proxy tells the servers apart, and the backends are exclusive anyway).

**Passwordless sudo** for the commands the proxy runs (`sudo visudo -f /etc/sudoers.d/switchyard`, replace `YOUR_USER`; see [`contrib/sudoers-switchyard`](contrib/sudoers-switchyard)):

```
YOUR_USER ALL=(root) NOPASSWD: /usr/bin/systemctl start ollama, /usr/bin/systemctl stop ollama, /usr/bin/systemctl suspend
```

Sudoers matches arguments exactly, so these must be identical to the commands in the proxy's config.

**Firewall** (Fedora; similar elsewhere): open the model ports to the server:

```bash
sudo firewall-cmd --permanent --add-port=11434/tcp --add-port=8080/tcp && sudo firewall-cmd --reload
```

**Strata after logout**: `strata runtime` keeps serving after the proxy's SSH session ends. If your system ends user processes at logout (`KillUserProcesses=yes`), run `sudo loginctl enable-linger "$USER"` once.

### 2. The server

**Get the project and create the config:**

```bash
git clone https://github.com/<you>/switchyard.git
cd switchyard
cp config.example.toml config.toml
nano config.toml
```

The minimum is the PC's address and MAC, the SSH user, and keys for the proxy's own ports:

```toml
control_api_key = "<openssl rand -hex 32>"    # for /proxy/* (curl, Shortcuts)

[pc]
host = "192.168.1.50"
mac = "AA:BB:CC:DD:EE:FF"
wol_targets = ["192.168.1.255:9", "255.255.255.255:9"]   # your subnet's broadcast first
ssh_user = "you"
ssh_key = "/ssh/id_ed25519"

[strata]
client_api_key = "<openssl rand -hex 32>"     # Open WebUI's Strata connection sends this

[basalt]
client_api_key = "<openssl rand -hex 32>"     # Open WebUI's Basalt connection sends this
```

Everything else has defaults; see [Configuration](#configuration).

**Create an SSH key for the proxy** and allow it on the PC:

```bash
mkdir -p ssh
ssh-keygen -t ed25519 -f ssh/id_ed25519 -N "" -C "switchyard"
ssh-copy-id -i ssh/id_ed25519.pub you@192.168.1.50
```

Test it exactly as the proxy uses it. Every command must succeed without any prompt:

```bash
ssh -i ssh/id_ed25519 -o BatchMode=yes you@192.168.1.50 -- sudo systemctl start ollama
ssh -i ssh/id_ed25519 -o BatchMode=yes you@192.168.1.50 -- '~/.local/bin/strata launch --list-presets'
ssh -i ssh/id_ed25519 -o BatchMode=yes you@192.168.1.50 -- '~/.local/bin/strata runtime start --profile launch-coder --wait 0'
ssh -i ssh/id_ed25519 -o BatchMode=yes you@192.168.1.50 -- '~/.local/bin/strata runtime stop --profile launch-coder'
```

(`launch-coder` is the profile of a preset called `Coder`.)

> [!IMPORTANT]
> Create `config.toml` and `ssh/id_ed25519` **before** the first start. If a file Docker mounts is missing, Docker creates an empty *directory* in its place (see [Troubleshooting](#troubleshooting)).

**Build and start:**

```bash
docker compose up -d --build
docker compose logs -f
```

The container uses `network_mode: host`, because Wake-on-LAN broadcasts don't leave Docker's bridge network. It listens on **:11434** (Ollama API and `/proxy/*`) and **:8090** (Strata). Check it:

```bash
curl -s -H "Authorization: Bearer <control_api_key>" "http://localhost:11434/proxy/status?format=text"
```

### 3. Open WebUI

Admin Panel → Settings → **Connections**:

| Connection | Settings |
|---|---|
| **Ollama API** | URL `http://<server-ip>:11434` (Key: `[ollama] client_api_key`, if you set one) |
| **OpenAI API** (Strata) | URL `http://<server-ip>:8090/v1`, Auth **Bearer** with `[strata] client_api_key`, API type **Chat Completions** or **Responses**, Advanced → **Provider: llama.cpp** |
| **OpenAI API** (Basalt) | URL `http://<server-ip>:8091/v1`, Auth **Bearer** with `[basalt] client_api_key`, API type **Chat Completions** or **Responses**, Advanced → **Provider: llama.cpp** |

- **Remove any direct connection to the PC's Ollama or Strata.** Otherwise models appear twice, and that copy bypasses the proxy.
- **Provider: llama.cpp** gives Strata's and Basalt's models the Loaded indicator, Eject and Load. With "Default", ejecting fails.
- **Raise Open WebUI's timeout:** a cold start can take minutes. Set `AIOHTTP_CLIENT_TIMEOUT=1800` on the Open WebUI container.
- **Open WebUI in Docker on the same server:** use the server's LAN IP, or `host.docker.internal` with `extra_hosts: ["host.docker.internal:host-gateway"]`.

**Recommended settings** (Admin Panel → Settings):

- **Interface → Task Model:** "current model", or a model on the same backend you chat with. A task model on the other backend makes every reply's title or tag request switch backends.
- **Interface → Autocomplete Generation:** off. It sends requests while you type, which wakes the PC.
- **Models → each Ollama model → Context Length (`num_ctx`):** set it once there, not per chat. The proxy loads and preheats with it.
- **Models → Stream Chat Response:** on (needed for the progress text).

---

## Configuration

`config.toml`, parsed strictly: an unknown key is an error, so typos don't go unnoticed. Only `[pc] host` and `[pc] mac` are required. [`config.example.toml`](config.example.toml) has the common options with comments.

### Top level

| Option | Default | Description |
|---|---|---|
| `listen` | `"0.0.0.0:11434"` | Ollama API and `/proxy/*`. If you change it, set `HEALTH_URL` in `docker-compose.yml` to match. |
| `data_dir` | `"/data"` | The cache (`cache.json`: model lists, details, Strata presets and their keys; readable by the proxy only), SSH `known_hosts`, a private copy of the SSH key. |
| `control_api_key` | unset | Required on `/proxy/*` as `Authorization: Bearer <key>` or `X-API-Key: <key>`. Unset: no authentication (a warning is logged). |

### `[pc]`

| Option | Default | Description |
|---|---|---|
| `name` | `"AI PC"` | What the proxy calls the PC in its messages: chat progress ("💤 Waking AI PC…"), status, replies to curl and Shortcuts, the extension. |
| `host` | **required** | The PC's IP address (or name). |
| `mac` | **required** | Its network card's MAC (`AA:BB:CC:DD:EE:FF`; `-` also works). |
| `wol_targets` | `["255.255.255.255:9"]` | Where magic packets go. Put the subnet broadcast (e.g. `192.168.1.255:9`) first. |
| `wol_resend_secs` | `5` | Resend the magic packet this often while waiting. |
| `wake_timeout_secs` | `180` | Give up waking after this long. |
| `ssh_user` | `""` | SSH login on the PC. |
| `ssh_port` | `22` | SSH port. |
| `ssh_key` | unset | The private key's path inside the container (`/ssh/id_ed25519` with the shipped `docker-compose.yml`). |
| `ssh_extra_args` | `[]` | Extra `ssh` arguments. |
| `probe_port` | `ssh_port` | TCP port that tells whether the PC is awake. |
| `exec` | `"ssh"` | `"local"` runs the commands with `sh -c` (tests, or the proxy on the PC itself). |

### `[ollama]`

| Option | Default | Description |
|---|---|---|
| `enabled` | `true` | Serve Ollama. `false` (e.g. not installed): its models aren't listed, its cache is dropped, it's never started. |
| `url` | `http://<host>:11434` | Ollama on the PC. |
| `client_api_key` | unset | Key Open WebUI's Ollama connection must send (its **Key** field). Unset: open, like Ollama. |
| `start_cmd` / `stop_cmd` | `sudo systemctl start ollama` / `sudo systemctl stop ollama` | Run over SSH. A `systemctl start` gets failure detection and log lines while starting. |
| `ready_timeout_secs` | `120` | Wait this long for Ollama's API after starting it. |
| `load_timeout_secs` | `900` | Maximum time for a model load. |
| `keep_alive` | unset | `keep_alive` for the proxy's own preloads (unset: Ollama's default). |

### `[strata]`

| Option | Default | Description |
|---|---|---|
| `enabled` | `true` | Serve Strata. |
| `listen` | `"0.0.0.0:8090"` | The proxy's OpenAI-compatible port for Strata. |
| `url` | `http://<host>:8080` | Strata on the PC: the port your presets use. Use the PC's IP address unless your presets have API keys (Strata refuses other host names from keyless clients, a DNS-rebinding guard). |
| `client_api_key` | unset | Key Open WebUI's Strata connection must send (`Authorization: Bearer` or `x-api-key`). Set it whenever your presets have API keys: the proxy adds those for every caller. |
| `cli` | `"~/.local/bin/strata"` | The `strata` command on the PC. A source install: `<Strata folder>/bin/strata`. |
| `auto_presets` | `true` | List every `strata launch` preset on the PC as a model, under its name (id: spaces become `-`). `false`: only `[[strata.models]]`. |
| `ready_timeout_secs` | `900` | Limit for starting Strata, loading its model, and waiting out its `503`s. A server that fails is reported at once. |
| `idle_unload_secs` | `1800` | Treat a model as ejected after this long without requests. A request's `keep_alive` overrides it. |
| `unload_on_eject` | `true` | On an eject, ask Strata to free the model's GPU memory (`POST /v1/unload`); the server keeps running and the next request loads it again. |
| `drop_params` | `[]` | Request fields removed before Strata sees them (rarely needed: Strata ignores fields it doesn't know). |
| `models` | `[]` | Optional `[[strata.models]]` entries, below. |

#### `[[strata.models]]` (optional)

Settings for a preset, or a model server that isn't one. An entry for a preset replaces the found preset of that name. The first model (these entries, then the found presets) is the default for a preheat without a model.

| Option | Default | Description |
|---|---|---|
| `id` | **required** | The model's id in Open WebUI (spaces become `-`; the id as written is its shown name). |
| `preset` | unset | The `strata launch` preset that serves it. Its key and the id its server reports are read from its run config. |
| `profile` | unset | Or a Strata profile (`strata profile create NAME --from-config …`), read the same way. |
| `start_cmd` / `stop_cmd` | unset | Or commands that start (in the background) and stop another server. Its `id` must be the one that server reports, and it must serve without a key. |
| `params` | `{}` | Default request parameters, used when a request doesn't set them: `temperature`, `top_p`, `top_k`, `min_p`, `presence_penalty`, `repetition_penalty`, `max_tokens`, `reasoning_effort` (`none`, `low`, `medium`, `high`), `reasoning_budget_tokens`, `chat_template_kwargs` (merged one level deep), … |
| `idle_unload_secs` | `[strata] idle_unload_secs` | Per-model idle timeout. |

```toml
[[strata.models]]
id = "Coder"
preset = "Coder"
params = { temperature = 0.6, top_p = 0.95, top_k = 20 }
idle_unload_secs = 3600
```

#### `[basalt]`

One Basalt server (a router) on the PC; its models come from its own config file, like Strata's presets.

| Option | Default | Description |
|---|---|---|
| `enabled` | `true` | Serve Basalt. `false` (not installed): its models aren't listed and it's never started. |
| `listen` | `"0.0.0.0:8091"` | The proxy's OpenAI-compatible port for Basalt. |
| `url` | `http://<host>:8080` | Basalt on the PC: the port in its config file. The proxy tells Basalt and Strata apart on a shared port. |
| `client_api_key` | unset | Key Open WebUI's Basalt connection must send (`Authorization: Bearer` or `x-api-key`). Set it whenever Basalt has an API key: the proxy adds that key for every caller. |
| `cli` | `"~/Projects/Basalt-Ampere/bin/basalt"` | The `basalt` binary on the PC. |
| `config_path` | `"~/Projects/Basalt-Ampere/basalt_config.json"` | Basalt's config file on the PC; its `models` are read on each wake. |
| `api_key_file` | unset | A file on the PC with Basalt's `--api-key-file` key (one line). The proxy passes it at start and reads it on discovery. |
| `auto_discover` | `true` | List every model in Basalt's config file as a model. `false`: only `[[basalt.models]]`. |
| `start_cmd` / `stop_cmd` | unset | Overrides. By default the proxy starts Basalt over plain SSH — `nohup bin/basalt serve --config …` detached in its folder, output to `switchyard-basalt.log` beside the config — and stops it with `pkill -TERM` matched against the server's own command line (Basalt's handler then shuts the engine down), waited for up to 30 s. |
| `ready_timeout_secs` | `900` | Limit for starting Basalt and loading a model through its router. |
| `idle_unload_secs` | `1800` | Treat the loaded model(s) as ejected after this long without requests. A request's `keep_alive` overrides it. |
| `unload_on_eject` | `true` | On an eject, ask Basalt to unload (`POST /v1/unload`); the server keeps running. |
| `drop_params` | `[]` | Request fields removed before forwarding. |
| `models` | `[]` | Optional `[[basalt.models]]` entries: `id` (the alias, spaces become `-`), `params`, `idle_unload_secs`. They override the discovered entry of the same alias. Their sampling defaults belong in Basalt's config file. |

### `[power]`

| Option | Default | Description |
|---|---|---|
| `poll_interval_secs` | `10` | How often the PC and services are checked. A backend counts as down after 3 failed checks in a row (or at once, when a request finds nothing listening). |
| `idle_shutdown_secs` | `600` | Suspend after nothing has been loaded for this long. |
| `auto_suspend` | `true` | Enable the idle suspend. |
| `only_suspend_if_woken_by_proxy` | `true` | Never auto-suspend a PC someone else woke. Eject and `/proxy/sleep` still work. |
| `suspend_cmd` | `sudo systemctl suspend` | Run over SSH. |
| `stop_services_before_suspend` | `true` | Stop Ollama and Strata first. |
| `exclusive_backends` | `true` | Stop one backend before starting the other (they share the GPU). |
| `embeddings_keep_strata` | `true` | Ollama embedding requests start Ollama next to Strata. A Strata request then leaves an Ollama that holds only embedding models running. |
| `model_management_keeps_strata` | `true` | Ollama downloads, deletes, copies and creates start Ollama next to Strata (they need no GPU). |
| `finish_answers_before_switch` | `false` | Before stopping a backend to switch to another (or to another Strata preset), let its running answers finish (up to 10 min). `false`: the switch cuts them off. |
| `eject_suspends` | `true` | Ejecting the last loaded model suspends the PC. |
| `eject_grace_secs` | `10` | A new request within this time after an eject cancels that suspend. |

### `[ui]`

| Option | Default | Description |
|---|---|---|
| `stream_wake_progress` | `true` | Show the progress text in streaming chats. |
| `progress_interval_secs` | `5` | How often a running step reports its elapsed time. |

### Coming from an older version

Options that no longer exist (`[strata] api_key`, `single_api_key`, `profile`, `preset`, `start_cmd`, `stop_cmd`, `fallback_models`, a model's `api_key` or `served_id`) are refused with a message saying what replaced them: Strata's keys and model ids are read from the PC now, and presets are found by themselves. Delete those lines.

---

## Using it from Open WebUI

**Models.** Ollama's models appear on the Ollama connection, your Strata presets (by name) and your Basalt models on their OpenAI connections, all while the PC sleeps. The Loaded indicator shows what is in memory. A new Strata preset appears after the PC's next wake (or at once with [`/proxy/purge?backend=strata`](#control-api-and-curl)); a new Ollama model is pulled as usual (Admin → Settings → Models → Manage), waking the PC with its progress in the download box. Strata has no download API: its download button answers with what to do instead.

**Eject** on a Strata or Basalt model frees its GPU memory; Eject on an Ollama model unloads it. Either way, with nothing left loaded, the PC sleeps after the grace period. **Load** on a Strata model wakes the PC and starts it.

**Parameters** you set in Open WebUI (per model or per chat) reach the backend unchanged: temperature, top-k/p, min-p, penalties, seed, stop, max tokens, JSON format, logit bias, reasoning effort, tools, custom parameters. Details per backend:

| | Ollama | Strata |
|---|---|---|
| Context length (`num_ctx`) and load options | used for the load too; a change shows as a reload. A preheat loads the model with the options of its last chat | set by the preset (choose it in `strata launch`) |
| `keep_alive` | forwarded | applied by the proxy (`0`: ejected after the reply, `-1`: never idle-ejected, `"30m"`: after 30 min) |
| **Think** switch, `num_predict` | forwarded | translated: Think off = `reasoning_effort: "none"`, a level = that effort; `num_predict` = `max_tokens` |
| Model defaults | the Modelfile | `[[strata.models]] params`; Open WebUI's values win, and Think on beats a default that turns thinking off |
| Model details | `/api/show`, cached | Strata's own: context size, image input, aliases, image model (each preset keeps its own) |
| Continue | as usual | Strata has no continuation: Continue starts a new reply |

Basalt behaves like Strata for parameters: `keep_alive` is applied by the proxy, `think`/`num_predict` are translated, and sampling defaults live in Basalt's config file (entries' own values) rather than the proxy. (A `[[basalt.models]] params` entry still fills gaps when set.)

Custom connection headers, Open WebUI's user-info headers and cookies are passed on; the proxy's own client keys never are.

**Tools, web search, code interpreter** run inside Open WebUI; tool calls and reasoning pass through unchanged. For Qwen-class models set **Function Calling: Native** in the model's Advanced Params. To switch thinking off for a Strata model, set **Think** off or **Reasoning Effort** `none`, or put `reasoning_effort = "none"` in its `params`.

---

## Control API and curl

The control endpoints live on the main port (`:11434`) under `/proxy/*`. Send `control_api_key` as `Authorization: Bearer <key>` (or `X-API-Key: <key>`). Every reply is JSON with a readable `message`; add `format=text` to get only the message:

```
🟢 AI PC is awake
Ollama: stopped
Strata: Coder loaded
😴 Sleeps in 8 min if unused
```

Wake, preheat and sleep answer at once (`202 Accepted`, or `200` when already done) and carry on in the background. A preheated model that's never used is unloaded after its idle time, and the PC then sleeps as usual.

Set these once per shell (the model names below are examples; `/proxy/models` lists yours):

```bash
KEY='<control_api_key>'
URL='http://<server-ip>:11434'        # or your Caddy domain: https://ai.example.com
AUTH="Authorization: Bearer $KEY"
```

**Status**

```bash
curl -s -H "$AUTH" "$URL/proxy/status?format=text"        # readable summary
curl -s -H "$AUTH" "$URL/proxy/status"                    # JSON: ready_models, phase, last_error, …
curl -s -H "$AUTH" "$URL/proxy/models?format=text"        # every model you can preheat
```

**Wake and sleep**

```bash
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?backend=none&format=text"     # wake the PC, start nothing
curl -s -X POST -H "$AUTH" "$URL/proxy/sleep?format=text"                 # stop everything and suspend now
curl -s -X POST -H "$AUTH" "$URL/proxy/keep-awake?format=text"            # cancel the sleep countdown
curl -s -X POST -H "$AUTH" "$URL/proxy/keep-awake?on=false&format=text"   # resume it (fresh idle timer)
```

**Preheat** (wake if needed, start the backend, load the model)

```bash
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?model=Coder&format=text"                 # a Strata preset
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?model=Big-128K&format=text"              # the preset "Big 128K"
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?model=qwen3.6:35b-a3b&format=text"       # an Ollama model
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?model=qwen3.6:35b-a3b&num_ctx=65536&format=text"   # with a context size
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?backend=strata&format=text"              # Strata, the running or first preset
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?backend=basalt&model=qwen4&format=text"     # a Basalt model (its router loads it)
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?backend=ollama&format=text"              # Ollama, no model loaded
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?backend=ollama&model=<name>&format=text" # a name both backends have
```

The backend follows from the model's name. An Ollama model is loaded with the context size and options of its last chat (or `num_ctx`), so that chat doesn't reload it. Asking for another Strata preset than the running one switches.

**Wait until a model answers**

```bash
M='Coder'
curl -s -X POST -H "$AUTH" "$URL/proxy/wake?model=$M&format=text"; echo
until curl -s -H "$AUTH" "$URL/proxy/status" | grep -q "\"ready_models\":\[[^]]*\"$M\""; do sleep 5; done
echo "$M is ready"
```

`ready_models` lists the models that answer right away: Ollama's loaded models, and the Strata model once it's in memory.

**Eject**

```bash
curl -s -X POST -H "$AUTH" "$URL/proxy/eject?backend=strata&format=text"               # whatever Strata model is loaded
curl -s -X POST -H "$AUTH" "$URL/proxy/eject?backend=basalt&format=text"               # whatever Basalt model is loaded
curl -s -X POST -H "$AUTH" "$URL/proxy/eject?backend=strata&model=Coder&format=text"   # only if that one is loaded
curl -s -X POST -H "$AUTH" "$URL/proxy/eject?backend=ollama&format=text"               # every loaded Ollama model
curl -s -X POST -H "$AUTH" "$URL/proxy/eject?backend=ollama&model=qwen3.6:35b-a3b&format=text"   # one of them
```

**Refresh the model lists**

```bash
curl -s -X POST -H "$AUTH" "$URL/proxy/purge?format=text"                  # both
curl -s -X POST -H "$AUTH" "$URL/proxy/purge?backend=strata&format=text"   # re-read the presets now (PC awake)
curl -s -X POST -H "$AUTH" "$URL/proxy/purge?backend=ollama&format=text"
```

A backend that runs is read again at once; the other's models come back the next time it runs.

---

## Tinycast extension (.tcext)

[`extension/`](extension) is **Switchyard** (`switchyard`), a native Tinycast extension: the AI PC in your Mac's launcher, with native lists and pages instead of command output. It is written in Rust and ships as a native Tinycast bundle — a `switchyard.tcext` directory (a `Contents/MacOS/switchyard` binary, a `Contents/Resources/extension.json` manifest and assets) inside the release zip `switchyard-extension-<tag>.zip` (unzipping yields the `switchyard.tcext` folder). Extensions in the old Raycast/JS format no longer load on Tinycast ≥0.23.

It ships 14 commands:

| Command | What it does |
|---|---|
| **Preheat Model** (`models`) | Your Strata presets, Basalt models and Ollama models in a searchable list, filterable by backend, tagged *Loaded*, *Loading…* or *Running*. ↵ preheats; ⌘↵ preheats and counts until the model answers (or says why its start failed); ⌘K picks an Ollama context size; ⌘E ejects (Strata or Ollama). |
| **Host Status** (`status`) | The proxy's status, live: the PC, Strata, Ollama, what's ready, when the PC sleeps, the last error. Actions to preheat, wake, eject, sleep (asks first) and open the monitor. |
| **Strata Monitor** (`monitor`) | Strata's monitor (`strata monitor --once`, over SSH), refreshed every 3 s inside the launcher. ⌘T opens the full interactive monitor in Terminal. |
| **Basalt Monitor** | Basalt's metrics through the proxy (loaded model, tok/s), refreshed every 3 s. |
| **Basalt Stats** (`basalt-stats`) | Live Basalt inference stats from its monitor API: single-stream per-request rates (decode tok/s, first-token time, prefill, cache hits, draft acceptance) and parallel/batched stats (in-flight vs capacity, running vs batch slots, per-slot throughput). |
| **Menu Bar** (`menu-bar`) | Open WebUI's logo in the menu bar, with what's loaded (or happening) as its title, and a menu with the status, a **Preheat** submenu of every model, and the actions. While a sleep countdown is running it offers **Cancel sleep countdown** (and **Resume sleep countdown** once cancelled). Refreshes every 30 s and whenever you open it. |
| **Preheat Strata** | One step: starts Strata with the running preset, or else the first one. |
| **Preheat Basalt** | One step: starts Basalt and loads its loaded or first model. |
| **Preheat Model by Name** | Type a model, optionally an Ollama context (`64k`, `65536`). |
| **Wake Host**, **Sleep Host**, **Eject All Models** (Strata's and Ollama's), **Refresh Model Lists** | One step each; the proxy's reply appears as a short message. |
| **Strata Monitor in Terminal** | Wakes the PC if needed, then opens `strata monitor` in a new window of your terminal app. |

Every command is separate, so you can turn on only the ones you use: in Tinycast, **Settings → Extensions → Switchyard** has a checkbox (and a hotkey field) for each command, and the menu bar one has **Show in menu bar**.

### Parity with the Raycast-era extension

The Rust extension is a behavioral port of the original Raycast/TypeScript
extension: same commands, same preferences, the same proxy calls and the same
on-screen texts. A few behaviors of the old extension are not representable on
Tinycast ≥0.23 and are deliberately dropped or adapted:

- **No cross-command jumps.** The menu-bar items "Status…", "Strata Monitor…"
  and "Basalt Monitor…" used to launch the matching command; Tinycast has no
  mechanism for one command to launch another, so those items are gone, and the
  menu-bar error line is shown but no longer clickable. "Strata Monitor in
  Terminal" and "Refresh Model Lists" stay — they run as side effects.
- **No tooltips, no icons.** The Tinycast menu-bar wire carries no tooltip or
  icon fields, so the menu-bar icon and the per-item icons are dropped, and
  item subtitles are folded into the item titles instead.
- **No view titles.** The List/Detail wire has no title field, so the list
  views lose their navigation titles; Basalt Stats keeps a `# Basalt Stats`
  heading in its markdown body instead.
- **Toasts are one-shot.** The old extension animated a toast through
  preheat → waiting → ready; Tinycast can only show a fire-and-forget HUD, so
  each action shows its fixed text once ("Preheating …", "Ejecting …") and the
  re-rendered view is the progress feedback.
- **`isLoading` is always false.** The extension fetches synchronously per
  render, so lists never show a loading state.
- **Event-driven, not polled.** The old extension polled the proxy on a timer;
  the Rust extension re-renders only on Tinycast events (screen shown, action
  taken), so the menu-bar interval costs no background traffic.
- **Slightly wider terminal support.** "Open in Terminal" recognizes Kitty,
  Alacritty and WezTerm by name, in addition to the old Ghostty → Terminal.app
  fallback.
- **No empty-list action.** The Models view's empty state cannot carry a
  "Refresh Model Lists" button (the Tinycast empty-state wire is
  `{kind, title, message}`); refresh from the command palette instead.
- **No stale data on outage.** The old extension kept showing the last known
  status with a "Can't read the proxy right now" banner when the proxy was
  unreachable; this port renders fresh on every show, so an unreachable proxy
  shows the "## Can't read the proxy" error page instead of stale rows.

### Install

On a release Tinycast ≥0.23 there is **currently no end-user install path**: bundle discovery is DEBUG-build-only and extension signing is anchored to Tinycast's author. The only working path today: run a Tinycast DEBUG build (built from source) with developer mode enabled, and place the bundle at `~/Library/Application Support/DeveloperExtensions/switchyard.tcext` (copy or symlink; the target directory keeps the `.tcext` name). Expect a real install path (store) in a future Tinycast release; until then the zip is the artifact and the DEBUG path is the documented workaround.

Then open any of its commands once; it asks for its settings:

| Setting | |
|---|---|
| **Proxy URL** (`proxy-url`) | The proxy's main port, e.g. `http://<server-ip>:11434`, or your Caddy domain from outside |
| **Control API Key** (`api-key`) | `control_api_key` from the proxy's `config.toml` |
| **SSH Login on the Host** (`pc-ssh`) | For the two monitor commands, e.g. `you@192.168.1.50` or a `Host` from `~/.ssh/config`. It needs a key without a password prompt: `ssh-keygen -t ed25519`, then `ssh-copy-id you@192.168.1.50` |
| **Strata Command on the PC** (`strata-cli`) | Default `~/.local/bin/strata` |
| **Terminal App** (`terminal`) | The app the full monitor opens in: **Choose…** any app. Not set: Ghostty when it's installed, else Terminal. Ghostty, kitty, Alacritty and WezTerm are started with the monitor as their command; Terminal, iTerm2 and other apps are handed a script file to run |

The monitor reaches the PC over SSH, which works on your home network (or over a VPN); everything else goes through the proxy, so it also works through Caddy from anywhere.

In Ghostty (1.3 or newer) the monitor opens through Ghostty's AppleScript support: the first time, macOS asks to let Tinycast control Ghostty. Older Ghostty versions are started with `-e` instead, and may ask before running the monitor.

Inside the extension the PC goes by the proxy's [`[pc] name`](#pc) (default "AI PC"): set it there once, and the chat progress, curl replies and the extension all use it.

The icon and menu bar icon are Open WebUI's logo (the menu bar's resized to its 18 pt size), under the Open WebUI License (`extension/assets/ICON-NOTICE.txt`); the extension isn't affiliated with Open WebUI.

To change the extension: edit `extension/src` (Rust), rebuild with `cargo build` inside `extension/`, and copy the new `switchyard` binary into the bundle's `Contents/MacOS/`.

---

## Tinycast and Shortcuts on a Mac

Without the extension, the curl commands below run as [Tinycast](https://github.com/abue-ammar/tinycast) custom commands (from its launcher or a global hotkey), or in a Shortcuts **Run Shell Script** action. They're written for zsh, macOS's shell, and are the same in both.

### Set up once

The commands read the proxy's address and key from your shell environment, so the key lives in one file instead of in every command. Put this in `~/.zshenv`, which every zsh reads (Tinycast's commands and Shortcuts' scripts included):

```zsh
export SWY_URL='http://<server-ip>:11434'     # or your Caddy domain: https://ai.example.com
export SWY_KEY='<control_api_key>'
export SWY_PC='you@<pc-ip>'                    # SSH login on the AI PC (for the Strata monitor)
```

Then make it private: `chmod 600 ~/.zshenv`.

**In Tinycast**, turn on **Settings → Commands** once. Then for each command: **Create Custom Command**, give it the name, paste the command, add the arguments listed, and tick **Show output** where the table says so. The output window shows the proxy's reply as it arrives and has a **Stop** button.

**In Shortcuts** (Mac only): add a **Run Shell Script** action with **Shell** `zsh` and the command as its script. For a command with arguments, set **Pass Input** to **as arguments** and feed it the values, e.g. from **Ask for Input** or **Choose from List**. Add **Show Result** to see the reply.

### The commands

| Name | Arguments | Show output | Command |
|---|---|---|---|
| AI status | | on | [status](#ai-status) |
| AI models | | on | [models](#ai-models) |
| AI wake PC | | on | [wake](#ai-wake-pc) |
| AI preheat Strata | | on | [preheat Strata](#ai-preheat-strata) |
| AI pick and preheat | | on | [pick and preheat](#ai-pick-and-preheat) |
| AI preheat | Model (required), Context (optional) | on | [preheat](#ai-preheat) |
| AI preheat and wait | Model (required), Context (optional) | on | [preheat and wait](#ai-preheat-and-wait) |
| AI eject Strata | | on | [eject](#ai-eject-strata) |
| AI sleep | | on | [sleep](#ai-sleep) |
| AI refresh models | | on | [refresh](#ai-refresh-models) |
| Strata monitor | Model (optional) | off | [monitor](#strata-monitor) |
| Strata snapshot | | on | [snapshot](#strata-snapshot) |

#### AI status

```zsh
curl -s -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/status?format=text"
```

#### AI models

Every model you can preheat, from the cache (works while the PC sleeps):

```zsh
curl -s -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/models?format=text"
```

#### AI wake PC

Wakes the PC without starting a model server:

```zsh
curl -s -X POST -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/wake?backend=none&format=text"
```

#### AI preheat Strata

One step: wakes the PC and starts Strata with the running preset, or else the first one in the model list. For one particular preset, put it in the URL: `…/proxy/wake?model=Big-128K&format=text`.

```zsh
curl -s -X POST -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/wake?backend=strata&format=text"
```

#### AI pick and preheat

Two steps: run it, then pick the model from a list. The list comes from the proxy's cache, so it works while the PC sleeps; Cancel does nothing.

```zsh
models=(${(f)"$(curl -s -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/models?format=text" | sed -n 's/^  • //p')"})
(( $#models )) || { echo "❌ No models: check SWY_URL and SWY_KEY"; exit 1 }
m=$(osascript -e 'on run argv' -e 'activate' \
  -e 'set r to choose from list argv with title "Preheat" with prompt "Which model?"' \
  -e 'if r is false then return ""' -e 'return item 1 of r' -e 'end run' $models)
[[ -n $m ]] || exit 0
curl -s -X POST -G -H "Authorization: Bearer $SWY_KEY" --data-urlencode "model=$m" -d format=text "$SWY_URL/proxy/wake"
```

For Strata presets only, change the `sed` part to `sed -n '/^Strata:/,$ s/^  • //p'`. The list is a macOS dialog (AppleScript's `choose from list`); the first time, macOS may ask to let Tinycast (or Shortcuts) control your Mac.

#### AI preheat

Wakes the PC if needed, starts the model's backend and loads it. `$1` is the model (a Strata preset like `Big-128K`, or an Ollama model like `qwen3.6:35b-a3b`), `$2` an optional Ollama context size (`65536`). Spaces and other characters are encoded for you.

```zsh
curl -s -X POST -G -H "Authorization: Bearer $SWY_KEY" --data-urlencode "model=$1" ${2:+-dnum_ctx=$2} -d format=text "$SWY_URL/proxy/wake"
```

#### AI preheat and wait

The same, then waits until the model answers (up to 10 min), showing the time. It stops at once with the reason if the start fails.

```zsh
st() { curl -s -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/status" }
err() { [[ $1 == *'"last_error":"'* ]] && print -r -- "${${1#*\"last_error\":\"}%%\",\"*}" }
e0=$(err "$(st)")
r=$(curl -s -X POST -G -H "Authorization: Bearer $SWY_KEY" --data-urlencode "model=$1" ${2:+-dnum_ctx=$2} -d format=text "$SWY_URL/proxy/wake")
print -r -- "$r"; [[ $r == ❌* || -z $r ]] && exit 1
for i in {1..120}; do
  s=$(st)
  [[ ${${s#*\"ready_models\":\[}%%\]*} == *\"$1\"* ]] && { print "\n✅ $1 is ready"; exit 0 }
  e=$(err "$s"); [[ -n $e && $e != $e0 ]] && { print -- "\n❌ ${e//\\\"/\"}"; exit 1 }
  printf '\r⏳ %ss' $((i*5)); sleep 5
done
print "\n❌ Not ready after 10 min"; exit 1
```

#### AI eject Strata

```zsh
curl -s -X POST -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/eject?backend=strata&format=text"
```

For Ollama's models, use `backend=ollama` (all of them, or one with `&model=…`).

#### AI sleep

```zsh
curl -s -X POST -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/sleep?format=text"
```

#### AI refresh models

Forgets the cached model lists and reads the Strata presets again (when the PC is awake):

```zsh
curl -s -X POST -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/purge?format=text"
```

#### Strata monitor

Opens Strata's live monitor (`strata monitor`, the same screen `strata launch` shows) in a Terminal window, over SSH. It wakes the PC first if it sleeps; with a model as `$1` it also starts that model, so you can watch it load. `q` leaves the monitor; Strata keeps running.

```zsh
if [[ -n $1 ]]; then q=(--data-urlencode "model=$1"); else q=(-d backend=none); fi
curl -s -o /dev/null -X POST -G -H "Authorization: Bearer $SWY_KEY" $q "$SWY_URL/proxy/wake"
f=${TMPDIR:-/tmp}/strata-monitor-$$.command
cat > $f <<'SCRIPT'
#!/bin/zsh
rm -f "$0"
printf 'Waiting for the AI PC'
for i in {1..90}; do
  curl -s -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/status" | grep -q '"host_up":true' && break
  printf '.'; sleep 2
done
print
ssh -t "$SWY_PC" '~/.local/bin/strata monitor'
SCRIPT
chmod +x $f && open -a Terminal $f
```

The monitor is a full-screen terminal app, which Tinycast's output window can't host, so this command hands it to Terminal (via a temporary `.command` file that removes itself). For iTerm2, replace `open -a Terminal` with `open -a iTerm`. For Ghostty (1.3 or newer), replace the last line with:

```zsh
chmod +x $f && osascript -e 'on run argv' -e 'tell application "Ghostty"' -e 'activate' \
  -e 'set cfg to new surface configuration' -e 'set win to new window with configuration cfg' \
  -e 'set term to focused terminal of selected tab of win' \
  -e 'input text (item 1 of argv) to term' -e 'send key "enter" to term' -e 'end tell' -e 'end run' "$f"
```

It needs SSH from this Mac to the PC without a password prompt: make a key on the Mac (`ssh-keygen -t ed25519`) and copy it to the PC (`ssh-copy-id $SWY_PC`). SSH works on your home network; from outside, only over a VPN (Tailscale, WireGuard).

#### Strata snapshot

One snapshot of the monitor's numbers, in Tinycast's output window (no Terminal):

```zsh
curl -s -H "Authorization: Bearer $SWY_KEY" "$SWY_URL/proxy/status" | grep -q '"host_up":true' \
  || { echo "💤 The AI PC is asleep"; exit 0 }
ssh -o BatchMode=yes "$SWY_PC" '~/.local/bin/strata monitor --once --color always'
```

> [!TIP]
> A PC woken only to watch the monitor still goes back to sleep after `idle_shutdown_secs` with nothing loaded. Preheat a model (the monitor's Model argument) to keep it awake while you watch.

---

## Apple Shortcuts

Every control call is one **Get Contents of URL** action, which works on iPhone, iPad, Mac and Apple Watch (on a Mac, the [curl commands](#tinycast-and-shortcuts-on-a-mac) work too). Use your [Caddy](#remote-access-with-caddy) domain from outside, or the server's LAN address at home.

### One-tap shortcuts

1. **Get Contents of URL**: the URL from the table, then **Show More**:
   - **Method:** as in the table
   - **Headers:** `Authorization` = `Bearer <control_api_key>`
2. **Show Result** (or **Show Notification**) with *Contents of URL*.

| Shortcut | URL | Method |
|---|---|---|
| AI status | `https://ai.example.com/proxy/status?format=text` | GET |
| Wake PC | `https://ai.example.com/proxy/wake?backend=none&format=text` | POST |
| Preheat Strata | `https://ai.example.com/proxy/wake?backend=strata&format=text` | POST |
| Preheat Coder | `https://ai.example.com/proxy/wake?model=Coder&format=text` | POST |
| Preheat Ollama model | `https://ai.example.com/proxy/wake?model=qwen3.6:35b-a3b&format=text` | POST |
| Preheat with 64K context | `https://ai.example.com/proxy/wake?model=qwen3.6:35b-a3b&num_ctx=65536&format=text` | POST |
| Eject Strata | `https://ai.example.com/proxy/eject?backend=strata&format=text` | POST |
| Eject Ollama | `https://ai.example.com/proxy/eject?backend=ollama&format=text` | POST |
| Sleep | `https://ai.example.com/proxy/sleep?format=text` | POST |
| Cancel sleep countdown | `https://ai.example.com/proxy/keep-awake?format=text` | POST |
| Refresh models | `https://ai.example.com/proxy/purge?format=text` | POST |

The reply is a short text to read, e.g. that the PC is waking and when the model will be ready.

### Pick a model from a list

The list comes from the proxy's cache, so this works while the PC sleeps.

1. **Get Contents of URL**: `https://ai.example.com/proxy/models`, **GET**, with the header.
2. **Get Dictionary Value**: *Value* for key `all` (or `strata` / `ollama`).
3. **Choose from List**, prompt "Which model?".
4. **URL Encode** the *Chosen Item*.
5. **Get Contents of URL**: `https://ai.example.com/proxy/wake?format=text&model=` followed by *URL Encoded Text*, **POST**, with the header.
6. **Show Result**.

For an Ollama context size, add between steps 4 and 5 a **Choose from Menu** with `Default`, `32K`, `64K`, `128K`, each with a **Text** of nothing, `&num_ctx=32768`, `&num_ctx=65536`, `&num_ctx=131072`, and insert its *Menu Result* at the end of step 5's URL.

### Notify me when it's ready

Append to a preheat shortcut:

1. **Repeat** 60 times:
   - **Wait** 10 seconds
   - **Get Contents of URL**: `https://ai.example.com/proxy/status`, **GET**, with the header
   - **Get Dictionary Value**: *Value* for `ready_models`
   - **Combine Text**: *Dictionary Value* with **New Lines**
   - **If** *Combined Text* **contains** the model name:
     - **Show Notification** "✅ ready"
     - **Stop This Shortcut**
   - **End If**
2. **Show Notification** "Still not ready after 10 minutes. Check the status."

### Making them handy

- Put them on the **Home Screen**, in a widget, or run them by voice ("Hey Siri, preheat Coder").
- **Automations**: e.g. weekdays 8:30 → *Preheat Coder*; arriving home → *Wake PC*; leaving → *Sleep*. Turn off "Ask Before Running".
- On a Mac: the menu bar, or a keyboard shortcut.

> [!WARNING]
> The key is stored in plain text in each shortcut. Don't share them. If a key leaks, make a new one (`openssl rand -hex 32`), then update `control_api_key` and the shortcuts.

---

## Remote access with Caddy

Put the proxy on your domain, over HTTPS ([`Caddyfile.example`](Caddyfile.example)). Caddy gets the TLS certificate itself, so keys never travel in clear text. The domain must point at your public IP with port 443 forwarded to Caddy (or use a VPN such as Tailscale and skip the port forward).

```caddy
ai.example.com {
	handle_path /proxy/strata/* {
		reverse_proxy 192.168.1.10:8090 {    # the server's LAN IP (the proxy uses host networking)
			flush_interval -1                # stream answers and the wake progress as they come
		}
	}
	handle_path /proxy/ollama/* {
		reverse_proxy 192.168.1.10:11434 {
			flush_interval -1
		}
	}
	handle /proxy/* {
		reverse_proxy 192.168.1.10:11434
	}
	handle {
		reverse_proxy 192.168.1.10:3000      # Open WebUI (or: respond 404)
	}
}
```

Everything of the proxy is under `/proxy`, which Open WebUI doesn't use, so both share one domain: Open WebUI keeps every other path, its own `/api` and `/ollama` included.

| From outside | URL | Key |
|---|---|---|
| Control API (curl, Shortcuts, the extension) | `https://ai.example.com` | `control_api_key` |
| Strata, OpenAI-compatible (Open WebUI, OpenCode, …) | `https://ai.example.com/proxy/strata/v1` | `[strata] client_api_key` |
| Ollama API (Open WebUI's Ollama connection) | `https://ai.example.com/proxy/ollama` | `[ollama] client_api_key` |
| Ollama, OpenAI-compatible | `https://ai.example.com/proxy/ollama/v1` | `[ollama] client_api_key` |
| Open WebUI | `https://ai.example.com` | its own login |

> [!IMPORTANT]
> Set `[ollama] client_api_key` before exposing `/proxy/ollama`: without it, the Ollama port answers anyone, and anyone could wake your PC and use it. Then add the key to Open WebUI's Ollama connection (its **Key** field), on your LAN too. Do the same for the Strata port with `[strata] client_api_key`: the code allows it to be empty, and then that port answers anyone too. To keep a backend on your LAN, leave its block out.

Long cold starts are fine: Caddy has no response timeout, and the progress keeps the stream busy. A client's own timeout still applies (raise it, e.g. `AIOHTTP_CLIENT_TIMEOUT` in Open WebUI).

---

## API reference

### Main port (`:11434`): Ollama API and control

| Endpoint | Behavior |
|---|---|
| `GET /`, `GET /api/version` | Answered by the proxy. |
| `GET /api/tags` | Ollama's models, from the cache. Never wakes the PC. |
| `GET /api/ps` | Ollama's loaded models; empty while the PC sleeps. An ejected model disappears at once. |
| `POST /api/show` | Forwarded while Ollama runs, else from the cache. |
| `POST /api/chat`, `/api/generate`, `/api/embed`, `/api/embeddings` | Wake, start, load (with the request's `options` and `keep_alive`), forward unchanged. An empty request with `keep_alive: 0` is an eject. Streaming chats and generations get the progress first (`thinking`); errors then arrive in the stream as `{"error": "…"}`. |
| other `/api/*` (pull, push, create, copy, delete, blobs) | Changing calls wake the PC and start Ollama; streamed pull/push/create show the wake as `{"status": …}` lines. Reading calls are answered only while Ollama runs. The model list refreshes after a change. |
| `GET /v1/models`, `/v1/models/{id}`, `POST /v1/*` | Ollama's OpenAI-compatible API, with the same wake logic. |
| `GET /proxy/status` | State: `pc_name`, `host_up`, `phase`, `ollama_up`, `ollama_loaded`, `strata_up`, `strata_loaded`, `strata_running`, `strata_loading`, `strata_loading_model`, `strata_ready`, `basalt_up`, `basalt_loaded`, `basalt_loading`, `basalt_loading_model`, `basalt_ready`, `ready_models`, `strata_keep_alive`, `idle_for_secs`, `suspend_in_secs`, `eject_suspend_in_secs`, `keep_awake`, `woken_by_proxy`, `inflight`, `last_error`, `error_count`, `cached_models` (`ollama`, `strata`, `basalt`), `message`. |
| `GET /proxy/models` | `{"strata": [...], "basalt": [...], "ollama": [...], "all": [...], "names": {id: name}}` (`names`: presets shown under another name than their id). |
| `POST /proxy/wake?[model=…][&backend=ollama\|strata\|basalt\|none][&num_ctx=N]` | Wake and preheat in the background. Unknown models and disabled backends are refused at once. |
| `POST /proxy/eject?backend=strata\|basalt\|ollama[&model=…]` | Eject the Strata/Basalt model (with `model`: only if that one is loaded), or Ollama's loaded models (with `model`: that one). Says so when nothing was loaded. `backend` defaults to `strata`. |
| `POST /proxy/sleep` | Stop the services and suspend now. |
| `POST /proxy/keep-awake[?on=false]` | Cancel the sleep countdown: while on, neither the idle suspend nor an eject's grace suspend fires (a pending eject sleep is cancelled at once). `on=false` resumes the countdown with a fresh idle timer. Refused while the PC is asleep or already suspending. |
| `POST /proxy/purge[?backend=ollama\|strata\|basalt]` | Forget the cached model lists; a running backend (and, for Strata/Basalt, the presets/models) is read again at once. |
| `GET /proxy/basalt-metrics` | Basalt's own `/metrics` through the proxy (`{"metrics": …}`). Only while Basalt runs; never wakes the PC. |
| `GET /proxy/basalt-monitor` | Basalt's per-request monitor records and per-slot stats through the proxy (`{monitor, slots, message}`). 404 when Basalt is disabled, 503 when Basalt is down (never wakes the PC), 502 on upstream failure. |

All `/proxy/*` calls accept `format=text`.

### Strata port (`:8090`)

| Endpoint | Behavior |
|---|---|
| `GET /v1/models`, `/models`, `/v1/models/{id}` | The models (`[[strata.models]]`, then the found presets) with Strata's own details and llama.cpp-style `loaded` and `status.value` (`loaded`, `loading`, `unloaded`). |
| `GET /models/sse` | llama.cpp-style live status events. |
| `POST /models/load`, `/v1/models/load` | Wake and start that model in the background (Open WebUI's Load). |
| `POST /models/unload`, `/v1/models/unload` | Eject (Open WebUI's Eject); ignored if that model isn't loaded. |
| other `POST` (chat/completions, responses, messages, images, …) | Wake, start or switch, load, then forward with the model's key: unchanged, except `keep_alive` (applied by the proxy), `think`/`num_predict` (translated), `drop_params` (removed) and the model's `params` (filling gaps). Strata's `503`s are waited out. Unknown models get `404`; an alias or the image model counts as its model. Streaming chat completions get the progress first (`delta.reasoning_content`). |
| `POST`/`DELETE /models` | `501`: Strata models are installed on the PC with `strata launch`. |
| other `GET`, `HEAD`, `OPTIONS` | Forwarded while Strata runs (one attempt); `503` while the PC sleeps. |

### Basalt port (`:8091`)

Like the Strata port, for Basalt's router: the models (from its config file on the PC, then `[[basalt.models]]`) with llama.cpp-style `loaded`/`status.value`, `/models/sse`, Load (`POST /v1/load` through the router) and Eject (`POST /v1/unload`), and every other request waking, starting and forwarding unchanged (except `keep_alive`, `think`/`num_predict` translation and `drop_params`). Picking another model needs no restart — Basalt swaps inside its server while requests wait. Unknown models get `404`. Model downloads/deletes answer `501` (edit Basalt's config file on the PC). Its Anthropic API (`/v1/messages`) passes through like Strata's.

---

## Troubleshooting

`/proxy/status?format=text` and `docker compose logs` say what the proxy is doing and why. Common cases:

<details>
<summary><b><code>Is a directory</code> errors right after the first start</b></summary>

Docker created `ssh/id_ed25519` (or `config.toml`) as an empty directory, because the file didn't exist yet. Stop the stack, remove them if they are directories (`ls -ld`), create the files, start again:

```bash
docker compose down
sudo rm -rf ssh/id_ed25519 config.toml
```
</details>

<details>
<summary><b>The config is refused at startup</b></summary>

The message names the problem. `… was removed: …` means an option from an older version (see [Coming from an older version](#coming-from-an-older-version)): delete it. `unknown field` is a typo. A `[[strata.models]]` entry needs `preset`, `profile`, or `start_cmd` with `stop_cmd`.
</details>

<details>
<summary><b>The PC never wakes</b></summary>

- Test Wake-on-LAN from the server with another tool (`wakeonlan <mac>`).
- Put the subnet broadcast (`192.168.1.255:9`) first in `wol_targets`.
- Keep `network_mode: host` in `docker-compose.yml`.
- Some network cards need `ethtool -s <iface> wol g` on each boot (see [The AI PC](#1-the-ai-pc)).
</details>

<details>
<summary><b>A Strata preset doesn't appear in Open WebUI</b></summary>

The proxy log says why (`Strata model not usable: NAME: …`):
- **serves on the PC only:** its Access is "This computer only" or "Cloudflare tunnel". Run `strata launch --preset NAME --access lan --save-preset NAME`.
- **serves on port N, the proxy expects M:** give it the port in `[strata] url`: `strata launch --preset NAME --port M --save-preset NAME`.
- **never started:** start it once (`strata launch --preset NAME`), then `strata launch --stop`.

Presets are read on each wake, or right away with `POST /proxy/purge?backend=strata`. `could not read the Strata setup` means `strata launch --list-presets` or `strata profile list` failed over SSH: check `[strata] cli` (`command -v strata` on the PC) and that Strata is 0.2.3 or newer. If `curl http://<server>:8090/v1/models` lists the model, check its visibility in Open WebUI (Admin → Settings → Models).
</details>

<details>
<summary><b><code>✗ Starting Strata (…) failed: … Strata's profile … is failed</code></b></summary>

The server ended while starting; the lines below it are its own last log lines (also in `~/.local/state/strata/runtime/<profile>.server.log` on the PC). Usually not enough memory for that model and context (choose a smaller context in `strata launch`), or a missing engine for the card (`strata update`). Watch a start by hand: `strata runtime start --profile <profile> --wait 600`.
</details>

<details>
<summary><b><code>Strata listens on 127.0.0.1:8080 on the PC, but the proxy connects to …</code> / <code>… a firewall</code></b></summary>

The first: the preset serves on the PC only; choose Access **My local network** (`--access lan`) and save it again. The second: something listens, but the PC's firewall drops the connection; open the port (see [Firewall](#1-the-ai-pc)).
</details>

<details>
<summary><b><code>Strata rejected the proxy's API key (HTTP 401)</code></b></summary>

The proxy sends the key from the model's run config, and its server uses another one: usually a `STRATA_API_KEY` in its environment, or a preset changed since the last wake (`POST /proxy/purge?backend=strata` reads it again). A server started by a `start_cmd` must serve without a key.
</details>

<details>
<summary><b><code>Strata refuses the host name in [strata] url</code></b></summary>

Strata without an API key only answers to its own names and IP addresses. Put the PC's IP address in `[strata] url`, or give the preset a key (`strata launch --preset NAME --api-key KEY --save-preset NAME`; the proxy reads it from there).
</details>

<details>
<summary><b><code>Model ID cannot contain whitespace</code> when saving a Strata model's settings</b></summary>

Open WebUI doesn't accept spaces in model ids, so a preset called `Big 128K` is listed with the id `Big-128K` (and still shown as `Big 128K`). Older proxy versions listed it with the space: open the model's settings again after updating and saving works. Chats and Shortcuts that use the old name keep working.
</details>

<details>
<summary><b>A Basalt model doesn't appear, or Basalt won't start</b></summary>

The proxy log says why (`Basalt model not usable: …`). The common causes: Basalt's config file is not at `[basalt] config_path` (or its `server.port` differs from `[basalt] url` — the log names both); the server failed to start (its log on the PC: `switchyard-basalt.log`, next to the config); or the binary needs its folder (the default start command `cd`s there first). `could not read the Basalt setup` means the config (or key file) couldn't be read over SSH. Re-read at once with `POST /proxy/purge?backend=basalt`.
</details>

<details>
<summary><b><code>Provider "default" does not support model unloading</code></b></summary>

Set the Strata connection's **Provider** to **llama.cpp** (Connections → gear → Advanced), save and reload the page.
</details>

<details>
<summary><b><code>could not start …: … timed out after 120s</code></b></summary>

A `start_cmd` ran its server in the foreground. A start command must return: use a systemd service, or `nohup <cmd> >/dev/null 2>&1 &` (without the redirect, SSH still waits). Strata presets don't have this problem.
</details>

<details>
<summary><b>The first message times out</b></summary>

Raise Open WebUI's `AIOHTTP_CLIENT_TIMEOUT` (e.g. `1800`): a cold start can take several minutes.
</details>

<details>
<summary><b>No progress text in the chat</b></summary>

Progress needs a streaming chat (Open WebUI's default; check the model's Advanced Params), `[ui] stream_wake_progress = true`, and for Strata the API type **Chat Completions** (the Responses API gets no progress text).
</details>

<details>
<summary><b>Models still listed after uninstalling Ollama, or deleting a preset</b></summary>

Uninstalled Ollama: set `[ollama] enabled = false` and restart the proxy (and remove Open WebUI's Ollama connection). A deleted preset disappears on the next wake or `POST /proxy/purge?backend=strata`. Open WebUI keeps its own copy of the list for a moment: reload the page.
</details>

<details>
<summary><b>The PC doesn't suspend</b></summary>

`/proxy/status?format=text` shows why: something still loaded, the countdown (`Sleeps in …`), "Woken manually: won't auto-sleep", or the last error. Check that `sudo systemctl suspend` runs over SSH without a password.
</details>

<details>
<summary><b><code>Address already in use (os error 98)</code></b></summary>

Another service uses the port (Open WebUI itself often listens on 8080). Check with `sudo ss -tlnp | grep -E ':11434|:8090'` and change `listen` / `[strata] listen`.
</details>

---

## Development

```bash
cargo test                       # unit tests
cargo build && tests/e2e.sh      # end-to-end, against a simulated PC
(cd extension && cargo build)    # the native extension binary (Rust)
```

`tests/mock_pc.py` simulates the PC on localhost: a Wake-on-LAN listener, an SSH port that only opens while it's "awake", Ollama, Strata 0.2 (profiles, `/health`, `/v1/load`, `/v1/unload`, `503`s, aliases, an image model, per-profile keys) and Basalt (a router with keyed `/v1/models`, `/v1/load|unload`, `/metrics`). `tests/fakebin/` holds a fake `strata` Terminal (`runtime`, `launch --list-presets`, `profile list`, with run configs the test writes) and fake `systemctl`, `journalctl` and `ss`.

`tests/e2e.sh` (about 380 checks) walks through waking, chatting, switching backends and Strata presets, loading, ejecting and suspending; external sleeps and wakes, network blips and clients leaving mid-wake; progress in every situation; failing starts, wrong keys, unreachable addresses, Strata's host check and `503`s; Ollama context sizes, embeddings and downloads; Open WebUI's parameters on both backends; aliases and model details; presets found on the PC with their keys (also after a proxy restart or a switch by hand); the model cache; answers cut off or let finish on a switch; backends stopped behind the proxy's back; the API keys on every port; and refused old config options.

```
src/
  main.rs        listeners and shutdown
  config.rs      the TOML config
  controller.rs  state, wake, start/stop/switch, load, idle and eject suspend, the Strata and Basalt setups
  api.rs         Ollama API, Ollama's /v1, the /proxy/* control API
  strata.rs      the Strata port: OpenAI passthrough and llama.cpp-style model API
  basalt.rs      the Basalt port: OpenAI passthrough and llama.cpp-style model API
  wol.rs         magic packets
  remote.rs      commands over SSH
contrib/         sudoers example
extension/       Tinycast native extension (.tcext): src/ (Rust), built into the switchyard.tcext bundle
```

### Continuous deployment

Pushes to `main` build, test, publish and deploy automatically
(`.forgejo/workflows/deploy.yml`). The GitHub mirror has Actions disabled, so
the pipeline runs on Forgejo, entirely on the server:

- `test` lane (`rust:1-bookworm`): `cargo build --release` and `cargo test`, with
  `/mnt/vm-data/ci/cache/switchyard-cargo` kept between runs.
- `extension` lane (also `rust:1-bookworm`): builds and tests the extension.
  On a `v*` tag it also uploads `switchyard-extension-<tag>.zip` to a
  Forgejo release.
- `image` lane (`docker:29`, host docker socket): builds the image once and
  tags it `:<commit>`, `:latest` and, on a tag, `:<tag>`
  (`git.ostapstad.com/ostapstad/switchyard`).
- `publish` lane: pushes those tags to the Forgejo registry. It is skipped
  with a warning until `REGISTRY_USER`/`REGISTRY_TOKEN` are set (a Forgejo
  user and a token with `read:package` + `write:package`), and its failure
  does not block the deploy.
- `deploy` lane (`docker:29`, host docker socket): fetches the pushed commit
  into `/home/ostapstad/docker/switchyard`, runs the image built for
  `:<commit>` and recreates the container, then waits for it to report
  healthy. A deploy that doesn't become healthy within three minutes is
  rolled back to the image that was running before.

Images are also pullable outside this server once the registry credentials are
set: `docker pull git.ostapstad.com/ostapstad/switchyard:latest`. Release tags
are cut with `git tag vX.Y.Z && git push forgejo vX.Y.Z`. The release is created
on Forgejo; add a `GH_MIRROR_TOKEN` secret (a GitHub token with `repo`
scope — the name avoids Forgejo's reserved `GITHUB_` prefix) to mirror it,
zip included, to the public GitHub mirror as well.

`config.toml` and `ssh/` are gitignored, so they sit next to the checkout and
survive every deploy. A one-time runner registration on the server (`forgejo-runner`
with labels `ci` and `deploy`, `valid_volumes` allowing the socket, the checkout
and the cargo cache) is the only prerequisite. The e2e suite stays manual.

Contributions are welcome; please run both test suites first.

---

## Limitations

- **One GPU, one model at a time.** With `exclusive_backends`, a switch to the other backend (or another Strata preset) interrupts its running answers unless `finish_answers_before_switch` is on. Every Strata model serves on the same port; Basalt's router swaps its own models (its other models wait in queue).
- **The wake happens on the first message,** not when you pick a model; Open WebUI doesn't tell backends about the selection.
- **Strata models are installed on the PC** (`strata launch`), not downloaded from Open WebUI; a preset's context size is set there.
- **The Responses API gets no progress text** on the Strata connection; use Chat Completions.
- **The Ollama port is open unless you set `[ollama] client_api_key`,** like Ollama itself. Set it before putting the port on the internet ([Remote access](#remote-access-with-caddy)).
- **The PC side assumes Linux with systemd.**

---

## License

[MIT](LICENSE). Not affiliated with Open WebUI, Ollama, Strata, Basalt or Qwen.
