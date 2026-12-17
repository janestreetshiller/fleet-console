use serde::de::{self, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct ConfigPath {
    file: PathBuf,
    logs: PathBuf,
}

impl ConfigPath {
    pub(crate) fn detect() -> Self {
        if let Some(root) = std::env::var_os(fleet_proto::STATE_ROOT_VARIABLE).filter(|v| !v.is_empty()) {
            return Self::library(Path::new(&root));
        }
        let home = std::env::home_dir().unwrap_or_default();
        if cfg!(target_os = "macos") {
            return Self::library(&home);
        }
        let state = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join(".local/state"), PathBuf::from)
            .join("fleetconsole");
        Self {
            file: state.join("config.json"),
            logs: state.join("logs"),
        }
    }

    fn library(root: &Path) -> Self {
        Self {
            file: root.join("Library/Application Support/FleetConsole/config.json"),
            logs: root.join("Library/Logs/FleetConsole"),
        }
    }

    pub(crate) fn file(&self) -> &Path {
        &self.file
    }

    pub(crate) fn logs(&self) -> &Path {
        &self.logs
    }

    pub(crate) fn ensure_exists(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.file) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let directory = self.file.parent().expect("config path has a parent");
        DirBuilder::new().recursive(true).mode(0o700).create(directory)?;
        let (temporary, mut file) = loop {
            let temporary = directory.join(format!(
                ".config-{}-{}.tmp",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
            ));
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary) {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let result = (|| {
            let name = sysinfo::System::host_name();
            let mut bytes = serde_json::to_vec_pretty(&InitialConfig {
                devices: [InitialDevice {
                    id: "self",
                    name: name.as_deref().unwrap_or("This Mac"),
                    local_host: "localhost",
                    is_self: true,
                }],
            })?;
            bytes.push(b'\n');
            file.write_all(&bytes)?;
            file.sync_all()?;
            match fs::hard_link(&temporary, &self.file) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                result => result,
            }
        })();
        result.and(fs::remove_file(temporary))
    }
}

#[derive(Serialize)]
struct InitialConfig<'a> {
    devices: [InitialDevice<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitialDevice<'a> {
    id: &'a str,
    name: &'a str,
    local_host: &'a str,
    is_self: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ConfigRead {
    pub config: UiConfig,
    pub error: Option<String>,
}

impl ConfigRead {
    fn unreadable(error: impl fmt::Display) -> Self {
        Self {
            config: UiConfig::default(),
            error: Some(format!("config.json unreadable ({error}); using defaults")),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UiConfig {
    pub sections: Sections,
    pub process_sample: Duration,
    pub network_refresh: Duration,
    pub groups: Vec<GroupDef>,
    pub devices: Vec<DeviceDef>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            sections: Sections::default(),
            process_sample: Duration::from_secs(4),
            network_refresh: Duration::from_secs(20),
            groups: Vec::new(),
            devices: Vec::new(),
        }
    }
}

/// A user-defined process grouping: every process whose name contains one of
/// the patterns (case-insensitive) belongs to the group.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GroupDef {
    pub name: String,
    pub patterns: Vec<String>,
}

/// One known computer. `self` machines answer locally; remote machines are
/// probed over SSH through the read-only `fleet-helper` collector.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DeviceDef {
    pub id: String,
    pub name: String,
    pub local_host: String,
    pub is_self: bool,
    pub ssh_user: Option<String>,
    pub helper: Option<String>,
}

impl UiConfig {
    pub(crate) fn load(path: &Path) -> ConfigRead {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return ConfigRead::default(),
            Err(error) => return ConfigRead::unreadable(error),
        };
        let Object(config) = match serde_json::from_slice::<Object<ConfigFile>>(&bytes) {
            Ok(config) => config,
            Err(error) => return ConfigRead::unreadable(error),
        };
        let config_devices = config
            .devices
            .map(|entries| entries.into_iter().map(DeviceDef::from).collect::<Vec<_>>());
        let Some(Object(ui)) = config.ui else {
            let mut config = Self::default();
            if let Some(devices) = config_devices {
                config.devices = devices;
            }
            return ConfigRead { config, error: None };
        };
        let mut config = Self::default();
        if let Some(Object(sections)) = ui.sections {
            config.sections = sections;
        }
        if let Some(Object(intervals)) = ui.intervals {
            if let Some(seconds) = intervals.process_sample_sec {
                let Ok(interval) = Duration::try_from_secs_f64(seconds.max(2.0)) else {
                    return ConfigRead::unreadable("ui.intervals.processSampleSec is too large");
                };
                config.process_sample = interval;
            }
            if let Some(seconds) = intervals.network_refresh_sec {
                let Ok(interval) = Duration::try_from_secs_f64(seconds.max(5.0)) else {
                    return ConfigRead::unreadable("ui.intervals.networkRefreshSec is too large");
                };
                config.network_refresh = interval;
            }
        }
        if let Some(entries) = ui.groups {
            let mut groups = Vec::with_capacity(entries.len());
            for entry in entries {
                if entry.name.trim().is_empty() {
                    return ConfigRead::unreadable("ui.groups contains an unnamed group");
                }
                groups.push(GroupDef {
                    name: entry.name,
                    patterns: entry
                        .patterns
                        .unwrap_or_default()
                        .into_iter()
                        .map(|pattern| pattern.trim().to_lowercase())
                        .filter(|pattern| !pattern.is_empty())
                        .collect(),
                });
            }
            config.groups = groups;
        }
        if let Some(devices) = config_devices {
            for device in &devices {
                if device.id.trim().is_empty() || device.local_host.trim().is_empty() {
                    return ConfigRead::unreadable("a devices entry lacks id or localHost");
                }
            }
            config.devices = devices;
        }
        ConfigRead { config, error: None }
    }
}

/// Writes `ui.groups` and `devices` back into config.json, preserving every
/// other key. The replacement is atomic (temporary file plus rename) and
/// keeps the owner-only 0600 mode.
pub(crate) fn save_config_edit(
    path: &Path,
    groups: &[GroupDef],
    devices: &[DeviceDef],
) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|error| format!("config.json unreadable: {error}"))?;
    let mut document: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("config.json is not valid JSON: {error}"))?;
    let object = document
        .as_object_mut()
        .ok_or_else(|| "config.json is not a JSON object".to_string())?;
    let ui = object
        .entry("ui")
        .or_insert_with(|| serde_json::Value::Object(Default::default()));
    let ui_object = ui
        .as_object_mut()
        .ok_or_else(|| "config.json ui is not a JSON object".to_string())?;
    ui_object.insert(
        "groups".into(),
        serde_json::Value::Array(
            groups
                .iter()
                .map(|group| {
                    serde_json::json!({
                        "name": group.name,
                        "patterns": group.patterns,
                    })
                })
                .collect(),
        ),
    );
    object.insert(
        "devices".into(),
        serde_json::Value::Array(
            devices
                .iter()
                .map(|device| {
                    let mut value = serde_json::json!({
                        "id": device.id,
                        "name": device.name,
                        "localHost": device.local_host,
                        "isSelf": device.is_self,
                    });
                    let entry = value.as_object_mut().expect("device json is an object");
                    if let Some(user) = &device.ssh_user {
                        entry.insert("sshUser".into(), serde_json::Value::String(user.clone()));
                    }
                    if let Some(helper) = &device.helper {
                        entry.insert("helper".into(), serde_json::Value::String(helper.clone()));
                    }
                    value
                })
                .collect(),
        ),
    );
    let mut serialized = serde_json::to_vec_pretty(&document)
        .map_err(|error| format!("config.json cannot be serialized: {error}"))?;
    serialized.push(b'\n');
    write_atomically(path, &serialized)
}

pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = directory.join(format!(
        ".status-{}-{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
    ));
    let write = (|| {
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|error| format!("temporary config could not be created: {error}"))?;
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| format!("temporary config could not be written: {error}"))?;
        }
        fs::rename(&temporary, path)
            .map_err(|error| format!("config.json could not be replaced: {error}"))
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Sections {
    #[serde(deserialize_with = "section_enabled")]
    pub services: bool,
    #[serde(deserialize_with = "section_enabled")]
    pub agents: bool,
    #[serde(deserialize_with = "section_enabled")]
    pub processes: bool,
    #[serde(deserialize_with = "section_enabled")]
    pub network: bool,
    #[serde(deserialize_with = "section_enabled")]
    pub devices: bool,
    #[serde(deserialize_with = "section_enabled")]
    pub listening: bool,
}

impl Default for Sections {
    fn default() -> Self {
        Self {
            services: true,
            agents: true,
            processes: true,
            network: true,
            devices: true,
            listening: true,
        }
    }
}

fn section_enabled<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

#[derive(Deserialize)]
struct ConfigFile {
    ui: Option<Object<UiFile>>,
    devices: Option<Vec<DeviceEntry>>,
}

#[derive(Deserialize)]
struct UiFile {
    sections: Option<Object<Sections>>,
    intervals: Option<Object<Intervals>>,
    groups: Option<Vec<GroupEntry>>,
}

#[derive(Deserialize)]
struct GroupEntry {
    name: String,
    patterns: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceEntry {
    id: String,
    name: Option<String>,
    local_host: String,
    #[serde(default)]
    is_self: bool,
    ssh_user: Option<String>,
    helper: Option<String>,
}

impl From<DeviceEntry> for DeviceDef {
    fn from(entry: DeviceEntry) -> Self {
        Self {
            id: entry.id,
            name: entry.name.unwrap_or_default(),
            local_host: entry.local_host,
            is_self: entry.is_self,
            ssh_user: entry.ssh_user,
            helper: entry.helper,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Intervals {
    process_sample_sec: Option<f64>,
    network_refresh_sec: Option<f64>,
}

struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "fleet-console-config-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
            ));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_defaults_clamps_intervals_and_rejects_invalid_config() {
        let directory = TestDirectory::new();
        let file = directory.0.join("config.json");
        let defaults = UiConfig::load(&file);
        assert_eq!(defaults.error, None);
        assert_eq!(defaults.config.process_sample, Duration::from_secs(4));
        assert_eq!(defaults.config.network_refresh, Duration::from_secs(20));
        assert_eq!(defaults.config.sections, Sections {
            services: true,
            agents: true,
            processes: true,
            network: true,
            devices: true,
            listening: true,
        });

        fs::write(&file, br#"{
            "ui": {
                "sections": {"agents": false, "network": null, "listening": false},
                "intervals": {"processSampleSec": 0.25, "networkRefreshSec": -1}
            },
            "devices": [{"id": "peer", "localHost": "peer.local"}]
        }"#).unwrap();
        let read = UiConfig::load(&file);
        assert_eq!(read.error, None);
        assert_eq!(read.config.process_sample, Duration::from_secs(2));
        assert_eq!(read.config.network_refresh, Duration::from_secs(5));
        assert_eq!(read.config.sections, Sections {
            agents: false,
            listening: false,
            ..defaults.config.sections.clone()
        });
        assert_eq!(read.config.devices, vec![DeviceDef {
            id: "peer".into(),
            name: String::new(),
            local_host: "peer.local".into(),
            is_self: false,
            ssh_user: None,
            helper: None,
        }]);
        assert_eq!(read.config.groups, Vec::new());

        for invalid in [
            "{",
            "[]",
            r#"{"ui":{"sections":[],"intervals":null}}"#,
            r#"{"ui":{"sections":{"services":"false"}}}"#,
            r#"{"ui":{"intervals":{"processSampleSec":1e100}}}"#,
        ] {
            fs::write(&file, invalid).unwrap();
            let read = UiConfig::load(&file);
            assert_eq!(read.config, defaults.config);
            assert!(read.error.is_some());
        }
    }

    #[test]
    fn create_publishes_private_self_defaults_without_replacing_config() {
        let directory = TestDirectory::new();
        let path = ConfigPath::library(&directory.0);
        assert_eq!(path.file(), directory.0.join("Library/Application Support/FleetConsole/config.json"));
        assert_eq!(path.logs(), directory.0.join("Library/Logs/FleetConsole"));
        std::thread::scope(|scope| {
            let other = scope.spawn(|| path.ensure_exists());
            path.ensure_exists().unwrap();
            other.join().unwrap().unwrap();
        });
        let support = path.file().parent().unwrap();
        assert_eq!(fs::metadata(support).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(path.file()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(support).unwrap().count(), 1);
        let initial = fs::read(path.file()).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&initial).unwrap();
        let devices = json["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0]["id"].as_str(), Some("self"));
        assert_eq!(devices[0]["isSelf"].as_bool(), Some(true));
        assert_eq!(devices[0]["localHost"].as_str(), Some("localhost"));
        let loaded = UiConfig::load(path.file());
        assert_eq!(loaded.error, None);
        assert_eq!(loaded.config.devices.len(), 1);
        assert!(loaded.config.devices[0].is_self);
        assert_eq!(loaded.config.groups, Vec::new());

        for existing in [r#"{"devices":[{"id":"peer"}],"unrelated":{"value":3}}"#, "{"] {
            fs::write(path.file(), existing).unwrap();
            path.ensure_exists().unwrap();
            assert_eq!(fs::read(path.file()).unwrap(), existing.as_bytes());
        }
    }

    #[test]
    fn save_config_edit_round_trips_groups_and_devices() {
        let directory = TestDirectory::new();
        let path = directory.0.join("config.json");
        fs::write(&path, br#"{"devices":[{"id":"self","name":"Self","localHost":"localhost","isSelf":true}],"unrelated":{"value":3}}"#).unwrap();
        let groups = vec![GroupDef {
            name: "Agents".into(),
            patterns: vec!["claude".into(), "codex".into()],
        }];
        let devices = vec![
            DeviceDef {
                id: "self".into(),
                name: "Self".into(),
                local_host: "localhost".into(),
                is_self: true,
                ssh_user: None,
                helper: None,
            },
            DeviceDef {
                id: "station".into(),
                name: "OurStation".into(),
                local_host: "station.tailnet".into(),
                is_self: false,
                ssh_user: Some("ouros-pro".into()),
                helper: Some("/home/ouros-pro/.local/bin/fleet-helper".into()),
            },
        ];
        save_config_edit(&path, &groups, &devices).unwrap();
        let read = UiConfig::load(&path);
        assert_eq!(read.error, None);
        assert_eq!(read.config.groups, groups);
        assert_eq!(read.config.devices, devices);
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["unrelated"]["value"], 3);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let leftovers = fs::read_dir(&directory.0).unwrap().count();
        assert_eq!(leftovers, 1);
    }

    #[test]
    fn invalid_device_entries_are_rejected() {
        let directory = TestDirectory::new();
        let file = directory.0.join("config.json");
        fs::write(&file, br#"{"devices":[{"id":"peer"}]}"#).unwrap();
        let read = UiConfig::load(&file);
        assert!(read.error.is_some());
        assert!(read.config.devices.is_empty());
        fs::write(&file, br#"{"ui":{"groups":[{"patterns":["x"]}]}}"#).unwrap();
        let read = UiConfig::load(&file);
        assert!(read.error.is_some());
    }
}
