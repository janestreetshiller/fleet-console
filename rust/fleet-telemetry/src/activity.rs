//! Short, demand-driven measurements. Never infer an idle device from a failed probe.
use serde::Serialize;
use std::time::Duration;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

#[derive(Serialize)]
pub struct Process {
    pub pid: u32,
    pub started: u64,
    pub name: String,
    pub cpu: f32,
    pub rss: u64,
}

/// Linux PSI measures actual scheduler stalls, not how many cores are busy.
pub fn contention() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(psi) = std::fs::read_to_string("/proc/pressure/cpu") {
        if let Some(value) = psi.lines().find_map(|line| {
            line.strip_prefix("some avg10=")?
                .split_whitespace()
                .next()?
                .parse::<f32>()
                .ok()
        }) {
            return format!(" Tasks waited for CPU time {value:.1}% of the last 10 seconds.");
        }
    }
    String::new()
}

pub fn processes() -> Vec<Process> {
    let mut system = System::new();
    let kind = ProcessRefreshKind::new().with_cpu().with_memory();
    // sysinfo on macOS discovers PIDs before it can record their first CPU counters.
    #[cfg(target_os = "macos")]
    system.refresh_processes_specifics(ProcessesToUpdate::All, ProcessRefreshKind::new());
    system.refresh_processes_specifics(ProcessesToUpdate::All, kind);
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(250)));
    system.refresh_processes_specifics(ProcessesToUpdate::All, kind);
    let mut rows: Vec<_> = system
        .processes()
        .values()
        .filter(|p| !matches!(p.thread_kind(), Some(sysinfo::ThreadKind::Userland)))
        .map(|p| Process {
            pid: p.pid().as_u32(),
            started: p.start_time(),
            name: p.name().to_string_lossy().into_owned(),
            cpu: p.cpu_usage(),
            rss: p.memory(),
        })
        .collect();
    rows.sort_unstable_by(|a, b| b.cpu.total_cmp(&a.cpu));
    rows.truncate(4096);
    rows
}

pub fn volume(path: &std::path::Path) -> Option<(u64, u64)> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let d = disks
        .list()
        .iter()
        .filter(|d| path.starts_with(d.mount_point()) && d.total_space() > 0)
        .max_by_key(|d| d.mount_point().as_os_str().len())?;
    Some((d.available_space(), d.total_space()))
}

#[cfg(target_os = "linux")]
mod drm {
    use super::Duration;
    use std::{collections::HashMap, fs, time::Instant};

    // A duplicated fd is the same DRM client. Count it only once per device.
    fn engines(text: &str) -> Option<(String, u64)> {
        let mut client = None;
        let mut device = None;
        let mut busy = None;
        for (key, value) in text.lines().filter_map(|s| s.split_once(':')) {
            match key {
                "drm-client-id" => client = Some(value.trim()),
                "drm-pdev" => device = Some(value.trim()),
                "drm-engine-render"
                | "drm-engine-gfx"
                | "drm-engine-3d"
                | "drm-engine-fragment" => {
                    busy = value
                        .trim()
                        .strip_suffix(" ns")
                        .and_then(|s| s.parse().ok());
                }
                _ => (),
            }
        }
        Some((
            format!("{}:{}", device.unwrap_or("platform"), client?),
            busy?,
        ))
    }

    fn clients(pid: u32, map: &mut HashMap<String, (u32, u64)>, left: &mut usize) {
        let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            return;
        };
        for fd in entries.flatten().take(1024) {
            if *left == 0 {
                break;
            }
            *left -= 1;
            if !fs::read_link(fd.path()).is_ok_and(|path| path.starts_with("/dev/dri")) {
                continue;
            }
            if let Some((key, ns)) = fs::read_to_string(format!(
                "/proc/{pid}/fdinfo/{}",
                fd.file_name().to_string_lossy()
            ))
            .ok()
            .and_then(|s| engines(&s))
            {
                map.entry(key).or_insert((pid, ns));
            }
        }
    }

    pub fn gpu(owned: Option<u32>) -> Option<String> {
        if owned.is_none() {
            if let Some(pct) = (0..16)
                .filter_map(|n| {
                    fs::read_to_string(format!("/sys/class/drm/card{n}/device/gpu_busy_percent"))
                        .ok()?
                        .trim()
                        .parse::<u8>()
                        .ok()
                })
                .filter(|p| *p <= 100)
                .max()
            {
                return Some(format!("{pct}% device busy"));
            }
        }
        let mut first = HashMap::new();
        let mut left = 16384;
        if let Some(pid) = owned {
            clients(pid, &mut first, &mut left);
        } else {
            for pid in fs::read_dir("/proc")
                .ok()?
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .take(2048)
            {
                clients(pid, &mut first, &mut left);
                if left == 0 {
                    break;
                }
            }
        }
        if first.is_empty() {
            return None;
        }
        let start = Instant::now();
        std::thread::sleep(Duration::from_millis(250));
        let mut second = HashMap::new();
        let mut left = 16384;
        let pids: std::collections::HashSet<_> = first.values().map(|(pid, _)| *pid).collect();
        for pid in pids {
            clients(pid, &mut second, &mut left);
        }
        let elapsed = start.elapsed().as_secs_f64();
        let (ns, pid) = second
            .into_iter()
            .filter_map(|(key, (pid, now))| {
                let &(old_pid, then) = first.get(&key)?;
                if old_pid != pid {
                    return None;
                }
                Some((now.checked_sub(then)?, pid))
            })
            .max()?;
        Some(format!(
            "{:.1}% render · PID {pid}",
            ns as f64 / 1e7 / elapsed
        ))
    }

    #[test]
    fn missing_engine_is_not_zero() {
        assert_eq!(engines("drm-client-id: 4\ndrm-memory-system: 40 KiB"), None);
        assert_eq!(
            engines("drm-client-id: 4\ndrm-engine-render: 0 ns")
                .unwrap()
                .1,
            0
        );
        assert_eq!(engines("drm-client-id: 4\ndrm-engine-render: 15 ms"), None);
    }
}

#[cfg(target_os = "linux")]
pub use drm::gpu;
#[cfg(not(target_os = "linux"))]
pub fn gpu(_: Option<u32>) -> Option<String> {
    None
}
