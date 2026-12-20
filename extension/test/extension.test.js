// Runs the built extension (extension/dist) against the simulated PC + proxy.
const Module = require("module");
const path = require("path");
const fs = require("fs");
const cp = require("child_process");

// Run with tests/extension.sh, which starts the simulated PC and a proxy first.
const HERE = __dirname;
const DIST = path.join(HERE, "..", "dist");
const map = {
  "@raycast/api": path.join(HERE, "raycast-shim.js"),
  react: require.resolve("react", { paths: [HERE] }),
  "react/jsx-runtime": require.resolve("react/jsx-runtime", { paths: [HERE] }),
};
const orig = Module._resolveFilename;
Module._resolveFilename = function (req, ...rest) {
  return map[req] ?? orig.call(this, req, ...rest);
};

// ssh to the "PC": what `strata monitor --once` would print
let sshCalls = [];
let sshMode = "ok";
const realExecFile = cp.execFile;
let execs = [];
let osaFails = false;
cp.execFile = (file, args, opts, cb) => {
  if (file === "/usr/bin/osascript" || file === "/usr/bin/open") {
    execs.push([file, ...args]);
    const fail = file === "/usr/bin/osascript" && osaFails;
    return setTimeout(() => cb(fail ? new Error("exit 1") : null, "", fail ? "execution error: Not authorized to send Apple events to Ghostty. (-1743)" : ""), 10);
  }
  if (file !== "/usr/bin/ssh") return realExecFile(file, args, opts, cb);
  sshCalls.push(args);
  setTimeout(() => {
    if (sshMode === "ok") cb(null, "\x1b[1mStrata\x1b[0m  qwen3.8-flash-next  ready\n tok/s 41.2  ctx 2048/65536\n", "");
    else cb(Object.assign(new Error("exit 255"), { code: 255 }), "", "ssh: connect to host pc port 22: Connection refused\n");
  }, 50);
};

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const cerr = console.error;
console.error = (...a) => { if (!/not wrapped in act|react-test-renderer is deprecated/.test(String(a[0]))) cerr(...a); };
const React = require("react");
const TR = require("react-test-renderer");
const api = require("@raycast/api");
const log = api.__log;

const P = "http://127.0.0.1:18434";
const KEY = "e2e-test-key-0123456789abcdef";
const goodPrefs = { proxyUrl: P + "/", apiKey: KEY, pcSsh: "me@pc", strataCli: "~/.local/bin/strata", terminal: undefined };
const appOf = (name, bundleId) => ({ name, path: `/Applications/${name}.app`, bundleId });
api.__setPrefs(goodPrefs);

let pass = 0;
function check(desc, ok, extra) {
  if (!ok) {
    console.log(`  ✘ ${desc}`, extra !== undefined ? JSON.stringify(extra).slice(0, 600) : "");
    process.exitCode = 1;
  } else {
    console.log(`  ✔ ${desc}`);
    pass++;
  }
}
const sleepMs = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitFor(fn, ms = 15000) {
  const end = Date.now() + ms;
  for (;;) {
    try {
      const v = await fn();
      if (v) return v;
    } catch {}
    if (Date.now() > end) return false;
    await sleepMs(200);
  }
}
async function status() {
  return (await fetch(P + "/proxy/status", { headers: { Authorization: "Bearer " + KEY } })).json();
}

function load(cmd) {
  const f = path.join(DIST, cmd + ".js");
  delete require.cache[f];
  return require(f).default;
}
async function runNoView(cmd, props = {}) {
  const n = log.huds.length;
  await load(cmd)(props);
  return log.huds.slice(n).join(" | ");
}
async function render(cmd) {
  const C = load(cmd);
  let r;
  await TR.act(async () => {
    r = TR.create(React.createElement(C, { arguments: {}, launchType: "userInitiated" }));
  });
  return r;
}
const all = (r, type) => r.root.findAll((n) => n.type === "x-" + type);
function action(r, title) {
  const a = r.root.findAll((n) => typeof n.type === "string" && n.type.startsWith("x-") && n.props.title === title && (n.props.onAction || n.props.target));
  return a[0];
}
async function press(r, title) {
  const a = action(r, title);
  if (!a) throw new Error(`no action "${title}"`);
  const n = log.toasts.length;
  await TR.act(async () => {
    await a.props.onAction();
  });
  return log.toasts.slice(n);
}
async function settle(r, cond, ms = 15000) {
  return waitFor(async () => {
    await TR.act(async () => {
      await sleepMs(100);
    });
    return cond();
  }, ms);
}
const toastText = (ts) => ts.map((t) => t.history.join(" > ") + (t.message ? ` [${t.message}]` : "")).join(" | ");

(async () => {
  console.log("no-view commands");
  let h = await runNoView("wake");
  check("Wake AI PC: the proxy's reply as HUD", /Waking AI PC|already awake/.test(h), h);
  check("  the PC wakes", await waitFor(async () => (await status()).host_up));
  h = await runNoView("preheat-strata");
  check("Preheat Strata", /Strata/.test(h) && !h.startsWith("❌"), h);
  check("  Strata gets ready", await waitFor(async () => (await status()).strata_ready, 30000));
  h = await runNoView("preheat-basalt");
  check("Preheat Basalt", /Basalt/.test(h) && !h.startsWith("❌"), h);
  check("  Basalt gets ready", await waitFor(async () => (await status()).basalt_ready === true, 30000));
  h = await runNoView("preheat-named", { arguments: { model: "qwen3.8-flash-next-coder:latest", context: "64k" } });
  check("Preheat by name: Ollama with 64k context", /Ollama with qwen3.8-flash-next-coder:latest \(context 65536\)/.test(h), h);
  check("  it gets loaded", await waitFor(async () => (await status()).ready_models.includes("qwen3.8-flash-next-coder:latest"), 30000));
  h = await runNoView("preheat-named", { arguments: { model: "   ", context: "" } });
  check("Preheat by name: a blank name is refused, nothing preheated", /Type a model name/.test(h), h);
  h = await runNoView("preheat-named", { arguments: { model: "qwen3.8-flash-next-coder:latest", context: "lots" } });
  check("  a context that isn't a number is refused", /Context: a number of tokens/.test(h), h);
  h = await runNoView("preheat-named", { arguments: { model: "qwen3.8-flash-next-coder:latest", context: "1.5k" } });
  check("  1.5k is 1536 tokens", /context 1536/.test(h), h);
  h = await runNoView("preheat-named", { arguments: { model: "nope", context: "" } });
  check("Preheat by name: an unknown model is refused", h.startsWith("❌") && /Unknown/.test(h), h);
  h = await runNoView("refresh");
  check("Refresh Model Lists", /orgot|refresh|purge|cleared|read again/i.test(h) && !h.startsWith("❌"), h);

  console.log("Preheat Model (list)");
  let r = await render("models");
  check("lists models", await settle(r, () => all(r, "List.Item").length >= 5), all(r, "List.Item").map((i) => i.props.title));
  const sections = all(r, "List.Section").map((s) => s.props.title);
  check("  in Strata and Ollama sections", sections.includes("Strata") && sections.includes("Ollama"), sections);
  const ollamaItem = () => all(r, "List.Item").find((i) => i.props.title === "qwen3.8-flash-next-coder:latest");
  check("  the loaded Ollama model is tagged Loaded", await settle(r, () => ollamaItem()?.props.accessories?.[0]?.tag?.value === "Loaded"), ollamaItem()?.props.accessories);
  check("  Ollama has 'Preheat with Context'", !!ollamaItem() && ollamaItem().findAll((n) => n.type === "x-ActionPanel.Submenu" && n.props.title === "Preheat with Context").length === 1);
  let ts = await (async () => {
    const a = ollamaItem().findAll((n) => n.type === "x-Action" && n.props.title === "Eject")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("Eject an Ollama model from the list", /success: ⏏️ qwen3.8-flash-next-coder:latest ejected/.test(toastText(ts)), toastText(ts));
  check("  no longer tagged Loaded", await settle(r, () => !ollamaItem()?.props.accessories?.length, 8000), ollamaItem()?.props.accessories);
  const bItem = () => all(r, "List.Item").find((i) => i.props.title === "qwen4");
  check("  the Basalt model is listed", !!bItem(), all(r, "List.Item").map((i) => i.props.title));
  ts = await (async () => {
    const a = bItem().findAll((n) => n.type === "x-Action" && n.props.title === "Preheat")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("Preheat Basalt from the list", /success/.test(toastText(ts)), toastText(ts));
  check("  Basalt loaded", await waitFor(async () => ((await status()).basalt_loaded || []).includes("qwen4"), 30000));
  check("  tagged Loaded", await settle(r, () => bItem()?.props.accessories?.[0]?.tag?.value === "Loaded", 8000), bItem()?.props.accessories);
  ts = await (async () => {
    const a = bItem().findAll((n) => n.type === "x-Action" && n.props.title === "Eject")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("Eject Basalt from the list", /success/.test(toastText(ts)), toastText(ts));
  const sItem = () => all(r, "List.Item").find((i) => i.props.title === "qwen3.8-flash-next-coder");
  ts = await (async () => {
    const a = sItem().findAll((n) => n.props.title === "Preheat and Wait Until Ready")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("Preheat and Wait: counts, then ready", /Preheating .*> .*success: qwen3.8-flash-next-coder is ready/.test(toastText(ts)), toastText(ts));
  check("  the list shows it Loaded", await settle(r, () => sItem()?.props.accessories?.[0]?.tag?.value === "Loaded", 8000), sItem()?.props.accessories);
  ts = await (async () => {
    const a = sItem().findAll((n) => n.props.title === "Eject")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("Eject from the list", /success/.test(toastText(ts)), toastText(ts));
  ts = await (async () => {
    const a = all(r, "List.Item").find((i) => i.props.title === "qwen-failing").findAll((n) => n.props.title === "Preheat and Wait Until Ready")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("Preheat and Wait: a failing start says why", /failure: qwen-failing didn't start/.test(toastText(ts)) && /out of memory|failed/.test(ts[0]?.message ?? ""), toastText(ts));
  const t0 = Date.now();
  ts = await (async () => {
    const a = all(r, "List.Item").find((i) => i.props.title === "qwen-failing").findAll((n) => n.props.title === "Preheat and Wait Until Ready")[0];
    const n = log.toasts.length;
    await TR.act(async () => { await a.props.onAction(); });
    return log.toasts.slice(n);
  })();
  check("  the same failure again is caught too, at once", /failure: qwen-failing didn't start/.test(toastText(ts)) && Date.now() - t0 < 60_000, [toastText(ts), Date.now() - t0]);
  await TR.act(async () => r.root.findByType("x-List").props.searchBarAccessory.props.onChange("ollama"));
  check("dropdown filters to Ollama", await settle(r, () => all(r, "List.Section").map((s) => s.props.title).join() === "Ollama"));
  r.unmount();

  console.log("AI PC Status");
  r = await render("status");
  check("shows the status", await settle(r, () => /AI PC is awake/.test(r.root.findByType("x-Detail").props.markdown)), r.root.findByType("x-Detail").props.markdown);
  const labels = () => all(r, "Detail.Metadata.Label").map((l) => `${l.props.title}=${l.props.text}`);
  check("  metadata: Strata, Basalt, Ollama, ready models", labels().some((l) => l.startsWith("Strata=")) && labels().some((l) => l.startsWith("Basalt=")) && labels().some((l) => l.startsWith("Ollama=")), labels());
  check("  last error shown once", (r.root.findByType("x-Detail").props.markdown.match(/Last error/g) || []).length === 1, r.root.findByType("x-Detail").props.markdown);
  check("  Strata Monitor pushes the monitor", !!action(r, "Strata Monitor")?.props.target);
  ts = await press(r, "Sleep AI PC");
  check("Sleep asks first, then sleeps", log.alerts.includes("Put AI PC to sleep?") && /success/.test(toastText(ts)), toastText(ts));
  check("  the PC sleeps", await waitFor(async () => !(await status()).host_up, 30000));
  check("  the view follows", await settle(r, () => /asleep/.test(r.root.findByType("x-Detail").props.markdown), 8000));
  check("  and offers Wake", await settle(r, () => !!action(r, "Wake AI PC"), 5000));
  r.unmount();

  console.log("Strata Monitor");
  r = await render("monitor");
  check("asleep: says so", await settle(r, () => /asleep/.test(r.root.findByType("x-Detail").props.markdown)), r.root.findByType("x-Detail").props.markdown);
  check("  no SSH while asleep", sshCalls.length === 0);
  ts = await press(r, "Wake AI PC");
  check("Wake from the monitor", /success/.test(toastText(ts)), toastText(ts));
  check("  awake, Strata not running: says so", await settle(r, () => /Strata isn't running/.test(r.root.findByType("x-Detail").props.markdown), 20000), r.root.findByType("x-Detail").props.markdown);
  check("  and runs no SSH for it", sshCalls.length === 0, sshCalls.length);
  ts = await press(r, "Preheat Strata");
  check("Preheat Strata from the monitor", /success/.test(toastText(ts)), toastText(ts));
  check("  shows the monitor screen once awake", await settle(r, () => /tok\/s 41\.2/.test(r.root.findByType("x-Detail").props.markdown), 20000), r.root.findByType("x-Detail").props.markdown);
  check("  colour codes stripped", !/\x1b/.test(r.root.findByType("x-Detail").props.markdown));
  const a0 = sshCalls[0] || [];
  check("  ssh: batch mode, a new host accepted, no shared connection, the strata command", a0.includes("BatchMode=yes") && a0.includes("StrictHostKeyChecking=accept-new") && !a0.some((x) => /Control/.test(x)) && a0.includes("me@pc") && a0[a0.length - 1] === "~/'.local/bin/strata' monitor --once --color never", a0);
  const n0 = sshCalls.length;
  check("  refreshes", await settle(r, () => sshCalls.length > n0, 8000));
  sshMode = "fail";
  check("  an SSH failure is shown", await settle(r, () => /Connection refused/.test(r.root.findByType("x-Detail").props.markdown), 8000), r.root.findByType("x-Detail").props.markdown);
  sshMode = "ok";
  api.__setApps(["com.apple.Terminal"]);
  ts = await press(r, "Open Full Monitor in Terminal");
  const [file, app] = log.opened[log.opened.length - 1] || [];
  check("Open in Terminal (none picked, no Ghostty): a .command file for Terminal", /\.command$/.test(file) && app === "com.apple.Terminal" && /opened in Terminal/.test(toastText(ts)), [log.opened, toastText(ts)]);
  const script = file && fs.existsSync(file) ? fs.readFileSync(file, "utf8") : "";
  check("  ssh -t into the monitor, no key in it, removes itself", script.includes(`ssh -t 'me@pc' '~/'\\''.local/bin/strata'\\'' monitor'`) && !script.includes(KEY) && script.includes('rm -f "$0"'), script);
  check("  executable by its owner only", file && (fs.statSync(file).mode & 0o777) === 0o700);
  r.unmount();

  console.log("Menu bar");
  // This section needs the PC awake with a model loaded. The idle timers in
  // tests/e2e.toml (Strata unloads after 4s unused, the PC suspends 12s after
  // that) can put the PC back to sleep between sections under load, so
  // establish the state here instead of inheriting it.
  let mst = await status();
  if (!mst.host_up) {
    h = await runNoView("wake");
    check("  the section wakes the PC", await waitFor(async () => (await status()).host_up, 30000), h);
  }
  const strataReady = async () => {
    const s = await status();
    return s.strata_loaded && s.strata_ready;
  };
  if (!(await strataReady())) {
    h = await runNoView("preheat-strata");
    check("  Strata is loaded for the menu", await waitFor(strataReady, 30000), h);
  }
  r = await render("menu-bar");
  check("renders with the status", await settle(r, () => r.root.findByType("x-MenuBarExtra").props.isLoading === false), r.root.findByType("x-MenuBarExtra").props);
  const mb = r.root.findByType("x-MenuBarExtra").props;
  check("  title: what's loaded", typeof mb.title === "string" && mb.title.length > 0, mb.title);
  check("  icon: Open WebUI's logo, light and dark", mb.icon?.source?.light === "menubar.png" && mb.icon?.source?.dark === "menubar-dark.png", mb.icon);
  check("  the menu is titled Switchyard", all(r, "MenuBarExtra.Section").some((x) => x.props.title === "Switchyard"));
  for (const f of ["menubar.png", "menubar-dark.png"]) check(`  ${f} is in dist/assets`, fs.existsSync(path.join(DIST, "assets", f)));
  const items = all(r, "MenuBarExtra.Item").map((i) => i.props.title);
  check("  status lines", items.some((t) => /AI PC is awake/.test(t)), items);
  check("  an error at most once, no log lines", items.filter((t) => /Last error/.test(t)).length <= 1 && !items.some((t) => t.startsWith("│")), items);
  check("  Preheat submenu with models", items.some((t) => /qwen3\.8-flash-next-coder$/.test(t)) && items.some((t) => /qwen3\.8-flash-next-coder:latest/.test(t)), items);
  check("  and the Basalt model", items.some((t) => /qwen4$/.test(t)), items);
  check("  the loaded model is marked", items.some((t) => t.startsWith("● ")), items);
  check("  actions", ["Eject All Models", "Sleep AI PC", "Status…", "Strata Monitor…", "Basalt Monitor…", "Strata Monitor in Terminal", "Refresh Model Lists", "Preheat Strata", "Preheat Basalt"].every((t) => items.includes(t)), items);
  // The countdown cancel/resume button: hidden while a model is loaded, on while keep-awake is on.
  check("  no countdown item while a model is loaded", !items.some((t) => /sleep countdown/.test(t)), items);
  await fetch(P + "/proxy/keep-awake", { method: "POST", headers: { Authorization: "Bearer " + KEY } });
  r.unmount();
  r = await render("menu-bar");
  check("  keep-awake shows the resume item", await settle(r, () => all(r, "MenuBarExtra.Item").some((i) => i.props.title === "Resume sleep countdown")));
  const hk = log.huds.length;
  const resume = all(r, "MenuBarExtra.Item").find((i) => i.props.title === "Resume sleep countdown");
  if (resume) await TR.act(async () => { await resume.props.onAction(); });
  check("  resuming shows a HUD", !!resume && log.huds.length > hk && !log.huds[hk].startsWith("❌"), log.huds.slice(hk));
  check("  and the proxy agrees", (await status()).keep_awake !== true);
  const hn = log.huds.length;
  const ejectAllItem = all(r, "MenuBarExtra.Item").find((i) => i.props.title === "Eject All Models");
  if (ejectAllItem) await TR.act(async () => { await ejectAllItem.props.onAction(); });
  check("  Eject from the menu: HUD", !!ejectAllItem && log.huds.length > hn && !log.huds[hn].startsWith("❌"), log.huds.slice(hn));
  await TR.act(async () => { await all(r, "MenuBarExtra.Item").find((i) => i.props.title === "Status…").props.onAction(); });
  check("  Status… opens the status command", log.launched.includes("status"));
  r.unmount();

  console.log("Basalt Monitor");
  if (!((await status()).basalt_loaded || []).includes("qwen4")) {
    h = await runNoView("preheat-basalt");
    check("  Basalt loaded for the monitor", await waitFor(async () => ((await status()).basalt_loaded || []).includes("qwen4"), 30000), h);
  }
  r = await render("basalt-monitor");
  check("shows Basalt metrics through the proxy", await settle(r, () => /41\.2/.test(r.root.findByType("x-Detail").props.markdown), 20000), r.root.findByType("x-Detail").props.markdown);
  check("  loaded model named", /qwen4/.test(r.root.findByType("x-Detail").props.markdown), r.root.findByType("x-Detail").props.markdown);
  r.unmount();

  console.log("Strata Monitor in Terminal (no-view)");
  api.__setApps(["com.apple.Terminal", "com.mitchellh.ghostty"]);
  api.__setPrefs({ ...goodPrefs, terminal: undefined });
  let on = log.opened.length;
  execs = [];
  h = await runNoView("monitor-terminal");
  const osa = execs.find((e) => e[0] === "/usr/bin/osascript") || [];
  check("none picked, Ghostty installed: Ghostty, through AppleScript", /opened in Ghostty/.test(h) && log.opened.length === on && /tell application "Ghostty"/.test(osa[2] || ""), [h, execs]);
  check("  a new window, the script typed and entered", /new window with configuration cfg/.test(osa[2]) && /input text \(item 1 of argv\)/.test(osa[2]) && /send key "enter"/.test(osa[2]) && /^'.*strata-monitor-.*\.command'$/.test(osa[3] || ""), osa);
  const gfile = (osa[3] || "").slice(1, -1);
  check("  the script exists for it to run", fs.existsSync(gfile) && fs.readFileSync(gfile, "utf8").includes("ssh -t 'me@pc'"));
  // picked apps
  const picked = async (name, bundleId) => {
    api.__setPrefs({ ...goodPrefs, terminal: appOf(name, bundleId) });
    execs = [];
    const n = log.opened.length;
    const hud = await runNoView("monitor-terminal");
    return { hud, execs, opened: log.opened.slice(n) };
  };
  let o = await picked("Ghostty", "com.mitchellh.ghostty");
  check("Ghostty picked: AppleScript", /opened in Ghostty/.test(o.hud) && o.execs[0]?.[0] === "/usr/bin/osascript", o);
  osaFails = true;
  o = await picked("Ghostty", "com.mitchellh.ghostty");
  const op = o.execs.find((e) => e[0] === "/usr/bin/open") || [];
  check("  AppleScript refused or old Ghostty: falls back to ghostty -e", /opened in Ghostty/.test(o.hud) && op.slice(1, 6).join(" ") === "-na /Applications/Ghostty.app --args -e " + op[5] && /\.command$/.test(op[5] || ""), o);
  osaFails = false;
  o = await picked("iTerm", "com.googlecode.iterm2");
  check("iTerm2 picked: it opens the script", o.opened[0]?.[1] === "/Applications/iTerm.app" && /\.command$/.test(o.opened[0]?.[0]) && /opened in iTerm/.test(o.hud), o);
  o = await picked("Terminal", "com.apple.Terminal");
  check("Terminal picked, even with Ghostty installed", o.opened[0]?.[1] === "/Applications/Terminal.app" && /opened in Terminal/.test(o.hud), o);
  o = await picked("kitty", "net.kovidgoyal.kitty");
  check("kitty: the script as its program", JSON.stringify(o.execs[0]?.slice(1, 5)) === JSON.stringify(["-na", "/Applications/kitty.app", "--args", o.execs[0]?.[4]]) && /\.command$/.test(o.execs[0]?.[4] || "") && o.execs[0].length === 5, o);
  o = await picked("Alacritty", "org.alacritty");
  check("Alacritty: -e script", o.execs[0]?.[4] === "-e" && /\.command$/.test(o.execs[0]?.[5] || ""), o);
  o = await picked("WezTerm", "com.github.wez.wezterm");
  check("WezTerm: start -- script", o.execs[0]?.slice(4, 6).join(" ") === "start --" && /\.command$/.test(o.execs[0]?.[6] || ""), o);
  o = await picked("Some Terminal", null);
  check("any other app: it opens the script", o.opened[0]?.[1] === "/Applications/Some Terminal.app" && /opened in Some Terminal/.test(o.hud), o);
  osaFails = true;
  api.__setApps(["com.apple.Terminal"]);
  osaFails = false;
  api.__setPrefs({ ...goodPrefs, pcSsh: "" });
  h = await runNoView("monitor-terminal");
  check("  no SSH login set: says where to set it", /SSH Login on the Host/.test(h), h);

  console.log("Eject All Models (no-view)");
  h = await runNoView("eject");
  check("ejects whatever is loaded, or says nothing is", /ejected|Nothing is loaded/.test(h) && !h.startsWith("❌"), h);

  console.log("Stale data");
  api.__setPrefs(goodPrefs);
  r = await render("status");
  await settle(r, () => /AI PC is/.test(r.root.findByType("x-Detail").props.markdown));
  api.__setPrefs({ ...goodPrefs, proxyUrl: "http://127.0.0.1:9" });
  check("status: the last status is marked as old when the proxy stops answering", await settle(r, () => /showing the last status/.test(r.root.findByType("x-Detail").props.markdown), 10000), r.root.findByType("x-Detail").props.markdown);
  r.unmount();
  api.__setPrefs(goodPrefs);
  r = await render("models");
  await settle(r, () => all(r, "List.Item").length >= 5);
  api.__setPrefs({ ...goodPrefs, proxyUrl: "http://127.0.0.1:9" });
  check("list: says so above the last list", await settle(r, () => all(r, "List.Section").some((x) => /Can't read the proxy right now/.test(x.props.title)), 10000));
  r.unmount();
  api.__setPrefs(goodPrefs);

  console.log("Errors");
  api.__setPrefs({ ...goodPrefs, apiKey: "wrong" });
  h = await runNoView("wake");
  check("a wrong key", /refused the API key/.test(h), h);
  api.__setPrefs({ ...goodPrefs, proxyUrl: "http://127.0.0.1:9" });
  h = await runNoView("wake");
  check("an unreachable proxy", /Can't reach the proxy at http:\/\/127\.0\.0\.1:9/.test(h), h);
  api.__setPrefs({ ...goodPrefs, proxyUrl: "" });
  h = await runNoView("sleep");
  check("no URL set", /Set the proxy URL/.test(h), h);
  api.__setPrefs({ ...goodPrefs, apiKey: "wrong" });
  r = await render("models");
  check("the list shows the error with a way to settings", await settle(r, () => all(r, "List.EmptyView").some((e) => /refused the API key/.test(e.props.description ?? ""))));
  r.unmount();
  api.__setPrefs(goodPrefs);

  console.log("Sleep (no-view)");
  h = await runNoView("sleep");
  check("Sleep AI PC", !h.startsWith("❌"), h);

  console.log(process.exitCode ? "FAILED" : `All ${pass} checks passed.`);
  process.exit(process.exitCode ?? 0);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
