use super::transport::{readable, trusted_dirs, Endpoint, Kind};
use super::Query;
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn executable(path: &Path) -> Option<PathBuf> {
    if !trusted_dirs(path.parent()?) {
        return None;
    }
    let resolved = path.canonicalize().ok()?;
    let meta = fs::metadata(&resolved).ok()?;
    (meta.is_file()
        && meta.mode() & 0o111 != 0
        && meta.mode() & 0o022 == 0
        && (meta.uid() == 0 || meta.uid() == unsafe { libc::geteuid() })
        && trusted_dirs(resolved.parent()?))
    .then_some(resolved)
}

fn command(endpoint: &Endpoint) -> Option<Command> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let mut command = match endpoint.kind {
        Kind::Rex => {
            let binary = executable(&home.join(".local/bin/rex"))
                .or_else(|| executable(Path::new("/usr/bin/rex")))?;
            let mut cmd = Command::new(binary);
            cmd.args(["--autostart=false", "--timeout=600ms", "--server"])
                .arg(format!("unix://{}", endpoint.path.to_str()?));
            cmd
        }
        Kind::Tmux => {
            let mut cmd = Command::new(executable(Path::new("/usr/bin/tmux"))?);
            cmd.args(["-N", "-u", "-S"]).arg(&endpoint.path);
            cmd
        }
        _ => return None,
    };
    // Don't inherit client, session, server, loader or shell overrides.
    command
        .env_clear()
        .env("HOME", home)
        .env("LANG", "C.UTF-8")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    Some(command)
}

fn output(endpoint: &Endpoint, args: &[&str], capture: bool, deadline: Instant) -> Option<Vec<u8>> {
    if Instant::now() >= deadline || !endpoint.current() {
        return None;
    }
    let end = deadline.min(Instant::now() + Duration::from_millis(750));
    let mut child = command(endpoint)?.args(args).spawn().ok()?;
    let result = (|| {
        let mut pipe = child.stdout.take()?;
        let mut buffer = [0u8; 16 * 1024];
        let mut bytes = Vec::new();
        // Rex capture includes scrollback. Drain it without retaining the history.
        let mut left: usize = if capture { 64 << 20 } else { 2 << 20 };
        loop {
            readable(&pipe, end)?;
            let n = pipe.read(&mut buffer).ok()?;
            if n == 0 {
                break;
            }
            left = left.checked_sub(n)?;
            if capture && bytes.len() >= 128 * 1024 {
                bytes.drain(..64 * 1024);
            }
            bytes.extend_from_slice(&buffer[..n]);
        }
        loop {
            if let Some(status) = child.try_wait().ok()? {
                return status.success().then_some(bytes);
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    })();
    if result.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn capture(endpoint: &Endpoint, args: &[&str], deadline: Instant) -> Option<String> {
    let mut bytes = output(endpoint, args, true, deadline)?;
    // A rolling tail can begin partway through a UTF-8 scalar.
    let start = bytes.iter().take_while(|b| **b & 0xc0 == 0x80).count();
    bytes.drain(..start);
    String::from_utf8(bytes).ok()
}

fn label(row: &Value) -> &str {
    row["label"].as_str().unwrap_or_default().trim()
}

fn joined(parent: &str, child: &str) -> String {
    if parent.is_empty() {
        child.to_owned()
    } else if child.is_empty() || parent.split(" · ").any(|part| part == child) {
        parent.to_owned()
    } else {
        format!("{parent} · {child}")
    }
}

fn block_id(block: &Value) -> Option<&str> {
    let id = block["block_id"].as_str()?;
    let uuid = id.strip_prefix("block:")?;
    let full = uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    (full && block["exited"] != true && block["status"] != "exited").then_some(id)
}

pub fn rex(endpoint: &Endpoint, q: &mut Query<'_>) -> Option<String> {
    let deadline = q.deadline;
    // JSON layout is scoped to one session. A refresh needs only the stable IDs,
    // not a second traversal of every window, layer and label.
    if q.wanted.is_some() {
        let ids = || {
            output(
                endpoint,
                &["block", "list", "--all", "--quiet", "--short=false"],
                false,
                deadline,
            )
        };
        let before = ids()?;
        for key in std::str::from_utf8(&before).ok()?.lines() {
            if !key.starts_with("block:") || !q.select(endpoint, key, "", "") {
                continue;
            }
            let text = capture(
                endpoint,
                &["capture", "--block", key, "--format=text", "--trim"],
                deadline,
            )?;
            return std::str::from_utf8(&ids()?)
                .ok()?
                .lines()
                .any(|id| id == key)
                .then_some(text);
        }
        return None;
    }
    let read = |args: &[&str]| {
        serde_json::from_slice::<Value>(&output(endpoint, args, false, deadline)?).ok()
    };
    let inventory = read(&["session", "list", "--json"])?;
    for session in inventory["sessions"].as_array()? {
        if q.done() {
            break;
        }
        let Some(id) = session["session_id"].as_str() else {
            continue;
        };
        let Some(layout) = read(&["window", "list", "--json", "-s", id]) else {
            continue;
        };
        if layout["session_id"] != id {
            continue;
        }
        for window in layout["windows"].as_array().into_iter().flatten() {
            let title = joined(label(session), label(window));
            for layer in window["layers"].as_array().into_iter().flatten() {
                for block in layer["blocks"].as_array().into_iter().flatten() {
                    if let Some(key) = block_id(block) {
                        q.select(endpoint, key, "", &joined(&title, label(block)));
                    }
                }
            }
        }
    }
    None
}

fn pane(row: &str) -> Option<(&str, &str, &str)> {
    let mut fields = row.splitn(4, '\t');
    let key = fields.next()?;
    let number = key.strip_prefix('%')?;
    let pid = fields.next()?;
    if number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
        || pid.parse::<u32>().ok()? == 0
        || fields.next()? != "0"
    {
        return None;
    }
    Some((key, pid, fields.next()?))
}

pub fn tmux(endpoint: &Endpoint, q: &mut Query<'_>) -> Option<String> {
    // The server's %pane_id survives moves; pane_index does not. Strip record
    // separators from names in tmux before interpreting any rows.
    const FORMAT: &str = "#{pane_id}\t#{pane_pid}\t#{pane_dead}\t#{s/[\t\r\n]/_/g:session_name} · #{s/[\t\r\n]/_/g:window_name}";
    let deadline = q.deadline;
    let list = || {
        output(
            endpoint,
            &["list-panes", "-a", "-F", FORMAT],
            false,
            deadline,
        )
    };
    let bytes = list()?;
    for (key, pid, title) in std::str::from_utf8(&bytes).ok()?.lines().filter_map(pane) {
        if q.done() {
            break;
        }
        if q.select(endpoint, key, pid, title) {
            let text = capture(endpoint, &["capture-pane", "-p", "-t", key], deadline)?;
            return std::str::from_utf8(&list()?)
                .ok()?
                .lines()
                .filter_map(pane)
                .any(|(k, p, _)| key == k && pid == p)
                .then_some(text);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_labels_positions_and_dead_panes() {
        assert_eq!(pane("%12\t123\t0\tnamed"), Some(("%12", "123", "named")));
        for row in ["12\t1\t0\tx", "%7;kill\t1\t0\tx", "%1\t1\t1\tx"] {
            assert_eq!(pane(row), None);
        }
        for key in ["2", "block:1234", "--all", "logs"] {
            assert_eq!(block_id(&json!({"block_id":key})), None);
        }
        let key = "block:01a10e00-729d-7c38-90f7-d6568611b1c4";
        assert_eq!(block_id(&json!({"block_id":key})), Some(key));
    }
}
