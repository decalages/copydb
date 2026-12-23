//! SSH tunnels, using the system's `ssh`.
//!
//! That way `~/.ssh/config` aliases, jump hosts, the SSH agent and
//! `known_hosts` checks work exactly as they do in a terminal.

use std::{process::Stdio, time::Duration};

use anyhow::{Context as _, Result, bail, ensure};
use tokio::{
    io::AsyncReadExt as _,
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::{Instant, sleep},
};

use crate::config::SshTunnel;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Closed when dropped.
pub struct Tunnel {
    pub local_port: u16,
    _ssh: Child,
}

impl Tunnel {
    pub async fn open(ssh: &SshTunnel, host: &str, port: u16) -> Result<Self> {
        let local_port = free_port().await?;
        let mut command = Command::new("ssh");
        // CREATE_NO_WINDOW: the app has no console, so ssh would open one.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command
            .args(arguments(ssh, local_port, host, port)?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("cannot start ssh")?;

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            let reachable = TcpStream::connect(("127.0.0.1", local_port)).await.is_ok();
            // Checked after connecting: if ssh has exited, whatever answered
            // on that port is not our tunnel.
            if child.try_wait()?.is_some() {
                bail!("SSH tunnel to {} failed: {}", ssh.host, failure_reason(&mut child).await);
            }
            if reachable {
                break;
            }
            ensure!(Instant::now() < deadline, "SSH tunnel to {} timed out", ssh.host);
            sleep(Duration::from_millis(80)).await;
        }

        // Keep reading so that a chatty ssh can never block on a full pipe.
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut buffer = [0; 1024];
                while matches!(stderr.read(&mut buffer).await, Ok(n) if n > 0) {}
            });
        }
        Ok(Self { local_port, _ssh: child })
    }
}

async fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.context("no free local port")?;
    Ok(listener.local_addr()?.port())
}

fn arguments(ssh: &SshTunnel, local_port: u16, host: &str, port: u16) -> Result<Vec<String>> {
    ensure!(!ssh.host.trim().is_empty(), "the SSH host is empty");
    // `ssh` would read these as options.
    ensure!(!ssh.host.starts_with('-'), "invalid SSH host {:?}", ssh.host);

    let host = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    let mut arguments: Vec<String> = ["-N", "-T"].map(String::from).into();
    for option in [
        // Fail instead of waiting for a prompt nobody can see.
        "BatchMode=yes",
        "ExitOnForwardFailure=yes",
        "ConnectTimeout=15",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=4",
        // A shared master connection would outlive this process.
        "ControlMaster=no",
        "ControlPath=none",
    ] {
        arguments.extend(["-o".into(), option.into()]);
    }
    if let Some(port) = ssh.port {
        arguments.extend(["-p".into(), port.to_string()]);
    }
    if let Some(user) = &ssh.user {
        arguments.extend(["-l".into(), user.clone()]);
    }
    if let Some(identity) = &ssh.identity_file {
        arguments.extend(["-i".into(), identity.clone()]);
    }
    arguments.extend(["-L".into(), format!("127.0.0.1:{local_port}:{host}:{port}")]);
    arguments.extend(["--".into(), ssh.host.clone()]);
    Ok(arguments)
}

async fn failure_reason(child: &mut Child) -> String {
    let mut output = String::new();
    if let Some(stderr) = child.stderr.as_mut() {
        let _ = stderr.read_to_string(&mut output).await;
    }
    let output = output.trim();
    if output.contains("Host key verification failed") {
        "the server's host key is not trusted yet. Connect once from a terminal with ssh to check and accept it."
            .into()
    } else if output.contains("Permission denied") {
        format!("{output}. Password logins are not supported; use a key or the SSH agent.")
    } else if output.is_empty() {
        "ssh exited without a message".into()
    } else {
        output.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_hosts_that_look_like_options() {
        let ssh = SshTunnel { host: "-oProxyCommand=evil".into(), ..Default::default() };
        assert!(arguments(&ssh, 1, "db", 3306).is_err());
    }

    #[test]
    fn builds_the_forward() {
        let ssh = SshTunnel { host: "bastion".into(), port: Some(2222), ..Default::default() };
        let arguments = arguments(&ssh, 5000, "::1", 3306).unwrap().join(" ");
        assert!(arguments.ends_with("-p 2222 -L 127.0.0.1:5000:[::1]:3306 -- bastion"), "{arguments}");
    }
}
