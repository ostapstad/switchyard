// The proxy's control API (/proxy/*), shared by every command.
import { Cache, getPreferenceValues } from "@raycast/api";

export interface Prefs {
  proxyUrl: string;
  apiKey: string;
  pcSsh?: string;
  strataCli?: string;
  /** The app picked for the full monitor (unset: Ghostty when installed, else Terminal). */
  terminal?: { name: string; path: string; bundleId?: string | null };
}

export function prefs(): Prefs {
  const p = getPreferenceValues<Prefs>();
  return { ...p, proxyUrl: (p.proxyUrl || "").trim().replace(/\/+$/, ""), apiKey: (p.apiKey || "").trim() };
}

export interface Status {
  /** The PC's name, from the proxy's [pc] name. */
  pc_name?: string;
  host_up: boolean;
  phase: string;
  woken_by_proxy: boolean;
  inflight: number;
  ollama_up: boolean;
  ollama_loaded: string[];
  strata_up: boolean;
  strata_running: string | null;
  strata_loaded: string | null;
  strata_loading: boolean;
  strata_loading_model: string | null;
  strata_ready: boolean;
  strata_keep_alive: string | null;
  basalt_up?: boolean;
  basalt_loaded?: string[];
  basalt_loading?: boolean;
  basalt_loading_model?: string | null;
  basalt_ready?: boolean;
  ready_models: string[];
  idle_for_secs: number | null;
  suspend_in_secs: number | null;
  eject_suspend_in_secs: number | null;
  /** Keep-awake is on: the sleep countdown is cancelled, the PC won't auto-sleep. Older proxies: absent. */
  keep_awake?: boolean;
  last_error: string | null;
  /** Counts the proxy's errors (a new error can repeat an old one's text). Older proxies: absent. */
  error_count?: number;
  message: string;
}

export interface Models {
  strata: string[];
  basalt: string[];
  ollama: string[];
  all: string[];
  /** Presets shown under another name than their id ("Big 128K" for "Big-128K"). */
  names?: Record<string, string>;
  message: string;
}

/** A reply from the proxy: its own message, and whether it did what was asked. */
export interface Reply {
  ok: boolean;
  message: string;
  body: Record<string, unknown>;
}

export class ProxyError extends Error {}

async function call(method: "GET" | "POST", path: string, query: Record<string, string | undefined> = {}): Promise<Reply> {
  const { proxyUrl, apiKey } = prefs();
  if (!/^https?:\/\//.test(proxyUrl)) {
    throw new ProxyError("Set the proxy URL in the extension's settings (http://<server>:11434).");
  }
  const qs = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) if (v !== undefined && v !== "") qs.set(k, v);
  const url = `${proxyUrl}${path}${qs.toString() ? `?${qs}` : ""}`;
  let res: Response;
  try {
    // Reads are quick. Some writes legitimately take minutes: /proxy/purge
    // rereads the Strata setup over SSH, and /proxy/eject unloads Ollama models
    // one by one. Don't call those a connection failure while they run.
    res = await fetch(url, {
      method,
      headers: { Authorization: `Bearer ${apiKey}` },
      signal: AbortSignal.timeout(method === "POST" ? 120_000 : 10_000),
    });
  } catch (e) {
    throw new ProxyError(`Can't reach the proxy at ${proxyUrl}: ${e instanceof Error ? e.message : String(e)}`);
  }
  const text = await res.text();
  let body: Record<string, unknown> = {};
  try {
    body = JSON.parse(text);
  } catch {
    body = {};
  }
  if (res.status === 401) throw new ProxyError("🔒 The proxy refused the API key: check it in the extension's settings.");
  const message = typeof body.message === "string" ? body.message : text.trim() || `HTTP ${res.status}`;
  return { ok: res.ok, message, body };
}

const cache = new Cache();

export async function getStatus(): Promise<Status> {
  const r = await call("GET", "/proxy/status");
  if (!r.ok) throw new ProxyError(r.message);
  const s = r.body as unknown as Status;
  if (s.pc_name) cache.set("pcName", s.pc_name);
  return s;
}

/** The PC's name (the proxy's [pc] name), remembered from the last status for when the proxy can't be asked. */
export function hostName(s?: Status): string {
  return s?.pc_name || cache.get("pcName") || "AI PC";
}

export async function getModels(): Promise<Models> {
  const r = await call("GET", "/proxy/models");
  if (!r.ok) throw new ProxyError(r.message);
  const b = r.body as unknown as Models;
  return { strata: b.strata ?? [], basalt: b.basalt ?? [], ollama: b.ollama ?? [], all: b.all ?? [], names: b.names ?? {}, message: r.message };
}

/** Wake the PC; with a model (or backend) also start and load it. */
export function wake(opts: { model?: string; backend?: "ollama" | "strata" | "basalt" | "none"; numCtx?: string }): Promise<Reply> {
  return call("POST", "/proxy/wake", { model: opts.model, backend: opts.backend, num_ctx: opts.numCtx });
}

/** Eject a backend's model (Strata/Basalt: the loaded one(s); Ollama: all of them without `model`). */
export function eject(backend: "strata" | "basalt" | "ollama", model?: string): Promise<Reply> {
  return call("POST", "/proxy/eject", { backend, model });
}

/** Eject everything loaded on both backends; the PC then sleeps after the grace period. */
export async function ejectAll(s?: Status): Promise<Reply> {
  const st = s ?? (await getStatus());
  const parts: Reply[] = [];
  // Name what we asked to eject from the status we started with; a reply's own
  // text can be "nothing ejected" when the status was stale, which must not be
  // folded into an "… ejected." message.
  const names: string[] = [];
  if (st.strata_loaded) {
    const r = await eject("strata");
    parts.push(r);
    if (r.ok) names.push(st.strata_loaded);
  }
  if (st.basalt_loaded && st.basalt_loaded.length) {
    const r = await eject("basalt");
    parts.push(r);
    if (r.ok) names.push(...st.basalt_loaded);
  }
  if (st.ollama_loaded.length) {
    const r = await eject("ollama");
    parts.push(r);
    if (r.ok) names.push(...st.ollama_loaded);
  }
  if (!parts.length) return { ok: true, message: "Nothing is loaded.", body: {} };
  const ok = parts.every((p) => p.ok);
  if (!names.length) {
    // Every request came back "not loaded" (the status was out of date).
    const failure = parts.find((p) => !p.ok);
    return { ok, message: failure ? failure.message : "Nothing was loaded.", body: {} };
  }
  // The last reply says when the PC sleeps; the names say what was ejected.
  const last = parts[parts.length - 1].message;
  const tail = last.includes(" ejected.") ? last.slice(last.indexOf(" ejected.") + " ejected.".length) : "";
  return { ok, message: `⏏️ ${names.join(", ")} ejected.${tail}`, body: {} };
}

export function sleep(): Promise<Reply> {
  return call("POST", "/proxy/sleep");
}

/** Cancel the sleep countdown (the PC stays awake until you sleep it); `on=false` resumes the countdown. */
export function keepAwake(on = true): Promise<Reply> {
  return call("POST", "/proxy/keep-awake", { on: String(on) });
}

export function purge(): Promise<Reply> {
  return call("POST", "/proxy/purge");
}

/** The model's line for a list or menu: its preset name where it has one. */
export function title(models: Models | undefined, id: string): string {
  return models?.names?.[id] ?? id;
}

export type ModelState = "ready" | "loading" | "running" | "idle";

/** What a model is doing right now, from the status. */
export function modelState(s: Status | undefined, id: string, backend: "strata" | "basalt" | "ollama"): ModelState {
  if (!s) return "idle";
  if (s.ready_models.includes(id)) return "ready";
  if (backend === "strata") {
    if (s.strata_loading_model === id || (s.strata_loading && s.strata_running === id)) return "loading";
    if (s.strata_running === id) return "running";
  } else if (backend === "basalt") {
    if (s.basalt_loading_model === id) return "loading";
  } else if (s.ollama_loaded.includes(id)) {
    return "ready";
  }
  return "idle";
}

/** Basalt's /metrics, via the proxy (older proxies: absent). Metrics fields are Basalt's own. */
export async function getBasaltMetrics(): Promise<Record<string, unknown>> {
  const r = await call("GET", "/proxy/basalt-metrics");
  if (!r.ok) throw new ProxyError(r.message);
  const m = r.body.metrics;
  return m && typeof m === "object" ? (m as Record<string, unknown>) : r.body;
}

export function humanSecs(s: number): string {
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.ceil(s / 60)} min`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
}

/** A one-line summary for the menu bar title and HUDs. */
export function headline(s: Status): string {
  if (!s.host_up) return s.phase === "waking" ? "Waking…" : s.phase === "suspending" ? "Going to sleep…" : "Asleep";
  if (s.strata_loading_model) return `Loading ${s.strata_loading_model}`;
  if (s.phase && s.phase !== "idle") return cap(s.phase);
  if (s.strata_loaded) return s.strata_loaded;
  if (s.basalt_loaded && s.basalt_loaded.length) return s.basalt_loaded.join(", ");
  if (s.ollama_loaded.length) return s.ollama_loaded.join(", ");
  return "Awake";
}

function cap(t: string): string {
  return t.charAt(0).toUpperCase() + t.slice(1);
}

/** Identifies the proxy's latest error, so a new one is told from an old one. */
export function errorMark(s: Status): string {
  return `${s.error_count ?? ""}|${s.last_error ?? ""}`;
}

/** Wait until the model answers right away; reports every 2 s. Rejects with the proxy's error if its start fails. */
export async function waitReady(
  id: string,
  onTick: (secs: number, s: Status) => void,
  /** errorMark() from before the preheat: an older error isn't this start's. */
  before: string,
  limitSecs = 900,
): Promise<void> {
  const start = Date.now();
  for (;;) {
    const s = await getStatus();
    if (s.ready_models.includes(id)) return;
    if (s.last_error && errorMark(s) !== before) throw new ProxyError(s.last_error);
    const secs = Math.round((Date.now() - start) / 1000);
    if (secs >= limitSecs) throw new ProxyError(`${id} isn't ready after ${humanSecs(limitSecs)}.`);
    onTick(secs, s);
    await new Promise((r) => setTimeout(r, 2000));
  }
}
