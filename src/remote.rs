use crate::config::{Config, ExecMode, PcConfig};
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Runs control commands on the AI PC (over SSH, or locally for testing).
pub struct Remote {
    pc: PcConfig,
    key: Option<PathBuf>,
    known_hosts: PathBuf,
}

impl Remote {
    pub fn new(cfg: &Config) -> Result<Self> {
        std::fs::create_dir_all(&cfg.data_dir)
            .with_context(|| format!("creating {}", cfg.data_dir.display()))?;
        // ssh refuses keys with loose permissions, and bind-mounted files keep
        // the host's mode/owner, so work from a private copy.
        let key = match &cfg.pc.ssh_key {
            Some(src) if cfg.pc.exec == ExecMode::Ssh => match Self::private_copy(src, &cfg.data_dir) {
                Ok(dst) => Some(dst),
                // Don't crash-loop the container (Docker would keep recreating a
                // missing bind-mount source as a directory); report and carry on.
                Err(e) => {
                    tracing::error!("SSH key unusable, commands on the PC will fail: {e:#}");
                    None
                }
            },
            other => other.clone(),
        };
        Ok(Self {
            pc: cfg.pc.clone(),
            key,
            known_hosts: cfg.data_dir.join("known_hosts"),
        })
    }

    fn private_copy(src: &std::path::Path, data_dir: &std::path::Path) -> Result<PathBuf> {
        if src.is_dir() {
            bail!(
                "{} is a directory, not a key file (Docker creates missing bind-mount sources as directories)",
                src.display()
            );
        }
        let dst = data_dir.join("ssh_key");
        std::fs::copy(src, &dst).with_context(|| format!("copying SSH key {}", src.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(dst)
    }

    pub async fn run(&self, cmd: &str, timeout: Duration) -> Result<String> {
        let mut c = match self.pc.exec {
            ExecMode::Ssh => {
                let mut c = Command::new("ssh");
                c.args(["-p", &self.pc.ssh_port.to_string()])
                    .args(["-o", "BatchMode=yes"])
                    .args(["-o", "ConnectTimeout=5"])
                    .args(["-o", "ServerAliveInterval=5"])
                    .args(["-o", "ServerAliveCountMax=2"])
                    .args(["-o", "StrictHostKeyChecking=accept-new"])
                    .arg("-o")
                    .arg(format!("UserKnownHostsFile={}", self.known_hosts.display()));
                if let Some(k) = &self.key {
                    c.arg("-i").arg(k).args(["-o", "IdentitiesOnly=yes"]);
                }
                c.args(&self.pc.ssh_extra_args);
                let dest = if self.pc.ssh_user.is_empty() {
                    self.pc.host.clone()
                } else {
                    format!("{}@{}", self.pc.ssh_user, self.pc.host)
                };
                c.arg(dest).arg("--").arg(cmd);
                c
            }
            ExecMode::Local => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(cmd);
                c
            }
        };
        c.stdin(Stdio::null()).kill_on_drop(true);
        tracing::debug!("exec: {cmd}");
        let out = tokio::time::timeout(timeout, c.output())
            .await
            .with_context(|| format!("`{cmd}` timed out after {}s", timeout.as_secs()))?
            .with_context(|| format!("spawning `{cmd}`"))?;
        if !out.status.success() {
            return Err(ExitError {
                cmd: cmd.to_string(),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            }
            .into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// A command that ran but exited non-zero.
#[derive(Debug)]
pub struct ExitError {
    pub cmd: String,
    pub code: Option<i32>,
    pub stderr: String,
}

impl std::fmt::Display for ExitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = self.code.map_or("signal".into(), |c| c.to_string());
        write!(f, "`{}` failed (exit {code})", self.cmd)?;
        if !self.stderr.is_empty() {
            write!(f, ": {}", self.stderr)?;
        }
        Ok(())
    }
}

impl std::error::Error for ExitError {}

impl ExitError {
    /// ssh exits with 255 when it could not connect or log in (e.g. sshd not up yet).
    pub fn is_connection_failure(&self) -> bool {
        self.code == Some(255)
    }
}
