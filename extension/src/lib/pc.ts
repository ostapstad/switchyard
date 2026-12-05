// Strata's monitor on the host, over SSH.
import { execFile } from "node:child_process";
import { chmodSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getApplications, open } from "@raycast/api";
import { prefs, ProxyError, Reply } from "./api";

/** Single-quote a word for sh. */
export function shq(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

export function sshTarget(): string {
  const t = (prefs().pcSsh || "").trim();
  if (!t) throw new ProxyError("Set “SSH Login on the Host” in the extension's settings (e.g. you@192.168.1.50).");
  return t;
}

/** The strata command, `~/` left unquoted so the PC's shell expands it. */
function strataCmd(): string {
  const cli = (prefs().strataCli || "~/.local/bin/strata").trim();
  return cli.startsWith("~/") ? `~/${shq(cli.slice(2))}` : shq(cli);
}

/** One snapshot of `strata monitor` (its Overview, 80 columns, no colour). */
export function monitorSnapshot(): Promise<string> {
  const target = sshTarget();
  return new Promise((resolve, reject) => {
    execFile(
      "/usr/bin/ssh",
      [
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=5",
        // a host never connected to before is accepted (BatchMode can't ask); a changed key still isn't
        "-o", "StrictHostKeyChecking=accept-new",
        target, `${strataCmd()} monitor --once --color never`],
      { timeout: 20_000, maxBuffer: 1 << 20 },
      (err, stdout, stderr) => {
        if (err) {
          const why = String(stderr || "").trim().split("\n").slice(-3).join("\n") || err.message;
          reject(new ProxyError(why));
        } else {
          resolve(String(stdout).replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "").trimEnd());
        }
      },
    );
  });
}

interface TerminalApp {
  name: string;
  /** Where to send `open` (an .app path, or a bundle id for the defaults). */
  path: string;
  bundleId?: string | null;
}

const GHOSTTY = "com.mitchellh.ghostty";
const KITTY = "net.kovidgoyal.kitty";
const ALACRITTY = "org.alacritty";
const WEZTERM = "com.github.wez.wezterm";

/** The app picked in the settings; unset: Ghostty when it's installed, else Terminal. */
async function terminalApp(): Promise<TerminalApp> {
  const picked = prefs().terminal;
  if (picked && typeof picked === "object" && picked.path) {
    return { name: picked.name || picked.path.replace(/^.*\//, "").replace(/\.app$/, ""), path: picked.path, bundleId: picked.bundleId };
  }
  const ghostty = (await getApplications()).find((a) => a.bundleId === GHOSTTY);
  return ghostty ? { name: "Ghostty", path: ghostty.path, bundleId: GHOSTTY } : { name: "Terminal", path: "com.apple.Terminal", bundleId: "com.apple.Terminal" };
}

function run(file: string, args: string[]): Promise<void> {
  return new Promise((resolve, reject) =>
    execFile(file, args, { timeout: 30_000 }, (err, _out, stderr) =>
      err ? reject(new Error(String(stderr || "").trim() || err.message)) : resolve(),
    ),
  );
}

/** A new instance of the app, given these arguments. */
function openWithArgs(app: TerminalApp, args: string[]): Promise<void> {
  return run("/usr/bin/open", ["-na", app.path, "--args", ...args]);
}

// Ghostty 1.3+: a new window, then the script typed into its shell
// (the forms of https://ghostty.org/docs/features/applescript).
const GHOSTTY_SCRIPT = `on run argv
  tell application "Ghostty"
    activate
    set cfg to new surface configuration
    set win to new window with configuration cfg
    set term to focused terminal of selected tab of win
    input text (item 1 of argv) to term
    send key "enter" to term
  end tell
end run`;

/** Start `script` in a new window of the terminal app. */
async function launch(app: TerminalApp, script: string): Promise<void> {
  switch (app.bundleId) {
    case GHOSTTY:
      try {
        await run("/usr/bin/osascript", ["-e", GHOSTTY_SCRIPT, shq(script)]);
      } catch {
        // Ghostty before 1.3 (no AppleScript), or Automation not allowed: its -e option
        // (Ghostty may ask once whether to run it).
        await openWithArgs(app, ["-e", script]);
      }
      return;
    case KITTY:
      return openWithArgs(app, [script]);
    case ALACRITTY:
      return openWithArgs(app, ["-e", script]);
    case WEZTERM:
      return openWithArgs(app, ["start", "--", script]);
    default:
      // Terminal, iTerm2 and other terminals that run a .command file they're asked to open.
      return open(script, app.path);
  }
}

/** Open the full interactive monitor in a terminal window. The script holds no key, and removes itself. */
export async function openMonitorInTerminal(): Promise<Reply> {
  const target = sshTarget();
  const app = await terminalApp();
  const file = join(tmpdir(), `strata-monitor-${process.pid}-${Date.now()}.command`);
  writeFileSync(file, `#!/bin/zsh\nrm -f "$0"\nssh -t ${shq(target)} ${shq(`${strataCmd()} monitor`)}\n`);
  chmodSync(file, 0o700);
  try {
    await launch(app, file);
  } catch (e) {
    rmSync(file, { force: true });
    throw new ProxyError(`Couldn't open ${app.name}: ${e instanceof Error ? e.message : String(e)}`);
  }
  return { ok: true, message: `Strata's monitor opened in ${app.name}`, body: {} };
}
