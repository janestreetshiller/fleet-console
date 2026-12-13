//! Immutable, content-addressed process captures. Only the expanded, byte-for-byte
//! verified working copy is disposable. No caller supplies a filesystem path.
use super::*;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde_json::{json, Value};

const MAX: u64 = 8 * 1024 * 1024;
const CACHE: &str = "processes.json";

fn bounded(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX, "Capture exceeds 8 MiB");
    Ok(bytes)
}

fn version(file: &File) -> Result<String> {
    let m = file.metadata()?;
    Ok(format!(
        "{}:{}:{}:{}:{}:{}",
        m.uid(),
        m.dev(),
        m.ino(),
        m.len(),
        m.ctime(),
        m.ctime_nsec()
    ))
}

struct CopyState {
    hash: String,
    source: Vec<u8>,
    expanded: bool,
    revision: String,
}

impl Agent {
    pub fn capture(&self) -> Result<Value> {
        let rows = activity::processes();
        ensure!(!rows.is_empty(), "No processes visible");
        let data = serde_json::to_vec_pretty(
            &json!({"sampleMs":now().as_millis() as u64,"processes":rows,
                "freeBytes":activity::volume(&self.root).map(|v|v.0)}),
        )?;
        ensure!(data.len() as u64 <= MAX, "Capture exceeds 8 MiB");
        let hash = digest(&data);
        let mut zip = GzEncoder::new(Vec::new(), Compression::fast());
        zip.write_all(&data)?;
        let archive = self.root.join(format!("{hash}.json.gz"));
        let _lock = self.lock()?;
        let cache = self.root.join(CACHE);
        ensure!(!cache.try_exists()?,"Remove the verified working copy before taking another capture. Archives are retained.");
        save(&self.root, &archive, &zip.finish()?, false)?;
        ensure!(
            bounded(GzDecoder::new(private(&archive)?))? == data,
            "Archive verification failed"
        );
        save(&self.root, &self.root.join("latest"), hash.as_bytes(), true)?;
        save(&self.root, &cache, &data, false)?;
        Ok(json!({"archive":archive,"sha256":hash,"workingCopy":cache,"bytes":data.len()}))
    }

    fn copy_state(&self) -> Result<CopyState> {
        let hash = String::from_utf8(bounded(private(&self.root.join("latest"))?.take(65))?)?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid capture identity"
        );
        let archive = private(&self.root.join(format!("{hash}.json.gz")))?;
        let original = version(&archive)?;
        let source = bounded(GzDecoder::new(archive.take(MAX + 65536)))?;
        ensure!(
            digest(&source) == hash,
            "Archive digest mismatch. The working copy is protected."
        );
        let cache = self.root.join(CACHE);
        let expanded = cache.try_exists()?;
        let mut revision = format!("{hash}:{original}");
        if expanded {
            let file = private(&cache)?;
            revision.push_str(&version(&file)?);
            ensure!(
                bounded(file)? == source,
                "Working copy differs from the archive. No permission to remove it."
            );
        }
        Ok(CopyState {
            hash,
            source,
            expanded,
            revision: digest(revision.as_bytes()),
        })
    }

    pub(super) fn storage(&self) -> Result<Issue> {
        let disk = activity::volume(&self.root);
        let volume = disk
            .map(|(available, total)| {
                format!(
                    "{:.1} GB free of {:.1} GB",
                    available as f64 / 1e9,
                    total as f64 / 1e9
                )
            })
            .unwrap_or_else(|| "Volume reading unavailable".into());
        if !self.root.join("latest").try_exists()? {
            return Ok(Issue {
                resource: Resource::Storage,
                title: "Fleet capture storage".into(),
                reading: volume,
                cause: "No expanded process capture on this volume.".into(),
                effect: "Read only. Fleet can only remove a copy it can rebuild from its archive."
                    .into(),
                preview: None,
            });
        }
        let state = self.copy_state()?;
        let (grant, effect) = if state.expanded {
            (
                Grant::DropCache,
                "Remove only the expanded copy. Keep the original gzip archive for recovery.",
            )
        } else {
            (
                Grant::RestoreCache,
                "Rebuild the expanded copy from the verified archive.",
            )
        };
        #[derive(serde::Deserialize)]
        struct Baseline {
            #[serde(rename = "freeBytes")]
            free: Option<u64>,
        }
        let growth = serde_json::from_slice::<Baseline>(&state.source)
            .ok()
            .and_then(|b| b.free)
            .zip(disk)
            .map(|(then, (free, _))| {
                format!(
                    " · {:.1} MiB {} used since capture",
                    then.abs_diff(free) as f64 / 1048576.,
                    if free <= then { "more" } else { "less" }
                )
            })
            .unwrap_or_default();
        Ok(Issue {
            resource: Resource::Storage,
            title: format!("Process capture · {}", &state.hash[..12]),
            reading: format!(
                "{} B cached",
                if state.expanded {
                    state.source.len()
                } else {
                    0
                }
            ),
            cause: format!(
                "{volume}{growth}. The archive can rebuild all {} bytes.",
                state.source.len()
            ),
            effect: effect.into(),
            preview: Some(preview(
                Resource::Storage,
                state.hash,
                state.revision,
                grant,
            )),
        })
    }

    pub(super) fn change_cache(&self, r: &Request) -> Result<String> {
        let state = self.copy_state()?;
        ensure!(
            state.hash == r.target && state.revision == r.expected_revision,
            "Capture changed during verification"
        );
        let cache = self.root.join(CACHE);
        match (state.expanded, r.grant) {
            (true, Grant::DropCache) => {
                // Take the name out of circulation before the final byte check.
                // A concurrent replacement must never be unlinked at the public name.
                let recovery = tempfile::Builder::new()
                    .prefix("recovery-")
                    .tempdir_in(&self.root)?
                    .keep();
                let staged = recovery.join(CACHE);
                fs::rename(&cache, &staged)?;
                let verified = private(&staged)
                    .and_then(bounded)
                    .is_ok_and(|bytes| bytes == state.source)
                    && self
                        .copy_state()
                        .is_ok_and(|s| !s.expanded && s.hash == state.hash);
                ensure!(
                    verified,
                    "Capture changed. Preserved the working file at {}",
                    staged.display()
                );
                fs::remove_file(staged)?;
                fs::remove_dir(recovery)?;
            }
            (false, Grant::RestoreCache) => save(&self.root, &cache, &state.source, false)?,
            _ => anyhow::bail!("Invalid cache grant"),
        }
        let after = self
            .copy_state()
            .context("Change attempted; archive readback failed")?;
        ensure!(
            after.hash == state.hash && after.expanded != state.expanded,
            "Cache state not verified"
        );
        Ok(format!(
            "{} B cached",
            if after.expanded {
                after.source.len()
            } else {
                0
            }
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_or_changed_working_copy_never_removes_data() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = Agent {
            root: tmp.path().to_owned(),
        };
        let original = b"private sample";
        let hash = digest(original);
        let mut zip = GzEncoder::new(Vec::new(), Compression::fast());
        zip.write_all(original).unwrap();
        let put = |name: &str, data: &[u8]| {
            save(tmp.path(), &tmp.path().join(name), data, false).unwrap()
        };
        put("latest", hash.as_bytes());
        put(&format!("{hash}.json.gz"), &zip.finish().unwrap());
        put(CACHE, original);
        let mut request = agent.storage().unwrap().preview.unwrap();
        request.confirm = true;
        let receipt = agent
            .execute(request.clone(), &AtomicBool::new(true))
            .unwrap();
        assert_eq!(receipt.status, "cancelled");
        assert_eq!(agent.resolve(request.clone()).unwrap().status, "cancelled");
        assert_eq!(fs::read(tmp.path().join(CACHE)).unwrap(), original);
        request.request_id = "changed".into();
        fs::write(tmp.path().join(CACHE), b"not regenerable").unwrap();
        assert_eq!(agent.resolve(request).unwrap().status, "failed");
        assert_eq!(
            fs::read(tmp.path().join(CACHE)).unwrap(),
            b"not regenerable"
        );
    }
}
