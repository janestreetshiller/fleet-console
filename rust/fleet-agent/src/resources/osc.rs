//! OSC 1.0 messages over a private, length-prefixed Unix stream. One request per
//! connection. No network listener, wildcard routing, bundles or scheduled effects.
use super::*;
use serde_json::{json, Value};
use std::os::unix::{
    fs::FileTypeExt,
    net::{UnixListener, UnixStream},
};
use std::time::Duration;

fn string<'a>(packet: &mut &'a [u8]) -> Result<&'a str> {
    let end = packet
        .iter()
        .position(|&b| b == 0)
        .context("Missing OSC string terminator")?;
    let size = (end + 1).next_multiple_of(4);
    let (field, rest) = packet.split_at_checked(size).context("Short OSC string")?;
    ensure!(field[end..].iter().all(|&b| b == 0), "Invalid OSC padding");
    *packet = rest;
    Ok(std::str::from_utf8(&field[..end])?)
}

fn level(bytes: &[u8]) -> Result<u8> {
    let n = i32::from_be_bytes(bytes.try_into().context("Expected one OSC integer")?);
    ensure!((0..=100).contains(&n), "Expected 1–100 or 0 to restore");
    Ok(n as u8)
}

fn dispatch(agent: &Agent, mut packet: &[u8]) -> Result<Value> {
    let address = string(&mut packet)?;
    let tags = string(&mut packet)?;
    let (tool, args) = match (address, tags) {
        ("/fleet/cpu/inspect", ",") if packet.is_empty() => {
            ("fleet_inspect", json!({"resource":"cpu"}))
        }
        ("/fleet/cpu/inspect", ",i") => (
            "fleet_inspect",
            json!({"resource":"cpu", "cpuPercent":level(packet)?}),
        ),
        ("/fleet/cpu/set", ",sssiT") => {
            let target = string(&mut packet)?;
            let revision = string(&mut packet)?;
            let id = string(&mut packet)?;
            let percent = level(packet)?;
            let mut request = json!({"resource":"cpu", "target":target, "expectedRevision":revision,
                "requestId":id, "confirm":true, "grant":Grant::RestoreCpu});
            if percent != 0 {
                request["grant"] = json!(Grant::LimitCpu);
                request["cpuPercent"] = json!(percent);
            }
            ("fleet_resolve", request)
        }
        ("/fleet/result", ",s") => {
            let id = string(&mut packet)?;
            ensure!(packet.is_empty(), "Unexpected OSC arguments");
            ("fleet_result", json!({"requestId":id}))
        }
        _ => anyhow::bail!("Unsupported OSC address or arguments"),
    };
    adapter::call(agent, tool, args).map_err(anyhow::Error::msg)
}

fn respond(agent: &Agent, mut stream: UnixStream) -> Result<()> {
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let len = u32::from_be_bytes(length) as usize;
    ensure!(
        (8..=4096).contains(&len) && len.is_multiple_of(4),
        "Invalid OSC length"
    );
    let mut packet = [0; 4096];
    stream.read_exact(&mut packet[..len])?;
    let value = dispatch(agent, &packet[..len]).unwrap_or_else(|e| json!({"error":e.to_string()}));
    let mut reply = b"/fleet/reply\0\0\0\0,s\0\0".to_vec();
    serde_json::to_writer(&mut reply, &value)?;
    reply.resize((reply.len() + 1).next_multiple_of(4), 0);
    stream.write_all(&(reply.len() as u32).to_be_bytes())?;
    stream.write_all(&reply)?;
    Ok(())
}

impl Agent {
    pub fn serve_osc(&self) -> Result<()> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join("osc.lock"))?;
        lock.try_lock().context("OSC server already active")?;
        let path = self.root.join("osc.sock");
        if let Ok(m) = path.symlink_metadata() {
            ensure!(
                m.file_type().is_socket() && m.uid() == uid(),
                "Not a Fleet socket"
            );
            fs::remove_file(&path)?;
        }
        // The state directory is owner-only, including during bind.
        let listener = UnixListener::bind(&path)?;
        eprintln!("Fleet OSC: {}", path.display());
        for connection in listener.incoming() {
            // A malformed frame or disconnected client must not stop the listener.
            let _ = respond(self, connection?);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_sets_cannot_reserve_a_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let agent = Agent::private_dir(dir.path().to_owned()).unwrap();
        let mut packet = b"/fleet/cpu/set\0\0,sssiT\0\0job\0rev\0id\0\0".to_vec();
        let start = packet.len();
        for value in [-1_i32, 101] {
            packet.truncate(start);
            packet.extend(value.to_be_bytes());
            assert!(dispatch(&agent, &packet).is_err());
        }
        packet.truncate(start);
        packet.extend(50_i32.to_be_bytes());
        packet.extend([0; 4]);
        assert!(dispatch(&agent, &packet).is_err());
        packet.truncate(start + 4);
        packet[21] = b'F';
        assert!(dispatch(&agent, &packet).is_err());
        assert!(!agent.receipt_path("id").unwrap().exists());
    }
}
