//! A single short sample for an authorized remote viewer. No argv, paths or environment.
use serde::{Deserialize, Serialize};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    #[serde(skip)]
    pub name: String,
    pub cpu: Option<u32>,
    pub ram: Option<u32>,
    pub disk: Option<u32>,
    pub processes: Vec<Process>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub started: u64,
    pub parent: Option<u32>,
    pub name: String,
    pub cpu: f32,
    pub memory: u64,
}

fn percent(used: u64, total: u64) -> Option<u32> {
    (total != 0).then(|| (used.min(total) as f64 * 100. / total as f64).round() as u32)
}

pub fn sample() -> Device {
    let mut system = System::new();
    let kind = ProcessRefreshKind::nothing().without_tasks().with_cpu();
    system.refresh_cpu_usage();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_cpu_usage();
    system.refresh_memory();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind.with_memory());
    let mut processes: Vec<_> = system
        .processes()
        .values()
        .filter(|p| p.pid().as_u32() != std::process::id())
        .map(|p| Process {
            pid: p.pid().as_u32(),
            started: p.start_time(),
            parent: p.parent().map(|pid| pid.as_u32()),
            name: p
                .name()
                .to_string_lossy()
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect(),
            cpu: p.cpu_usage(),
            memory: p.memory(),
        })
        .collect();
    if processes.len() > 4096 {
        processes.select_nth_unstable_by(4096, |a, b| b.cpu.total_cmp(&a.cpu));
        processes.truncate(4096);
    }
    let cpu = system.global_cpu_usage();
    Device {
        name: String::new(),
        cpu: (!system.cpus().is_empty() && cpu.is_finite())
            .then(|| cpu.clamp(0., 100.).round() as u32),
        ram: percent(system.used_memory(), system.total_memory()),
        disk: super::activity::volume(&std::env::home_dir().unwrap_or_else(|| "/".into()))
            .and_then(|(free, total)| percent(total.saturating_sub(free), total)),
        processes,
    }
}
