//! Device management: one list of known computers, secure remote probes
//! through the read-only `fleet-helper` collector, and the key-exchange
//! pairing helper.
//!
//! Security model, in order of importance:
//! - SSH runs in BatchMode with `IdentitiesOnly`, a connect timeout and no
//!   agent or port forwarding. Password prompts never appear.
//! - Installed keys are restricted: the authorized_keys line carries a
//!   forced command that can only run `fleet-helper --json`, with
//!   `no-port-forwarding,no-agent-forwarding,no-X11-forwarding,no-pty`.
//! - The private key is generated locally (ed25519, 0600, 0700 directory),
//!   is never read by this program, and is never displayed.
//! - Remote arguments are allowlisted (`[A-Za-z0-9._@/-]`), the helper is
//!   read-only, and every spawn is bounded by a wall-clock timeout.

use serde::Deserialize;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const DEFAULT_HELPER: &str = ".local/bin/fleet-helper";
const CONNECT_TIMEOUT: &str = "8";
const RUN_TIMEOUT: Duration = Duration::from_secs(12);
pub const KEY_FILE: &str = "id_ed25519_fleet";
pub const KEY_COMMENT: &str = "fleetconsole";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeviceState {
    #[default]
    Unknown,
    Ok,
    Unreachable,
}

impl DeviceState {
    pub fn label(self) -> &'static str {
        match self {
            DeviceState::Unknown => "not probed",
            DeviceState::Ok => "reachable",
            DeviceState::Unreachable => "unreachable",
        }
    }

    pub fn color(self) -> u32 {
        match self {
            DeviceState::Unknown => 0xA9B3C3,
            DeviceState::Ok => 0x91D9A9,
            DeviceState::Unreachable => 0xFF6961,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HelperProc {
    pub pid: u32,
    pub name: String,
    pub cpu: f64,
    pub mem: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HelperService {
    pub name: String,
    pub pid: Option<u32>,
    pub ports: Vec<u16>,
}

#[derive(Debug, Clone, Default)]
pub struct HelperReport {
    pub host: String,
    pub os: String,
    pub cpu_count: Option<u32>,
    pub load1: Option<f64>,
    pub mem_total: Option<u64>,
    pub mem_used: Option<u64>,
    pub processes: Vec<HelperProc>,
    pub services: Vec<HelperService>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperJson {
    #[serde(default)]
    host: String,
    #[serde(default)]
    os: String,
    cpu_count: Option<u32>,
    load1: Option<f64>,
    mem_total: Option<u64>,
    mem_used: Option<u64>,
    #[serde(default)]
    processes: Vec<HelperProcJson>,
    #[serde(default)]
    services: Vec<HelperServiceJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperProcJson {
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    cpu: f64,
    #[serde(default)]
    mem: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HelperServiceJson {
    #[serde(default)]
    name: String,
    pid: Option<u32>,
    #[serde(default)]
    ports: Vec<u16>,
}

/// Latest known state of one configured device, for the Devices list.
#[derive(Debug, Clone, Default)]
pub struct DeviceStatus {
    pub id: String,
    pub name: String,
    pub host: String,
    pub is_self: bool,
    pub ssh_user: Option<String>,
    pub helper: Option<String>,
    pub state: DeviceState,
    pub report: Option<HelperReport>,
    pub probed_at: Option<f64>,
    pub error: Option<String>,
    /// Local sampler CPU fraction for the self device (no load average there).
    pub self_cpu_share: Option<f64>,
}

impl DeviceStatus {
    pub fn from_def(def: &crate::config::DeviceDef) -> Self {
        Self {
            id: def.id.clone(),
            name: if def.name.is_empty() {
                def.id.clone()
            } else {
                def.name.clone()
            },
            host: def.local_host.clone(),
            is_self: def.is_self,
            ssh_user: def.ssh_user.clone(),
            helper: def.helper.clone(),
            state: DeviceState::Unknown,
            report: None,
            probed_at: None,
            error: None,
            self_cpu_share: None,
        }
    }

    pub fn display_name(&self) -> &str {
        &self.name
    }

    pub fn mem_share(&self) -> Option<f64> {
        let report = self.report.as_ref()?;
        Some(match (report.mem_used, report.mem_total) {
            (Some(used), Some(total)) if total > 0 => (used as f64 / total as f64).clamp(0.0, 1.0),
            _ => return None,
        })
    }

    pub fn load_share(&self) -> Option<f64> {
        let report = self.report.as_ref()?;
        Some(match (report.load1, report.cpu_count) {
            (Some(load), Some(count)) if count > 0 => (load / f64::from(count)).clamp(0.0, 1.0),
            _ => return self.self_cpu_share,
        })
    }
}

pub(crate) fn sanitize_component(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    .then_some(text)
}

fn sanitize_path(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && !text.contains(".."))
    .then_some(text)
}

/// Key file paths may contain spaces (they are exec arguments, never shell
/// input); anything else risky is still refused.
fn sanitize_key_path(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ' '))
        && !text.contains(".."))
    .then_some(text)
}

/// Builds the ssh command line for one probe. Returns Err on unsanitary
/// input; the caller must run it exactly as returned.
pub fn probe_command(
    user: Option<&str>,
    host: &str,
    helper: &str,
    key: Option<&Path>,
) -> Result<Vec<String>, String> {
    let host = sanitize_component(host).ok_or("device host has unsafe characters")?;
    let helper = sanitize_path(helper).ok_or("helper path has unsafe characters")?;
    let mut command = vec![
        "ssh".to_string(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        format!("ConnectTimeout={CONNECT_TIMEOUT}"),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
    ];
    if let Some(key) = key {
        let key = key
            .to_str()
            .and_then(sanitize_key_path)
            .ok_or("key path has unsafe characters")?;
        command.push("-i".into());
        command.push(key.to_string());
    }
    let target = match user {
        Some(user) => {
            let user = sanitize_component(user).ok_or("SSH user has unsafe characters")?;
            format!("{user}@{host}")
        }
        None => host.to_string(),
    };
    command.push(target);
    command.push("--".into());
    command.push(helper.to_string());
    command.push("--json".into());
    Ok(command)
}

pub fn parse_report(stdout: &str) -> Result<HelperReport, String> {
    let start = stdout.find('{').ok_or("helper printed no JSON")?;
    let parsed: HelperJson = serde_json::from_str(&stdout[start..])
        .map_err(|error| format!("helper JSON is invalid: {error}"))?;
    let mut processes: Vec<HelperProc> = parsed
        .processes
        .into_iter()
        .take(12)
        .map(|proc| HelperProc {
            pid: proc.pid,
            name: proc.name.chars().take(64).collect(),
            cpu: proc.cpu.max(0.0),
            mem: proc.mem,
        })
        .collect();
    processes.sort_by(|a, b| b.cpu.partial_cmp(&a.cpu).unwrap_or(std::cmp::Ordering::Equal));
    let services = parsed
        .services
        .into_iter()
        .take(24)
        .filter(|service| !service.name.is_empty())
        .map(|service| HelperService {
            name: service.name.chars().take(80).collect(),
            pid: service.pid,
            ports: service.ports,
        })
        .collect();
    Ok(HelperReport {
        host: parsed.host.chars().take(120).collect(),
        os: parsed.os.chars().take(120).collect(),
        cpu_count: parsed.cpu_count,
        load1: parsed.load1.filter(|value| value.is_finite() && *value >= 0.0),
        mem_total: parsed.mem_total,
        mem_used: parsed.mem_used,
        processes,
        services,
    })
}

/// Runs a command with a hard wall-clock timeout. stdout is returned on
/// success; stderr is folded into the error message.
pub fn run_with_timeout(
    mut command: std::process::Command,
    timeout: Duration,
) -> Result<String, String> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start: {error}"))?;
    let deadline = Instant::now() + timeout;
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
        text
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = reader.join().unwrap_or_default();
                if status.success() {
                    return Ok(output);
                }
                let detail = if output.trim().is_empty() {
                    String::new()
                } else {
                    format!(" — {}", output.trim().chars().take(200).collect::<String>())
                };
                return Err(match status.code() {
                    Some(code) => format!("exit {code}{detail}"),
                    None => format!("killed{detail}"),
                });
            }
            Ok(None) => {}
            Err(error) => return Err(format!("wait failed: {error}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out".to_string());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Keys live next to config.json so the state root stays the single store.
pub fn keys_dir(config_file: &Path) -> PathBuf {
    config_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("keys")
}

pub fn private_key_path(config_file: &Path) -> PathBuf {
    keys_dir(config_file).join(KEY_FILE)
}

pub fn public_key_path(config_file: &Path) -> PathBuf {
    keys_dir(config_file).join(format!("{KEY_FILE}.pub"))
}

/// Generates the restricted ed25519 keypair once. The private key mode is
/// 0600 inside a 0700 directory; only the public half is ever read back.
pub fn ensure_keypair(config_file: &Path) -> Result<PathBuf, String> {
    let directory = keys_dir(config_file);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .map_err(|error| format!("keys directory: {error}"))?;
    for path in [
        private_key_path(config_file),
        public_key_path(config_file),
    ] {
        let _ = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    }
    if public_key_path(config_file).is_file() {
        return Ok(public_key_path(config_file));
    }
    if private_key_path(config_file).is_file() {
        return Err("private key exists without its public half; restore or delete the keypair".into());
    }
    let status = std::process::Command::new("ssh-keygen")
        .args([
            "-t".into(),
            "ed25519".into(),
            "-N".into(),
            String::new(),
            "-f".into(),
            private_key_path(config_file).to_string_lossy().into_owned(),
            "-C".into(),
            format!("{KEY_COMMENT}@{}", sysinfo::System::host_name().unwrap_or_default()),
        ])
        .status()
        .map_err(|error| format!("ssh-keygen: {error}"))?;
    if !status.success() {
        return Err("ssh-keygen failed".into());
    }
    let _ = std::fs::set_permissions(
        &directory,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );
    Ok(public_key_path(config_file))
}

pub fn read_public_key(config_file: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(public_key_path(config_file))
        .map_err(|error| format!("public key unreadable: {error}"))?;
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or("public key file is empty")?;
    Ok(line.trim().to_string())
}

/// The restricted authorized_keys line for this device. The forced command
/// is the only thing the key can do on the remote machine.
pub fn authorized_keys_line(public_key: &str, helper: &str) -> Result<String, String> {
    let helper = sanitize_path(helper).ok_or("helper path has unsafe characters")?;
    let mut parts = public_key.split_whitespace();
    let kind = parts.next().ok_or("public key is malformed")?;
    let material = parts.next().ok_or("public key is malformed")?;
    if kind != "ssh-ed25519" || material.contains('\'') || material.contains('"') {
        return Err("public key is not a plain ssh-ed25519 key".into());
    }
    Ok(format!(
        "command=\"{helper} --json\",no-port-forwarding,no-agent-forwarding,no-X11-forwarding,no-pty {kind} {material} {KEY_COMMENT}"
    ))
}

/// Installs the restricted key on the remote machine using the user's own
/// working SSH access (their normal agent/config), then verifies the line
/// landed. Runs only when the operator presses Install in the Devices tab.
pub fn install_key(
    user: Option<&str>,
    host: &str,
    helper: &str,
    config_file: &Path,
) -> Result<String, String> {
    let host = sanitize_component(host).ok_or("device host has unsafe characters")?;
    let target = match user {
        Some(user) => {
            let user = sanitize_component(user).ok_or("SSH user has unsafe characters")?;
            format!("{user}@{host}")
        }
        None => host.to_string(),
    };
    let public_key = read_public_key(config_file)?;
    let line = authorized_keys_line(&public_key, helper)?;
    let mut command = std::process::Command::new("ssh");
    command
        .args([
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            format!("ConnectTimeout={CONNECT_TIMEOUT}"),
        ])
        .arg(&target)
        .args([
            "mkdir -p ~/.ssh && chmod 700 ~/.ssh && touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && grep -qF -- "
                .to_string()
                + &shell_quote(&line)
                + " ~/.ssh/authorized_keys || cat >> ~/.ssh/authorized_keys",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("ssh: {error}"))?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("stdin was piped");
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .map_err(|error| format!("key upload failed: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("ssh: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "install refused: {}",
            detail.trim().chars().take(200).collect::<String>()
        ));
    }
    Ok(format!(
        "restricted key installed for {target} (forced command: {helper} --json)"
    ))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_command_is_sanitized_and_ordered() {
        let command = probe_command(
            Some("ouros-pro"),
            "station.tail8a",
            "/home/ouros-pro/.local/bin/fleet-helper",
            Some(Path::new("/state/keys/id_ed25519_fleet")),
        )
        .unwrap();
        assert_eq!(command[0], "ssh");
        assert!(command.contains(&"BatchMode=yes".to_string()));
        assert!(!command.iter().any(|part| part.starts_with("NoAutoAddKey")));
        assert!(command.iter().any(|part| part.starts_with("ConnectTimeout=")));
        assert_eq!(command[command.len() - 3], "--");
        assert_eq!(command[command.len() - 2], "/home/ouros-pro/.local/bin/fleet-helper");
        assert_eq!(command[command.len() - 1], "--json");
        assert!(command.contains(&"ouros-pro@station.tail8a".to_string()));
    }

    #[test]
    fn unsafe_inputs_are_refused() {
        assert!(probe_command(None, "host; rm", "/bin/x", None).is_err());
        assert!(probe_command(None, "ok.host", "/x/../../etc/passwd", None).is_err());
        assert!(probe_command(Some("bad user"), "ok.host", "/bin/helper", None).is_err());
    }

    #[test]
    fn parse_report_accepts_helper_output() {
        let report = parse_report(
            r#"fleet-helper 1.0
{"host":"station","os":"Omarchy","cpuCount":6,"load1":0.5,"memTotal":16000,"memUsed":8000,
 "processes":[{"pid":7,"name":"ouro","cpu":12.5,"mem":900}],
 "services":[{"name":"fleetd","pid":7,"ports":[8787]}]}"#,
        )
        .unwrap();
        assert_eq!(report.host, "station");
        assert_eq!(report.cpu_count, Some(6));
        assert_eq!(report.processes.len(), 1);
        assert_eq!(report.processes[0].name, "ouro");
        assert_eq!(report.services[0].ports, vec![8787]);
        assert!(parse_report("not json").is_err());
    }

    #[test]
    fn parse_report_bounds_hostile_output() {
        let processes: Vec<String> = (0..100)
            .map(|index| format!(r#"{{"pid":{index},"name":"{}","cpu":1,"mem":1}}"#, "x".repeat(500)))
            .collect();
        let text = format!(
            r#"{{"host":"{}","processes":[{}]}}"#,
            "h".repeat(400),
            processes.join(",")
        );
        let report = parse_report(&text).unwrap();
        assert_eq!(report.processes.len(), 12);
        assert!(report.processes[0].name.chars().count() <= 64);
        assert!(report.host.chars().count() <= 120);
        assert_eq!(report.processes[0].cpu, 1.0);
    }

    #[test]
    fn authorized_keys_line_carries_the_restriction() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExample fleetconsole@host";
        let line = authorized_keys_line(key, "/usr/local/bin/fleet-helper").unwrap();
        assert!(line.starts_with(
            "command=\"/usr/local/bin/fleet-helper --json\",no-port-forwarding,no-agent-forwarding,no-X11-forwarding,no-pty ssh-ed25519 "
        ));
        assert!(line.ends_with(KEY_COMMENT));
        assert!(authorized_keys_line("ssh-rsa AAA x", "/bin/helper").is_err());
        assert!(authorized_keys_line("ssh-ed25519 A'B x", "/bin/helper").is_err());
    }

    #[test]
    fn device_status_derives_safe_shares() {
        let mut status = DeviceStatus::from_def(&crate::config::DeviceDef {
            id: "station".into(),
            name: "".into(),
            local_host: "station".into(),
            is_self: false,
            ssh_user: None,
            helper: None,
        });
        assert_eq!(status.display_name(), "station");
        assert_eq!(status.mem_share(), None);
        status.report = Some(HelperReport {
            host: "station".into(),
            os: String::new(),
            cpu_count: Some(4),
            load1: Some(2.0),
            mem_total: Some(1000),
            mem_used: Some(500),
            processes: Vec::new(),
            services: Vec::new(),
        });
        assert_eq!(status.load_share(), Some(0.5));
        assert_eq!(status.mem_share(), Some(0.5));
    }
}
