// Everything the extension does on the Mac itself: reach the AI PC over SSH and
// open Strata's monitor in the user's terminal. Port of lib/pc.ts + lib/run.ts.
use crate::prefs::{self, Prefs, TerminalApp};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Single-quote a string for /bin/sh: `'` → `'\''`.
pub fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The SSH login, verbatim from the `pc-ssh` setting; empty → the pinned prompt.
pub fn ssh_target(pc_ssh: Option<&str>) -> Result<String, String> {
    match pc_ssh.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => Ok(t.to_owned()),
        None => Err(
            "Set “SSH Login on the Host” in the extension's settings (e.g. you@192.168.1.50)."
                .to_owned(),
        ),
    }
}

/// The strata CLI, quoted for the remote shell. `~/...` keeps the tilde unquoted
/// (the remote shell expands it); anything else is fully quoted.
pub fn strata_cmd(strata_cli: &str) -> String {
    match strata_cli.strip_prefix("~/") {
        Some(rest) => format!("~/{}", shq(rest)),
        None => shq(strata_cli),
    }
}

/// `ssh -t <target> <'"<strata> monitor"'>` — the remote monitor command.
pub fn monitor_command(target: &str, strata_cli: &str) -> String {
    let remote = format!("\"{} monitor\"", strata_cmd(strata_cli));
    format!("ssh -t {} {}", shq(target), shq(&remote))
}

/// Strip ANSI/CSI escape sequences (char-based, UTF-8 safe): `ESC [` … final byte
/// (0x40–0x7E) is dropped whole; a bare `ESC` + one char is dropped too.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        if it.peek() == Some(&'[') {
            it.next();
            for c2 in it.by_ref() {
                if ('\x40'..='\x7e').contains(&c2) {
                    break;
                }
            }
        } else {
            let _ = it.next();
        }
    }
    out
}

/// The last `n` non-empty lines joined with newlines (empty input → empty String).
pub fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// argv for the pinned one-shot monitor invocation (lib/pc.ts:27-49): ssh with
/// BatchMode / ConnectTimeout=5 / StrictHostKeyChecking=accept-new; the remote
/// command `"<strataCmd> monitor --once --color never"` is ONE argv element.
/// The TS original's 1 MB maxBuffer is dropped by ruling (`monitor --once`
/// output is KB-sized).
pub fn monitor_ssh_args(target: &str, strata_cli: &str) -> Vec<String> {
    let remote = format!("\"{} monitor --once --color never\"", strata_cmd(strata_cli));
    vec![
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=5".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        target.to_owned(),
        remote,
    ]
}

/// One-shot Strata monitor snapshot over SSH: 20 s limit; Ok = ANSI-stripped
/// stdout; Err = last 3 lines of stderr.
pub fn monitor_snapshot(pc_ssh: Option<&str>, strata_cli: &str) -> Result<String, String> {
    let target = ssh_target(pc_ssh)?;
    let args = monitor_ssh_args(&target, strata_cli);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match run_with_timeout("/usr/bin/ssh", &refs, Duration::from_secs(20)) {
        Ok(out) => Ok(strip_ansi(&out).trim_end().to_owned()),
        Err(m) => Err(last_lines(&m, 3)),
    }
}

/// Run a local program, killing it at `limit`. Ok = stdout; Err = message for the HUD.
pub fn run_with_timeout(prog: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    let mut child = Command::new(prog)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{prog}: {e}"))?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(None) => {
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{prog} timed out after {}s", limit.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(Some(status)) => break status,
            Err(e) => return Err(format!("{prog}: {e}")),
        }
    };
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    let mut err = String::new();
    if let Some(mut se) = child.stderr.take() {
        let _ = se.read_to_string(&mut err);
    }
    if status.success() {
        Ok(out.trim().to_owned())
    } else {
        let msg = err.trim();
        if msg.is_empty() {
            Err(format!("{prog} failed"))
        } else {
            Err(msg.to_owned())
        }
    }
}

/// Ask the Ghostty app to open a new window running a command (osascript route).
const GHOSTTY_SCRIPT: &str = r#"on run argv
  tell application "Ghostty"
    activate
    set cfg to new surface configuration
    set win to new window with configuration cfg
    set term to focused terminal of selected tab of win
    input text (item 1 of argv) to term
    send key "enter" to term
  end tell
end run"#;

/// Which terminal family an app belongs to (by name), or None for the .command route.
// Parity gap (declared): additive beyond TS (Ghostty -> Terminal.app fallback) — kitty/alacritty/wezterm recognized by name.
fn known_app(app: &TerminalApp) -> Option<&'static str> {
    let name = app.name.to_lowercase();
    if name.contains("ghostty") {
        Some("ghostty")
    } else if name.contains("kitty") {
        Some("kitty")
    } else if name.contains("alacritty") {
        Some("alacritty")
    } else if name.contains("wezterm") {
        Some("wezterm")
    } else {
        None
    }
}

/// `open [-a <path> | -b <bundle>] --args <args…>`; `-n` for a fresh instance.
fn launch_open(app: &TerminalApp, args: &[&str], new_instance: bool) -> Result<(), String> {
    let mut cmd: Vec<String> = Vec::new();
    if new_instance {
        cmd.push("-n".to_owned());
    }
    if app.path.contains('/') {
        cmd.push("-a".to_owned());
        cmd.push(app.path.clone());
    } else {
        cmd.push("-b".to_owned());
        cmd.push(app.path.clone());
    }
    cmd.push("--args".to_owned());
    cmd.extend(args.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
    run_with_timeout("open", &refs, Duration::from_secs(30)).map(|_| ())
}

/// Write a self-deleting .command file that SSHes to the monitor, then `open` it.
fn command_file(app: &TerminalApp, monitor: &str) -> Result<(), String> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let file = std::env::temp_dir().join(format!("strata-monitor-{}-{millis}.command", std::process::id()));
    std::fs::write(&file, command_file_body(monitor))
        .map_err(|e| format!("Couldn't write the launcher script: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700));
    }
    let path = file.to_string_lossy().into_owned();
    let result = if app.path.contains('/') {
        run_with_timeout("open", &["-a", &app.path, &path], Duration::from_secs(30))
    } else {
        run_with_timeout("open", &["-b", &app.path, &path], Duration::from_secs(30))
    };
    match result {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            Err(e)
        }
    }
}

/// The .command file body: a zsh script that deletes itself, then runs the monitor.
fn command_file_body(monitor: &str) -> String {
    format!("#!/bin/zsh\nrm -f \"$0\"\n{monitor}\n")
}

/// Open Strata's monitor over SSH in the user's terminal. Ok = success HUD line.
pub fn open_monitor_in_terminal(prefs: &Prefs) -> Result<String, String> {
    let target = ssh_target(prefs.pc_ssh.as_deref())?;
    let monitor = monitor_command(&target, &prefs.strata_cli);
    let app = prefs.terminal.clone().unwrap_or_else(prefs::default_terminal);
    let outcome = match known_app(&app) {
        Some("ghostty") => {
            // Preferred: talk to Ghostty's AppleScript API directly.
            match run_with_timeout("osascript", &["-e", GHOSTTY_SCRIPT, &monitor], Duration::from_secs(30)) {
                Ok(_) => Ok(()),
                // Fallback: a fresh Ghostty window running the command via its CLI.
                Err(_) => launch_open(&app, &["-e", &monitor], true),
            }
        }
        Some("kitty") => launch_open(&app, &[&monitor], true),
        Some("alacritty") => launch_open(&app, &["-e", &monitor], true),
        Some("wezterm") => launch_open(&app, &["start", "--", &monitor], true),
        _ => command_file(&app, &monitor),
    };
    match outcome {
        Ok(()) => Ok(format!("Strata's monitor opened in {}", app.name)),
        Err(m) => Err(format!("Couldn't open {}: {m}", app.name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shq_wraps_and_escapes() {
        assert_eq!(shq("abc"), "'abc'");
        assert_eq!(shq("it's"), "'it'\\''s'");
        assert_eq!(shq(""), "''");
    }

    #[test]
    fn ssh_target_trimmed_and_required() {
        assert_eq!(ssh_target(Some(" you@10.0.0.2 ")).unwrap(), "you@10.0.0.2");
        assert_eq!(
            ssh_target(None).unwrap_err(),
            "Set “SSH Login on the Host” in the extension's settings (e.g. you@192.168.1.50)."
        );
        assert!(ssh_target(Some("   ")).is_err());
    }

    #[test]
    fn strata_cmd_tilde_and_plain() {
        assert_eq!(strata_cmd("~/.local/bin/strata"), "~/'.local/bin/strata'");
        assert_eq!(strata_cmd("/opt/strata"), "'/opt/strata'");
    }

    #[test]
    fn monitor_command_shape() {
        let c = monitor_command("you@pc", "~/.local/bin/strata");
        assert_eq!(c, "ssh -t 'you@pc' '\"~/'\\''.local/bin/strata'\\'' monitor\"'");
        assert!(c.starts_with("ssh -t '"));
    }

    #[test]
    fn command_file_body_deletes_itself_then_runs() {
        let body = command_file_body("ssh -t 'x' 'y'");
        assert_eq!(body, "#!/bin/zsh\nrm -f \"$0\"\nssh -t 'x' 'y'\n");
    }

    #[test]
    fn known_app_matches_names() {
        let mk = |name: &str| TerminalApp { name: name.into(), path: "/x".into(), bundle_id: None };
        assert_eq!(known_app(&mk("Ghostty")), Some("ghostty"));
        assert_eq!(known_app(&mk("kitty")), Some("kitty"));
        assert_eq!(known_app(&mk("Alacritty")), Some("alacritty"));
        assert_eq!(known_app(&mk("WezTerm")), Some("wezterm"));
        assert_eq!(known_app(&mk("Terminal")), None);
    }

    #[test]
    fn no_ssh_setting_fails_before_any_launch() {
        let prefs = Prefs {
            proxy_url: String::new(),
            api_key: String::new(),
            pc_ssh: None,
            strata_cli: "~/.local/bin/strata".into(),
            terminal: Some(TerminalApp { name: "Ghostty".into(), path: "/nope/Ghostty.app".into(), bundle_id: None }),
        };
        assert_eq!(
            open_monitor_in_terminal(&prefs).unwrap_err(),
            "Set “SSH Login on the Host” in the extension's settings (e.g. you@192.168.1.50)."
        );
    }

    #[test]
    fn run_with_timeout_captures_and_kills() {
        assert_eq!(run_with_timeout("/bin/echo", &["hi"], Duration::from_secs(5)).unwrap(), "hi");
        let err = run_with_timeout("/bin/sh", &["-c", "echo boom >&2; exit 1"], Duration::from_secs(5)).unwrap_err();
        assert_eq!(err, "boom");
        let t0 = Instant::now();
        let err = run_with_timeout("/bin/sleep", &["5"], Duration::from_millis(150)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn strip_ansi_removes_csi_sequences() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("a\x1b[1;32mb\x1b[Kc"), "abc");
        assert_eq!(strip_ansi(""), "");
    }

    #[test]
    fn last_lines_keeps_only_the_tail() {
        assert_eq!(last_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(last_lines("only", 3), "only");
        assert_eq!(last_lines("a\n\nb", 1), "b");
        assert_eq!(last_lines("", 3), "");
    }

    #[test]
    fn monitor_ssh_args_matches_the_pinned_invocation() {
        let a = monitor_ssh_args("you@pc", "~/.local/bin/strata");
        assert_eq!(a.len(), 8);
        assert_eq!(&a[..6], ["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "-o", "StrictHostKeyChecking=accept-new"]);
        assert_eq!(a[6], "you@pc");
        let cli = strata_cmd("~/.local/bin/strata");
        assert_eq!(a[7], format!("\"{cli} monitor --once --color never\""));
    }
}

