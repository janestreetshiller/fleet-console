//! A new transient user scope per launch. Only its creator holds the quota FD.
//! The CLI owns the listener identity; a separate guardian restores on reparenting.
use super::*;
use std::{
    io::IsTerminal,
    os::{
        fd::FromRawFd,
        unix::{
            fs::FileExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Child, Command, ExitStatus, Stdio},
};

const CONTROL_FD: i32 = 3;

fn parent() -> u32 {
    unsafe { libc::getppid() as u32 }
}

fn status_code(status: ExitStatus) -> u8 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8
}

fn membership(proc: &Path, unit: &str) -> Result<Option<PathBuf>> {
    let groups = fs::read_to_string(proc.join("cgroup"))?;
    let path = groups
        .lines()
        .find_map(|s| s.strip_prefix("0::/"))
        .context("Unified cgroup v2 required")?;
    let path = Path::new(path);
    ensure!(
        path.components()
            .all(|c| matches!(c, std::path::Component::Normal(_))),
        "Invalid cgroup path"
    );
    Ok((path.file_name().is_some_and(|n| n == unit))
        .then(|| Path::new("/sys/fs/cgroup").join(path)))
}

fn read_kernel(file: &File) -> Result<String> {
    let mut bytes = [0; 4096];
    let n = file.read_at(&mut bytes, 0)?;
    ensure!(n > 0 && n < bytes.len(), "Incomplete cgroup reading");
    Ok(std::str::from_utf8(&bytes[..n])?.trim().to_owned())
}

pub(super) struct Scope {
    quota: File,
    stats: File,
    original: String,
    period: u64,
    limit: Option<String>,
}

impl Scope {
    fn open(dir: &Path) -> Result<Self> {
        let quota = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("cpu.max"))?;
        let stats = File::open(dir.join("cpu.stat"))?;
        ensure!(
            quota.metadata()?.uid() == uid(),
            "Not a user-owned CPU controller"
        );
        let original = read_kernel(&quota)?;
        let period: u64 = original
            .strip_prefix("max ")
            .context("Existing CPU quota is protected")?
            .parse()?;
        ensure!(period >= 5000, "Unsupported CPU period");
        Ok(Self {
            quota,
            stats,
            original,
            period,
            limit: None,
        })
    }

    fn verify(&self, job: &Job) -> Result<()> {
        let run = job.state.run.as_ref().context("No launch grant")?;
        let proc = PathBuf::from(format!("/proc/{}", run.pid));
        ensure!(
            parent() == job.pid
                && proc.metadata()?.uid() == uid()
                && start_ticks(&proc)? == run.start
                && membership(&proc, &run.scope)?.is_some(),
            "Agent exited or changed owner or scope"
        );
        let expected = self.limit.as_ref().unwrap_or(&self.original);
        ensure!(
            read_kernel(&self.quota)? == *expected,
            "CPU quota changed outside Fleet"
        );
        Ok(())
    }

    pub(super) fn sample(&self, job: &Job) -> Result<u64> {
        self.verify(job)?;
        Ok(read_kernel(&self.stats)?
            .lines()
            .find_map(|l| l.strip_prefix("usage_usec "))
            .context("No cgroup CPU counters")?
            .parse()?)
    }

    fn set(&self, value: &str) -> Result<()> {
        ensure!(
            self.quota.write_at(value.as_bytes(), 0)? == value.len()
                && read_kernel(&self.quota)? == value,
            "CPU quota readback failed"
        );
        Ok(())
    }

    pub(super) fn apply(&mut self, job: &Job, budget: Budget) -> Result<()> {
        self.verify(job)?;
        let Budget::Cpu(percent) = budget else {
            bail!("Not a CPU scope")
        };
        let next = if percent == 0 {
            None
        } else {
            let quota = self.period * u64::from(percent) / 100;
            ensure!(
                quota >= 1000,
                "CPU cap below the kernel minimum for this period"
            );
            Some(format!("{quota} {}", self.period))
        };
        let value = next.as_ref().unwrap_or(&self.original);
        if let Err(error) = self.set(value) {
            // If the write landed but readback failed, retain ownership of the new quota.
            if read_kernel(&self.quota)? == *value {
                self.limit = next;
                self.restore()?;
            }
            return Err(error);
        }
        self.limit = next;
        Ok(())
    }

    fn restore(&mut self) -> Result<()> {
        if let Some(limit) = &self.limit {
            if read_kernel(&self.quota)? == *limit {
                self.set(&self.original)?;
            }
            self.limit = None;
        }
        Ok(())
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        // An empty scope may already have been collected. Never reopen by name.
        let _ = self.restore();
    }
}

fn monitor(
    agent: &Agent,
    supervisor: u32,
    listener: UnixListener,
    child: &mut Child,
    unit: String,
    device: String,
) -> Result<()> {
    let pid = child.id();
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let start = start_ticks(&proc)?;
    let launched = Instant::now();
    let mut scope = loop {
        if child.try_wait()?.is_some() || parent() != supervisor {
            return Ok(());
        }
        if let Some(dir) = membership(&proc, &unit)? {
            break Scope::open(&dir).context("User scope needs writable cgroup v2 CPU control")?;
        }
        ensure!(
            launched.elapsed() < Duration::from_secs(5),
            "No dedicated agent scope"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let run = Run {
        pid,
        scope: unit,
        start,
    };
    let resource = Resource::Cpu;
    let mut job = Job {
        target: run.target(&identity(supervisor, resource)?),
        pid: supervisor,
        resource,
        state: State {
            revision: 0,
            units: 0,
            active_us: 0,
            budget: Budget::Cpu(0),
            device,
            run: Some(run),
        },
    };
    listener.set_nonblocking(true)?;
    while parent() == supervisor && child.try_wait()?.is_none() {
        match listener.accept() {
            Ok((socket, _)) => {
                let _ = respond(socket, &mut job, agent, Some(&mut scope));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut fd = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe {
                    libc::poll(&mut fd, 1, 100);
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    if parent() != supervisor && child.try_wait()?.is_none() {
        scope
            .restore()
            .context("Could not restore the agent quota after supervisor exit")?;
    }
    Ok(())
}

// Drain the pipe even when the capture exceeds its limit or the CLI goes away.
fn tee(mut stream: impl Read) -> Result<Vec<u8>> {
    let mut output = std::io::stdout().lock();
    let mut data = Vec::new();
    let mut buf = [0; 16384];
    let mut connected = true;
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if connected {
            connected = output
                .write_all(&buf[..n])
                .and_then(|_| output.flush())
                .is_ok();
        }
        let remaining = cache::MAX as usize + 1 - data.len();
        data.extend_from_slice(&buf[..n.min(remaining)]);
    }
    ensure!(
        data.len() as u64 <= cache::MAX,
        "Output exceeds 8 MiB; nothing cached"
    );
    Ok(data)
}

impl Agent {
    pub fn run(&self, args: &[String], guardian: bool) -> Result<u8> {
        let [grant, seconds, rest @ ..] = args else {
            bail!("Expected --grant-cpu SEC [--cache-output] -- COMMAND")
        };
        ensure!(
            grant == "--grant-cpu" && (1..=86400).contains(&seconds.parse::<u64>()?),
            "Explicit --grant-cpu and 1–86400 seconds required"
        );
        let cache_output = rest.first().is_some_and(|s| s == "--cache-output");
        let [sep, command, argv @ ..] = &rest[usize::from(cache_output)..] else {
            bail!("Expected -- COMMAND")
        };
        ensure!(sep == "--" && !command.is_empty(), "Expected -- COMMAND");
        let addr = address(self, Resource::Cpu)?;
        if !guardian {
            let listener =
                UnixListener::bind_addr(&addr).context("A CPU workload is already running")?;
            if cache_output {
                self.output_dir()?.vacant(Resource::AgentCache)?;
            }
            let mut guard = Command::new(env::current_exe()?);
            guard.arg("__run-guard").args(args).process_group(0);
            if std::io::stdin().is_terminal() {
                guard.stdin(Stdio::null());
            }
            let fd = listener.as_raw_fd();
            // Keep all three standard streams available to stdio agents. Only
            // async-signal-safe descriptor operations are used between fork and exec.
            unsafe {
                guard.pre_exec(move || {
                    if libc::dup2(fd, CONTROL_FD) < 0
                        || libc::fcntl(CONTROL_FD, libc::F_SETFD, 0) < 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = guard.spawn()?;
            drop(listener);
            return Ok(status_code(child.wait()?));
        }
        let supervisor = parent();
        identity(supervisor, Resource::Cpu)?;
        // The supervisor passed one owned listener. Never leak it to the job.
        ensure!(
            unsafe { libc::fcntl(CONTROL_FD, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
            "Missing supervisor listener"
        );
        let listener = unsafe { UnixListener::from_raw_fd(CONTROL_FD) };
        ensure!(
            listener.local_addr()?.as_abstract_name() == addr.as_abstract_name(),
            "Invalid supervisor listener"
        );
        let id = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let unit = format!("fleet-{}.scope", id.trim());
        let device = Path::new(command)
            .file_name()
            .context("Invalid program name")?
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .take(48)
            .collect();
        let mut launch = Command::new("/usr/bin/systemd-run");
        launch
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--expand-environment=no",
                "--description=Fleet agent job",
                "--property=TimeoutStopSec=3s",
            ])
            .arg(format!("--property=RuntimeMaxSec={seconds}s"))
            .arg(format!("--unit={unit}"))
            .arg("--")
            .arg(command)
            .args(argv);
        if cache_output {
            launch.stdout(Stdio::piped());
        }
        let mut child = launch.spawn().context("Cannot start systemd user scope")?;
        let capture = child
            .stdout
            .take()
            .map(|pipe| std::thread::spawn(move || tee(pipe)));
        let control = monitor(self, supervisor, listener, &mut child, unit, device);
        let status = child.wait()?;
        if let Some(thread) = capture {
            let bytes = thread
                .join()
                .map_err(|_| anyhow!("Output reader failed"))??;
            if status.success() && !bytes.is_empty() {
                let _lock = self.lock()?;
                let saved = self.output_dir()?.store(Resource::AgentCache, &bytes)?;
                eprintln!("fleet-agent: {saved}");
            }
        }
        control?;
        Ok(status_code(status))
    }
}
