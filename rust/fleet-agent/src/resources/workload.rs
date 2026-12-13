//! Cooperative Linux work budgets. Only the worker can change its own cadence;
//! a process name, registry row, PID or observed GPU client is never authority.
use super::*;
use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::{
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    time::{Duration, Instant},
};

mod render;
mod run;

#[derive(Serialize, Deserialize)]
struct Run {
    pid: u32,
    scope: String,
    start: u64,
}

impl Run {
    fn target(&self, supervisor: &str) -> String {
        format!("{supervisor}:{}:{}:{}", self.scope, self.pid, self.start)
    }
}

fn address(agent: &Agent, resource: Resource) -> Result<SocketAddr> {
    let m = agent.root.metadata()?;
    Ok(SocketAddr::from_abstract_name(format!(
        "fleet-{}-{}-{}-{}",
        uid(),
        m.dev(),
        m.ino(),
        resource.name()
    ))?)
}

fn peer(socket: &UnixStream) -> Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: the connected socket and writable ucred buffer live across getsockopt.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut size,
        )
    };
    ensure!(
        rc == 0 && cred.uid == uid() && cred.pid > 0,
        "Cannot verify Fleet peer owner"
    );
    Ok(cred.pid as u32)
}

fn start_ticks(proc: &Path) -> Result<u64> {
    let stat = fs::read_to_string(proc.join("stat"))?;
    Ok(stat
        .rsplit_once(')')
        .and_then(|(_, s)| s.split_whitespace().nth(19))
        .context("No process start ticks")?
        .parse::<u64>()?)
}

fn identity(pid: u32, resource: Resource) -> Result<String> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let start = start_ticks(&proc)?;
    let exe = proc.join("exe").metadata()?;
    let own = env::current_exe()?;
    let binary = if own.file_name().is_some_and(|s| s == "FleetConsole") {
        own.with_file_name("fleet-agent")
    } else {
        own
    };
    let expected = binary.metadata()?;
    ensure!(
        proc.metadata()?.uid() == uid()
            && exe.dev() == expected.dev()
            && exe.ino() == expected.ino(),
        "Not this user's Fleet Agent binary"
    );
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(format!(
        "fleet-agent:{}:{}:{pid}:{start}:{}:{}:{}",
        resource.name(),
        uid(),
        boot.trim(),
        exe.dev(),
        exe.ino()
    ))
}

#[derive(Serialize, Deserialize)]
struct State {
    revision: u64,
    units: u64,
    active_us: u64,
    limited: bool,
    device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<Run>,
}

pub(super) struct Job {
    target: String,
    pid: u32,
    resource: Resource,
    state: State,
}

impl Job {
    fn grant(&self) -> Grant {
        match (self.resource, self.state.limited) {
            (Resource::Cpu, false) => Grant::LimitCpu,
            (Resource::Cpu, true) => Grant::RestoreCpu,
            (Resource::Gpu, false) => Grant::LimitGpu,
            (Resource::Gpu, true) => Grant::RestoreGpu,
            _ => unreachable!(),
        }
    }
    fn policy(&self) -> &'static str {
        match self.grant() {
            Grant::LimitCpu => "One core",
            Grant::RestoreCpu => "20% time budget",
            Grant::LimitGpu => "60 fps cap",
            Grant::RestoreGpu => "8 fps cap",
            _ => unreachable!(),
        }
    }
    pub(super) fn issue(&self, agent: &Agent) -> Result<Issue> {
        if let Some(run) = &self.state.run {
            let start = Instant::now();
            std::thread::sleep(Duration::from_millis(250));
            let sample = agent.job(self.resource)?.context("Agent ended")?;
            ensure!(
                sample.target == self.target && sample.state.revision == self.state.revision,
                "Agent changed while sampling"
            );
            let cpu = sample.state.active_us.saturating_sub(self.state.active_us) as f64
                / start.elapsed().as_secs_f64()
                / 10_000.;
            let (policy, effect) = if self.state.limited {
                (
                    "20% of one core",
                    "Remove Fleet’s CPU limit. The job keeps its original deadline.",
                )
            } else {
                ("No Fleet limit", "Limit this job and its children to 20% of one core. Other jobs keep their settings.")
            };
            return Ok(Issue {
                resource: self.resource,
                title: format!("{} · PID {}", self.state.device, run.pid),
                reading: format!("{cpu:.1}% CPU · {policy}"),
                cause: "This agent run granted CPU control. Fleet restores the original budget if its supervisor exits.".into(),
                effect: effect.into(),
                preview: Some(preview(self.resource, self.target.clone(), self.state.revision.to_string(), self.grant())),
            });
        }
        let (label, reading, effect) = if self.resource == Resource::Cpu {
            let rows = activity::processes();
            let row = rows
                .iter()
                .find(|p| p.pid == self.pid)
                .context("CPU workload ended")?;
            (
                "SHA-256 benchmark",
                format!("{:.1}% CPU", row.cpu),
                if self.state.limited {
                    "Return this benchmark to one full core."
                } else {
                    "Give this benchmark 4 ms in every 20 ms. Other processes keep their settings."
                },
            )
        } else {
            (
                "Render benchmark",
                activity::gpu(Some(self.pid)).unwrap_or_else(|| "GPU sensor unavailable".into()),
                if self.state.limited {
                    "Restore the renderer’s 60 fps cap."
                } else {
                    "Lower only this renderer’s frame rate from 60 to 8 fps."
                },
            )
        };
        ensure!(
            identity(self.pid, self.resource)? == self.target,
            "Workload identity changed"
        );
        Ok(Issue {
            resource: self.resource,
            title: format!("{label} · PID {}", self.pid),
            reading: format!("{reading} · {}", self.policy()),
            cause: format!(
                "Fleet Agent is measuring {}. Only this run has opted in.",
                self.state.device
            ),
            effect: effect.into(),
            preview: Some(preview(
                self.resource,
                self.target.clone(),
                self.state.revision.to_string(),
                self.grant(),
            )),
        })
    }
}

impl Agent {
    fn exchange(&self, resource: Resource, change: Option<&Request>) -> Result<Option<Job>> {
        let mut socket = match UnixStream::connect_addr(&address(self, resource)?) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        let pid = peer(&socket)?;
        let target = identity(pid, resource)?;
        if let Some(r) = change {
            ensure!(
                r.target == target
                    || r.target
                        .strip_prefix(&target)
                        .is_some_and(|s| s.starts_with(':')),
                "Stale workload identity"
            );
        }
        serde_json::to_writer(&socket, &change)?;
        socket.shutdown(std::net::Shutdown::Write)?;
        let state: State = serde_json::from_reader((&mut socket).take(4096))?;
        ensure!(
            identity(pid, resource)? == target,
            "Workload exited or changed"
        );
        let target = match &state.run {
            Some(run) => run.target(&target),
            None => target,
        };
        Ok(Some(Job {
            pid,
            target,
            resource,
            state,
        }))
    }
    pub(super) fn job(&self, resource: Resource) -> Result<Option<Job>> {
        self.exchange(resource, None)
    }
    pub(super) fn change_budget(&self, r: &Request) -> Result<String> {
        let started = self
            .exchange(r.resource, Some(r))?
            .context("Workload ended before change")?;
        // Sample the same OS counters used for the preview, then independently
        // reconnect to verify both the active policy and forward progress.
        let observed = started.issue(self)?;
        let check = self
            .job(r.resource)?
            .context("Workload ended before verification")?;
        ensure!(
            check.target == r.target
                && check.state.revision
                    == r.expected_revision
                        .parse::<u64>()?
                        .checked_add(1)
                        .context("Invalid revision")?
                && check.grant() != r.grant
                && check.state.revision == started.state.revision
                && check.state.limited == started.state.limited
                // Idle agents may be waiting for input. The guardian reads the
                // pinned kernel quota on every exchange, not a cached policy.
                && (check.state.run.is_some() || check.state.units > started.state.units),
            "Budget or workload progress not verified"
        );
        Ok(observed.reading)
    }
}

fn respond(
    mut socket: UnixStream,
    job: &mut Job,
    agent: &Agent,
    mut scope: Option<&mut run::Scope>,
) -> Result<()> {
    peer(&socket)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    socket.set_write_timeout(Some(Duration::from_millis(250)))?;
    let change: Option<Request> = serde_json::from_reader((&mut socket).take(2048))?;
    if let Some(scope) = scope.as_deref_mut() {
        job.state.active_us = scope.sample(job)?;
    }
    if let Some(r) = change {
        let reservation = agent.read_receipt(&r.request_id)?;
        ensure!(
            reservation.status == "pending"
                && reservation.request == r
                && r.confirm
                && r.resource == job.resource
                && r.target == job.target
                && r.expected_revision == job.state.revision.to_string()
                && r.grant == job.grant(),
            "Invalid work grant"
        );
        if let Some(scope) = scope {
            scope.apply(job)?;
        }
        job.state.limited = !job.state.limited;
        job.state.revision += 1;
    }
    serde_json::to_writer(socket, &job.state)?;
    Ok(())
}

pub(super) fn benchmark(
    agent: &Agent,
    resource: Resource,
    seconds: u64,
) -> Result<serde_json::Value> {
    let pid = std::process::id();
    let target = identity(pid, resource)?;
    let renderer = (resource == Resource::Gpu)
        .then(render::Renderer::new)
        .transpose()?;
    let device = renderer.as_ref().map_or_else(
        || "single-core hash throughput".to_owned(),
        |r| r.name.clone(),
    );
    let listener = UnixListener::bind_addr(&address(agent, resource)?)
        .context("A benchmark for this resource is already running")?;
    listener.set_nonblocking(true)?;
    let mut job = Job {
        pid,
        target,
        resource,
        state: State {
            revision: 0,
            units: 0,
            active_us: 0,
            limited: false,
            device,
            run: None,
        },
    };
    let data = [0x5au8; 16384];
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut next = start;
    while Instant::now() < end {
        match listener.accept() {
            Ok((socket, _)) => {
                let _ = respond(socket, &mut job, agent, None);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(e) => bail!(e),
        }
        let frame = Instant::now();
        if frame < next {
            // Sleep until the next budget slice or control request, whichever comes first.
            let mut fd = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                libc::poll(&mut fd, 1, (next - frame).as_millis() as i32 + 1);
            }
            continue;
        }
        if let Some(renderer) = &renderer {
            renderer.frame(job.state.units)?;
            job.state.units += 1;
            next = frame + Duration::from_secs_f64(1. / if job.state.limited { 8. } else { 60. });
        } else {
            while frame.elapsed() < Duration::from_millis(4) {
                std::hint::black_box(Sha256::digest(std::hint::black_box(&data[..])));
                job.state.units += 1;
            }
            // Account for the last hash crossing the end of the slice.
            next = frame + frame.elapsed() * if job.state.limited { 5 } else { 1 };
        }
        job.state.active_us += frame.elapsed().as_micros() as u64;
    }
    Ok(
        serde_json::json!({"target":job.target,"measurement":job.state,"unit":if renderer.is_some(){"frames"}else{"16 KiB hashes"},"seconds":start.elapsed().as_secs_f64()}),
    )
}
