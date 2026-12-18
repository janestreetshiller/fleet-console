//! `fleet-helper` — the read-only FleetConsole collector for remote devices.
//!
//! One JSON document on stdout and nothing else. No arguments beyond the
//! optional `--json` marker are accepted, so a restricted authorized_keys
//! line (`command="…/fleet-helper --json"`) cannot be turned into anything
//! else. It reads process, memory, CPU and listening-socket tables only;
//! it never writes, signals or restarts anything.

use serde_json::json;

fn main() {
    let recognized: Vec<String> = std::env::args().skip(1).collect();
    if !recognized.iter().all(|arg| arg == "--json") {
        eprintln!("fleet-helper: unknown argument; usage: fleet-helper [--json]");
        std::process::exit(64);
    }
    let report = collect();
    println!(
        "{}",
        serde_json::to_string(&report).expect("report serialization cannot fail")
    );
}

fn collect() -> serde_json::Value {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing().with_memory().with_cpu().with_user(sysinfo::UpdateKind::Never),
    );
    system.refresh_memory();
    system.refresh_cpu_usage();

    let mut processes: Vec<(f32, serde_json::Value)> = system
        .processes()
        .values()
        .map(|process| {
            (
                process.cpu_usage(),
                json!({
                    "pid": process.pid().as_u32(),
                    "name": process.name().to_string_lossy(),
                    "cpu": process.cpu_usage(),
                    "mem": process.memory(),
                }),
            )
        })
        .collect();
    processes.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let processes: Vec<serde_json::Value> = processes.into_iter().take(12).map(|(_, value)| value).collect();

    json!({
        "host": sysinfo::System::host_name().unwrap_or_default(),
        "os": format!(
            "{} {}",
            sysinfo::System::name().unwrap_or_default(),
            sysinfo::System::os_version().unwrap_or_default()
        ),
        "cpuCount": system.cpus().len(),
        "load1": sysinfo::System::load_average().one,
        "memTotal": system.total_memory(),
        "memUsed": system.used_memory(),
        "processes": processes,
        "services": listening_services(),
    })
}

/// Listening TCP ports with their owning process name, read from the
/// platform socket tables via lsof/ss read-only invocations.
fn listening_services() -> Vec<serde_json::Value> {
    let mut services = Vec::new();
    let output = std::process::Command::new(if cfg!(target_os = "macos") {
        "lsof"
    } else {
        "ss"
    })
    .args(if cfg!(target_os = "macos") {
        vec!["-nP".to_string(), "-iTCP".to_string(), "-sTCP:LISTEN".to_string()]
    } else {
        vec!["-tlnp".to_string()]
    })
    .output();
    let Ok(output) = output else {
        return services;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines().skip(1) {
        let Some(entry) = parse_listener_line(line) else {
            continue;
        };
        if let Some(existing) = services
            .iter_mut()
            .find(|service: &&mut serde_json::Value| service["name"] == entry["name"])
        {
            let ports = existing["ports"].as_array_mut().expect("ports array");
            let port = entry["ports"][0].clone();
            if !ports.contains(&port) {
                ports.push(port);
            }
        } else {
            services.push(entry);
        }
    }
    services.truncate(24);
    services
}

fn parse_listener_line(line: &str) -> Option<serde_json::Value> {
    if cfg!(target_os = "macos") {
        parse_lsof_line(line)
    } else {
        parse_ss_line(line)
    }
}

fn parse_lsof_line(line: &str) -> Option<serde_json::Value> {
    // lsof -nP -iTCP -sTCP:LISTEN: COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME (STATE)
    let parts: Vec<&str> = line.split_whitespace().collect();
    let command = parts.first()?.to_string();
    if command.starts_with('(') {
        return None;
    }
    let pid = parts.get(1).and_then(|pid| pid.parse::<u32>().ok());
    let port = parts.iter().find_map(|part| {
        let after_arrow = match part.find("->") {
            Some(index) => &part[index + 2..],
            None => part,
        };
        after_arrow.rsplit_once(':').and_then(|(_, port)| port.parse::<u16>().ok())
    })?;
    Some(json!({"name": command, "pid": pid, "ports": [port]}))
}

fn parse_ss_line(line: &str) -> Option<serde_json::Value> {
    // ss -tlnp: State Recv-Q Send-Q Local-Address Peer-Address Process…
    let parts: Vec<&str> = line.split_whitespace().collect();
    let local = parts.get(3)?;
    let port = local.rsplit_once(':')?.1.parse::<u16>().ok()?;
    let process = parts.last()?;
    let name = process
        .split("(\"")
        .nth(1)?
        .split('"')
        .next()?
        .to_string();
    if name.is_empty() {
        return None;
    }
    let pid = process
        .split("pid=")
        .nth(1)
        .and_then(|rest| rest.split([',', ')']).next())
        .and_then(|pid| pid.parse::<u32>().ok());
    Some(json!({"name": name, "pid": pid, "ports": [port]}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ss_listener_line() {
        let line = "LISTEN 0      511          0.0.0.0:8787      0.0.0.0:*    users:((\"fleetd\",pid=4242,fd=6))";
        let entry = parse_ss_line(line).unwrap();
        assert_eq!(entry["name"], "fleetd");
        assert_eq!(entry["pid"], 4242);
        assert_eq!(entry["ports"][0], 8787);
    }

    #[test]
    fn parse_lsof_listener_line() {
        let line = "fleetd   4242 ouros   12u  IPv4 0xabc      0t0  TCP *:8787 (LISTEN)";
        let entry = parse_lsof_line(line).unwrap();
        assert_eq!(entry["name"], "fleetd");
        assert_eq!(entry["pid"], 4242);
        assert_eq!(entry["ports"][0], 8787);
    }

    #[test]
    fn non_listener_lines_are_skipped() {
        assert!(parse_listener_line("").is_none());
        assert!(parse_listener_line("State Recv-Q Send-Q").is_none());
    }
}
