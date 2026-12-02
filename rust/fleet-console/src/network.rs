//! Local network probes feeding the menubar tooltip's fault line.
//! Mirrors the Swift app's NetworkMonitor inputs — internet reachability
//! (TCP to 1.1.1.1:443, 2s timeout, as in ConnectionProbes), Ethernet and
//! Wi-Fi link state, and Tailscale state — refreshed at most every 20
//! seconds, the FleetConfig `networkRefreshSec` default.

use crate::snapshot::NetworkStatus;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(20);

static CACHE: Mutex<Option<(Instant, NetworkStatus)>> = Mutex::new(None);

/// The latest probe results, re-probing only when the cache is stale.
pub fn probe_cached() -> NetworkStatus {
    let mut cache = CACHE.lock().expect("network probe cache poisoned");
    if let Some((at, status)) = &*cache {
        if at.elapsed() < REFRESH {
            return status.clone();
        }
    }
    let status = probe();
    *cache = Some((Instant::now(), status.clone()));
    status
}

fn probe() -> NetworkStatus {
    let mut status = NetworkStatus::default();
    status.internet_reachable = Some(internet_reachable(&status.internet_target));
    let (ethernet, wifi) = link_states();
    status.ethernet_connected = ethernet;
    status.wifi_connected = wifi;
    probe_tailscale(&mut status);
    status
}

fn internet_reachable(target: &str) -> bool {
    let Some(addr) = target
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
    else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
}

#[cfg(target_os = "linux")]
fn link_states() -> (Option<bool>, Option<bool>) {
    let mut ethernet: Option<bool> = None;
    let mut wifi: Option<bool> = None;
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return (None, None);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "lo"
            || name.starts_with("tailscale")
            || name.starts_with("br-")
            || name.starts_with("veth")
            || name.starts_with("docker")
            || name.starts_with("virbr")
        {
            continue;
        }
        let base = format!("/sys/class/net/{name}");
        let carrier = std::fs::read_to_string(format!("{base}/carrier"))
            .map(|value| value.trim() == "1")
            .unwrap_or(false);
        let is_wifi = std::path::Path::new(&format!("{base}/wireless")).exists();
        let slot = if is_wifi { &mut wifi } else { &mut ethernet };
        *slot = Some(slot.unwrap_or(false) || carrier);
    }
    (ethernet, wifi)
}

#[cfg(not(target_os = "linux"))]
fn link_states() -> (Option<bool>, Option<bool>) {
    // macOS link state comes from SCDynamicStore/CoreWLAN in the full
    // NetworkMonitor port; unknown here, so no fault line is fabricated.
    (None, None)
}

fn probe_tailscale(status: &mut NetworkStatus) {
    match Command::new("tailscale").args(["status", "--json"]).output() {
        Ok(out) if !out.stdout.is_empty() => {
            status.tailscale_installed = true;
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                let state = value
                    .get("BackendState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown");
                status.tailscale_backend_state = state.to_string();
                status.tailscale_running = state == "Running";
            }
        }
        _ => {
            status.tailscale_installed = [
                "/usr/bin/tailscale",
                "/usr/local/bin/tailscale",
                "/opt/homebrew/bin/tailscale",
                "/Applications/Tailscale.app",
            ]
            .iter()
            .any(|path| std::path::Path::new(path).exists());
        }
    }
}
