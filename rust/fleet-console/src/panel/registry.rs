use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub fn scope_uuid(cgroup: &str) -> Option<Uuid> {
    cgroup
        .lines()
        .flat_map(|line| line.split('/'))
        .find_map(|part| {
            let id = part.strip_prefix("fleet-")?.strip_suffix(".scope")?;
            (id.len() == 36).then(|| Uuid::parse_str(id).ok()).flatten()
        })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    pub device: String,
    pub pid: u32,
    pub started: u64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tag {
    pub uuid: Uuid,
    #[serde(flatten)]
    pub process: Process,
    pub label: String,
    scope: String,
    created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Feeds,
    DependsOn,
    Parent,
    Mirrors,
    Locks,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Self::Feeds,
        Self::DependsOn,
        Self::Parent,
        Self::Mirrors,
        Self::Locks,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Feeds => "feeds",
            Self::DependsOn => "depends on",
            Self::Parent => "parent of",
            Self::Mirrors => "mirrors",
            Self::Locks => "locks",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Relation {
    pub id: String,
    pub from_uuid: Uuid,
    pub to_uuid: Uuid,
    pub kind: Kind,
    pub note: String,
    created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Registry {
    schema_version: u32,
    pub tags: Vec<Tag>,
    pub relations: Vec<Relation>,
}

pub enum Change {
    Tag(Process, Option<Uuid>, String),
    Untag(Uuid),
    Link(Uuid, Kind, Uuid),
    Unlink(String),
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Registry {
    pub fn load(path: &Path) -> io::Result<Self> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    schema_version: 1,
                    tags: Vec::new(),
                    relations: Vec::new(),
                })
            }
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o077 != 0
            || meta.len() > 1 << 20
        {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take((1 << 20) + 1).read_to_end(&mut bytes)?;
        let store: Self = serde_json::from_slice(&bytes)?;
        store.validate()?;
        Ok(store)
    }

    fn validate(&self) -> io::Result<()> {
        let mut ids = HashSet::new();
        let mut edges = HashSet::new();
        let mut names = HashSet::new();
        if self.schema_version != 1
            || self.tags.iter().any(|tag| {
                !ids.insert(tag.uuid)
                    || tag.process.pid == 0
                    || tag.process.device.is_empty()
                    || tag.uuid.is_nil()
            })
            || self.relations.iter().any(|r| {
                r.from_uuid == r.to_uuid
                    || !ids.contains(&r.from_uuid)
                    || !ids.contains(&r.to_uuid)
                    || !edges.insert((r.from_uuid, r.kind, r.to_uuid))
                    || !names.insert(&r.id)
            })
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn tag(&self, id: Uuid) -> Option<&Tag> {
        self.tags.iter().find(|t| t.uuid == id)
    }

    fn apply(&mut self, change: Change) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| invalid())?
            .as_secs();
        match change {
            Change::Tag(process, scope, label) => {
                if let Some(t) = self.tags.iter_mut().find(|t| t.process == process) {
                    if scope.is_some_and(|s| s != t.uuid) {
                        return Err(invalid());
                    }
                    t.label = label;
                } else {
                    let uuid = scope.unwrap_or_else(Uuid::new_v4);
                    self.tags.push(Tag {
                        uuid,
                        process,
                        label,
                        scope: format!("fleet-{uuid}.scope"),
                        created_at: now,
                    });
                }
            }
            Change::Untag(uuid) => {
                self.tags.retain(|t| t.uuid != uuid);
                self.relations
                    .retain(|r| r.from_uuid != uuid && r.to_uuid != uuid);
            }
            Change::Link(from_uuid, kind, to_uuid) => self.relations.push(Relation {
                id: format!("rel-{}", Uuid::new_v4()),
                from_uuid,
                to_uuid,
                kind,
                note: String::new(),
                created_at: now,
            }),
            Change::Unlink(id) => self.relations.retain(|r| r.id != id),
        }
        self.validate()
    }

    pub fn update(&mut self, path: &Path, change: Change) -> io::Result<()> {
        let dir = path.parent().ok_or_else(invalid)?;
        let lock = File::open(dir)?;
        lock.try_lock().map_err(io::Error::from)?;
        let mut current = Self::load(path)?;
        if *self != current {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        current.apply(change)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut temp, &current)?;
        if temp.as_file().metadata()?.len() > 1 << 20 {
            return Err(invalid());
        }
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        *self = current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tag(device: &str, started: u64, scope: Option<Uuid>) -> Change {
        Change::Tag(
            Process {
                device: device.into(),
                pid: 42,
                started,
                name: "worker".into(),
            },
            scope,
            "Worker".into(),
        )
    }
    #[test]
    fn cross_device_edges_survive_reload_but_not_untag_or_pid_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("process-tags.json");
        let mut state = Registry::load(&path).unwrap();
        let mut stale = state.clone();
        let id = Uuid::new_v4();
        let scope = scope_uuid(&format!("0::/user.slice/fleet-{id}.scope/sub"));
        assert_eq!(scope, Some(id));
        assert_eq!(scope_uuid(&format!("0::/not-fleet-{id}.scope")), None);
        state.update(&path, tag("self", 1, scope)).unwrap();
        assert!(stale.update(&path, tag("self", 2, None)).is_err());
        state.update(&path, tag("peer", 1, None)).unwrap();
        let peer = state.tags[1].uuid;
        for kind in Kind::ALL {
            state.update(&path, Change::Link(id, kind, peer)).unwrap();
            assert!(state.update(&path, Change::Link(id, kind, peer)).is_err());
        }
        assert!(state
            .update(&path, Change::Link(peer, Kind::Feeds, peer))
            .is_err());
        assert!(state
            .update(&path, Change::Link(peer, Kind::Feeds, Uuid::new_v4()))
            .is_err());
        state.update(&path, tag("self", 2, None)).unwrap();
        assert_ne!(state.tags[2].uuid, id);
        assert_eq!(Registry::load(&path).unwrap(), state);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        state.update(&path, Change::Untag(id)).unwrap();
        assert!(Registry::load(&path).unwrap().relations.is_empty());
        assert!(state.tag(peer).is_some());
    }
}
