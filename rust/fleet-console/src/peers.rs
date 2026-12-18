//! Only configured, explicitly queryable peers. Never invoke a command from config.
use crate::config::ConfigPath;
pub(crate) use fleet_agent::telemetry::meters::Device;
use serde::Deserialize;
use std::{
    io::Read,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
struct Config {
    devices: Vec<Peer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Peer {
    name: String,
    #[serde(default)]
    is_self: bool,
    #[serde(default)]
    remote_query: bool,
    ssh_host: Option<String>,
    local_host: Option<String>,
    tailscale_host: Option<String>,
}

impl Peer {
    fn host(&self) -> Option<&str> {
        if self.is_self || !self.remote_query {
            return None;
        }
        let host = self
            .ssh_host
            .as_deref()
            .or(self.local_host.as_deref())
            .or(self.tailscale_host.as_deref())?;
        (!host.is_empty()
            && host.len() <= 255
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".:-_@".contains(&c)))
        .then_some(host)
    }
}

fn sample(peer: &Peer, until: Instant) -> Option<Device> {
    let host = peer.host()?;
    let (mut rx, tx) = UnixStream::pair().ok()?;
    let mut child = Command::new("/usr/bin/ssh")
        .args([
            "-nT",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=2",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "--",
            host,
            "exec \"$HOME/.local/bin/fleet-meters\"",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(OwnedFd::from(tx))
        .spawn()
        .ok()?;
    let mut data = Vec::new();
    let mut buf = [0; 8192];
    let received = loop {
        let Some(left) = until.checked_duration_since(Instant::now()) else {
            break false;
        };
        if rx.set_read_timeout(Some(left)).is_err() {
            break false;
        }
        match rx.read(&mut buf) {
            Ok(0) => break true,
            Ok(n) if data.len() + n <= 2 * 1024 * 1024 => data.extend_from_slice(&buf[..n]),
            _ => break false,
        }
    };
    if !received {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    if !child.wait().ok()?.success() {
        return None;
    }
    let mut device: Device = serde_json::from_slice(&data).ok()?;
    if device.processes.len() > 4096
        || [device.cpu, device.ram, device.disk]
            .into_iter()
            .flatten()
            .any(|v| v > 100)
    {
        return None;
    }
    device.name.clone_from(&peer.name);
    Some(device)
}

pub(crate) fn read() -> Vec<Device> {
    let Some(config) = std::fs::read(ConfigPath::detect().file())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Config>(&bytes).ok())
    else {
        return Vec::new();
    };
    let until = Instant::now() + Duration::from_millis(3500);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = config
            .devices
            .iter()
            .filter(|p| p.host().is_some())
            .take(16)
            .map(|p| scope.spawn(move || sample(p, until)))
            .collect();
        jobs.into_iter()
            .filter_map(|job| job.join().ok().flatten())
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probes_require_opt_in_and_never_accept_ssh_options() {
        let mut p: Peer = serde_json::from_str(r#"{"name":"Lab","sshHost":"lab"}"#).unwrap();
        assert_eq!(p.host(), None);
        p.remote_query = true;
        assert_eq!(p.host(), Some("lab"));
        p.is_self = true;
        assert_eq!(p.host(), None);
        p.is_self = false;
        for host in ["-oProxyCommand=sh", "a b", "a;cmd", ""] {
            p.ssh_host = Some(host.into());
            assert_eq!(p.host(), None);
        }
    }
}
