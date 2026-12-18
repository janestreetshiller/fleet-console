//! Local Fleet Agent policy. Only the local CLI may launch a new workload.
mod cache;
mod osc;
#[cfg(target_os = "linux")]
mod workload;

use anyhow::{anyhow, ensure, Context, Result};
use crate::telemetry::activity;
pub use crate::adapter::resources::{
    self as adapter, FleetActions, Grant, Issue, Receipt, Request, Resource,
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> std::time::Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}
fn uid() -> u32 {
    unsafe { libc::geteuid() }
}
fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == uid() && m.nlink() == 1 && m.mode() & 0o077 == 0,
        "Not a private Fleet file"
    );
    Ok(file)
}
fn save(root: &Path, path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if replace {
        tmp.persist(path)?;
    } else {
        tmp.persist_noclobber(path)?;
    }
    File::open(root)?.sync_all()?;
    Ok(())
}

fn preview(resource: Resource, target: String, expected_revision: String, grant: Grant) -> Request {
    Request {
        resource,
        target,
        expected_revision,
        grant,
        cpu_percent: None,
        request_id: format!("{}-{}", std::process::id(), now().as_nanos()),
        confirm: false,
    }
}

pub struct Agent {
    root: PathBuf,
}

impl Agent {
    pub fn local() -> Result<Self> {
        let var = |k| env::var_os(k).filter(|s| !s.is_empty()).map(PathBuf::from);
        let base = if let Some(root) = var(fleet_proto::STATE_ROOT_VARIABLE) {
            root.join("Library/Application Support/FleetConsole")
        } else if cfg!(target_os = "macos") {
            crate::support_dir()
        } else {
            var("XDG_STATE_HOME")
                .or_else(|| env::home_dir().map(|p| p.join(".local/state")))
                .context("No user state directory")?
                .join("fleetconsole")
        };
        ensure!(base.is_absolute(), "Fleet state must be an absolute path");
        Self::private_dir(base.join("resources"))
    }

    fn private_dir(root: PathBuf) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        let m = root.symlink_metadata()?;
        ensure!(
            m.is_dir() && m.uid() == uid() && m.mode() & 0o077 == 0,
            "Fleet resource directory must be private and user-owned"
        );
        Ok(Self { root })
    }

    fn lock(&self) -> Result<File> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join("actions.lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn receipt_path(&self, id: &str) -> Result<PathBuf> {
        ensure!(
            (1..=80).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
            "Invalid requestId"
        );
        Ok(self.root.join(format!("action-{id}.json")))
    }

    fn read_receipt(&self, id: &str) -> Result<Receipt> {
        let receipt: Receipt =
            serde_json::from_reader(private(&self.receipt_path(id)?)?.take(16384))?;
        ensure!(
            receipt.request.request_id == id,
            "Receipt identity mismatch"
        );
        Ok(receipt)
    }

    /// Processes already has a sampler. Only query a workload that opted in.
    pub fn controlled_cpu(&self) -> Result<Option<Issue>> {
        #[cfg(target_os = "linux")]
        return self.job(Resource::Cpu)?.map(|job| job.issue(self)).transpose();
        #[cfg(not(target_os = "linux"))]
        Ok(None)
    }

    fn observe(&self, resource: Resource) -> Result<Issue> {
        self.inspect_dashboard(resource, None)
    }

    // An existing process sample can describe an unowned CPU consumer. It never
    // supplies an action target: every workload grant is read and verified here.
    pub fn inspect_dashboard(&self, resource: Resource, top: Option<(&str, u32, f32)>) -> Result<Issue> {
        match resource {
            Resource::Storage => return self.storage(resource),
            Resource::AgentCache => return self.output_dir()?.storage(resource),
            _ => (),
        }
        #[cfg(target_os = "linux")]
        if let Some(job) = self.job(resource)? {
            let mut issue = job.issue(self)?;
            if resource == Resource::Cpu {
                issue.cause.push_str(&activity::contention());
            }
            return Ok(issue);
        }
        let (title, reading, cause) = match resource {
            Resource::Cpu => {
                let rows;
                let (name, pid, cpu) = if let Some(top) = top {
                    top
                } else {
                    rows = activity::processes();
                    let p = rows.first().context("CPU sample unavailable")?;
                    (p.name.as_str(), p.pid, p.cpu)
                };
                (format!("{name} · PID {pid}"), format!("{cpu:.1}% CPU"),
                 "Highest sampled CPU time. One full core is 100%." )
            },
            Resource::Gpu => match activity::gpu(None) {
                Some(reading) => ("Graphics activity".into(), reading, "Device load or busiest visible render client. Shared memory is not a load reading."),
                None => ("No GPU reading".into(), "Unavailable".into(), "This system exposes no supported device or render-client counters."),
            },
            Resource::Storage | Resource::AgentCache => unreachable!(),
        };
        Ok(Issue {
            resource,
            title,
            reading,
            cause: if resource == Resource::Cpu {
                format!("{cause}{}", activity::contention())
            } else {
                cause.into()
            },
            effect: match resource {
                Resource::Cpu if cfg!(target_os = "macos") =>
                    "Read only. Fleet can’t adjust CPU time on macOS.",
                Resource::Gpu if cfg!(target_os = "macos") =>
                    "Read only. Fleet can’t adjust GPU workloads on macOS.",
                Resource::Cpu if cfg!(target_os = "linux") =>
                    "Read only. To give Fleet control, start a new job with fleet-agent run --grant-cpu 60 -- COMMAND.",
                Resource::Gpu => "Read only. Fleet can change only its own test renderer’s frame rate.",
                _ => "Read only. No Fleet-owned workload has granted control.",
            }.into(),
            preview: None,
            cpu_percent: None,
        })
    }

    pub fn execute(&self, request: Request, cancel: &AtomicBool) -> Result<Receipt> {
        let path = self.receipt_path(&request.request_id)?;
        ensure!(request.confirm, "Explicit confirm=true required");
        ensure!(
            request.target.len() <= 256 && request.expected_revision.len() <= 128,
            "Oversized target or revision"
        );
        let _lock = self.lock()?;
        if path.try_exists()? {
            let prior = self.read_receipt(&request.request_id)?;
            ensure!(
                prior.request == request,
                "requestId already used for another action"
            );
            return Ok(prior);
        }
        let mut record = Receipt {
            app: "com.fleetconsole.app".into(),
            agent: crate::tools::FLEET_AGENT_ID.into(),
            request,
            timestamp_ms: now().as_millis() as u64,
            status: "pending".into(),
            before: None,
            after: None,
            detail: "No verified result. Inspect the target before retrying.".into(),
        };
        // Reserve before the effect: an interrupted operation must never be replayed.
        save(&self.root, &path, &serde_json::to_vec(&record)?, false)?;
        let r = &record.request;
        let result = (|| -> Result<()> {
            let mut before = self.observe(r.resource)?;
            if r.resource == Resource::Cpu {
                record.status = "denied".into();
                let level = r.cpu_level().context("Invalid CPU grant or percent")?;
                before.plan_cpu(level).map_err(anyhow::Error::msg)?;
            }
            record.before = Some(before.reading);
            let Some(plan) = before.preview else {
                record.status = "denied".into();
                return Err(anyhow!("{}", before.effect));
            };
            if plan.target != r.target
                || plan.expected_revision != r.expected_revision
                || plan.grant != r.grant
                || plan.cpu_percent != r.cpu_percent
            {
                record.status = "denied".into();
                return Err(anyhow!("Stale target, revision or grant. Inspect again."));
            }
            if cancel.load(Ordering::Acquire) {
                record.status = "cancelled".into();
                record.detail = "Cancelled before the change.".into();
                return Ok(());
            }
            record.status = "failed".into();
            let after = match r.resource {
                Resource::Storage => self.change_cache(r)?,
                Resource::AgentCache => self.output_dir()?.change_cache(r)?,
                #[cfg(target_os = "linux")]
                _ => self.change_budget(r)?,
                #[cfg(not(target_os = "linux"))]
                _ => anyhow::bail!("No supported workload control"),
            };
            record.after = Some(after);
            record.status = "verified".into();
            record.detail = format!("{} · {}", before.title, r.grant.label());
            Ok(())
        })();
        if let Err(error) = result {
            if record.status == "pending" {
                record.status = "failed".into();
            }
            record.detail = format!("{error:#}");
        }
        save(&self.root, &path, &serde_json::to_vec(&record)?, true)?;
        self.read_receipt(&record.request.request_id)
    }

    pub fn benchmark(&self, resource: Resource, seconds: u64) -> Result<serde_json::Value> {
        ensure!(
            matches!(resource, Resource::Cpu | Resource::Gpu) && (1..=300).contains(&seconds),
            "Use cpu or gpu and 1–300 seconds"
        );
        #[cfg(target_os = "linux")]
        {
            workload::benchmark(self, resource, seconds)
        }
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("Workload controls require Linux")
    }
}

impl FleetActions for Agent {
    fn inspect(&self, resource: Resource) -> Result<Issue, String> {
        self.observe(resource).map_err(|e| format!("{e:#}"))
    }
    fn resolve(&self, request: Request) -> Result<Receipt, String> {
        self.execute(request, &AtomicBool::new(false))
            .map_err(|e| format!("{e:#}"))
    }
    fn result(&self, id: &str) -> Result<Receipt, String> {
        self.read_receipt(id).map_err(|e| format!("{e:#}"))
    }
}
