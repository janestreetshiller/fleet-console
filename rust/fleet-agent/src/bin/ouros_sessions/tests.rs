use super::*;
use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::thread;

fn query(wanted: Option<&str>) -> Query<'_> {
    Query {
        wanted,
        rows: Vec::new(),
        deadline: Instant::now() + Duration::from_secs(3),
    }
}

fn socket(kind: Kind) -> (tempfile::TempDir, Endpoint, UnixListener) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("123.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
    (dir, Endpoint::new(path, kind).unwrap(), listener)
}

// Exchange only synthetic frames over an isolated socket, never run discovery.
fn serve(
    listener: UnixListener,
    keeper: bool,
    exchanges: Vec<(Value, Value)>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        for (request, response) in exchanges {
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("expected request: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut bytes = Vec::new();
            if keeper {
                let mut header = [0; 5];
                stream.read_exact(&mut header).unwrap();
                assert_eq!(header[0], 1);
                bytes.resize(
                    u32::from_le_bytes(header[1..].try_into().unwrap()) as usize,
                    0,
                );
                stream.read_exact(&mut bytes).unwrap();
            } else {
                BufReader::new(&stream)
                    .read_until(b'\n', &mut bytes)
                    .unwrap();
            }
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), request);
            let mut body = serde_json::to_vec(&response).unwrap();
            if keeper {
                stream.write_all(&[2]).unwrap();
                stream
                    .write_all(&(body.len() as u32).to_le_bytes())
                    .unwrap();
            } else {
                body.push(b'\n');
            }
            stream.write_all(&body).unwrap();
        }
    })
}

#[test]
fn refuses_shared_redirected_and_replaced_sockets() {
    let (dir, endpoint, _listener) = socket(Kind::Direct);
    let link = dir.path().join("456.sock");
    std::os::unix::fs::symlink(&endpoint.path, &link).unwrap();
    assert!(Endpoint::new(link, Kind::Direct).is_none());
    fs::set_permissions(&endpoint.path, Permissions::from_mode(0o666)).unwrap();
    assert!(Endpoint::new(endpoint.path.clone(), Kind::Direct).is_none());
    fs::remove_file(&endpoint.path).unwrap();
    let _new = UnixListener::bind(&endpoint.path).unwrap();
    fs::set_permissions(&endpoint.path, Permissions::from_mode(0o600)).unwrap();
    assert!(!endpoint.current());
    fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).unwrap();
    assert!(Endpoint::new(endpoint.path.clone(), Kind::Direct).is_none());
}

#[test]
fn direct_list_is_identity_only_and_view_rejects_a_different_window() {
    let (_dir, endpoint, listener) = socket(Kind::Direct);
    let identity = (
        json!({"op":"identity"}),
        json!({"panes":[[1,"b".repeat(32)], [4,"a".repeat(32)]]}),
    );
    let peer = serve(
        listener,
        false,
        vec![
            identity.clone(),
            identity,
            (
                json!({"op":"view", "id":"a".repeat(32)}),
                json!({"id":"b".repeat(32),"text":"wrong"}),
            ),
        ],
    );
    let mut list = query(None);
    assert!(terminal::direct(&endpoint, &mut list).is_none());
    let id = list.rows[1]["id"].as_str().unwrap();
    assert!(hex_id(id, 64));
    assert_ne!(list.rows[0]["id"], id);
    assert_eq!(list.rows[1]["title"], "Terminal 4");
    assert!(terminal::direct(&endpoint, &mut query(Some(id))).is_none());
    peer.join().unwrap();
}

#[test]
fn keeper_skips_exited_threads_and_drops_a_respawn_mid_capture() {
    let (_dir, endpoint, listener) = socket(Kind::Keeper);
    let list = (
        json!({"op":"list"}),
        json!({"ok":true,"version":1,"ids":["old","main"]}),
    );
    let running = |pid: u32| {
        (
            json!({"op":"status","id":"main"}),
            json!({"ok":true,"version":1,"state":{"state":"running","pid":pid}}),
        )
    };
    let peer = serve(
        listener,
        true,
        vec![
            list.clone(),
            (
                json!({"op":"status","id":"old"}),
                json!({"ok":true,"version":1,"state":{"state":"exited","code":0}}),
            ),
            running(12),
            list,
            running(12),
            (
                json!({"op":"capture","id":"main"}),
                json!({"ok":true,"version":1,"text":"other"}),
            ),
            running(13),
        ],
    );
    let mut inventory = query(None);
    assert!(terminal::keeper(&endpoint, &mut inventory).is_none());
    assert_eq!(inventory.rows.len(), 1);
    let id = inventory.rows[0]["id"].as_str().unwrap();
    assert!(terminal::keeper(&endpoint, &mut query(Some(id))).is_none());
    peer.join().unwrap();
}

#[test]
fn omux_uses_id_not_label_and_preserves_cell_spacing() {
    let (_dir, endpoint, listener) = socket(Kind::Omux);
    let list = (
        json!({"v":1,"id":"session.list","op":"session.list","args":{}}),
        json!({"v":1,"id":"session.list","ok":true,"data":{"sessions":[{"id":"stable","status":"Running","created_at":"2026-01-01T00:00:00Z","name":"work"}]}}),
    );
    let peer = serve(
        listener,
        false,
        vec![
            list.clone(),
            list.clone(),
            (
                json!({"v":1,"id":"session.capture","op":"session.capture","args":{"session":"stable"}}),
                json!({"v":1,"id":"session.capture","ok":true,"data":{"cells":[[{"c":"界","w":true},{"c":""},{"c":"b"}],[],[{"c":"c"}]]}}),
            ),
            list,
        ],
    );
    let mut inventory = query(None);
    assert!(terminal::omp(&endpoint, &mut inventory).is_none());
    let id = inventory.rows[0]["id"].as_str().unwrap();
    assert_eq!(
        terminal::omp(&endpoint, &mut query(Some(id))).as_deref(),
        Some("界 b\n\nc\n")
    );
    peer.join().unwrap();
}

#[test]
fn inventory_is_bounded_and_a_rename_does_not_retarget_the_selection() {
    let (_dir, endpoint, _listener) = socket(Kind::Tmux);
    let mut inventory = query(None);
    let long_title = "𠮷".repeat(512);
    for n in 0..100 {
        inventory.select(&endpoint, &format!("%{n}"), "42", &long_title);
    }
    assert_eq!(inventory.rows.len(), ROWS);
    let id = inventory.rows[0]["id"].as_str().unwrap();
    let mut view = query(Some(id));
    assert!(view.select(&endpoint, "%0", "42", "new name"));
    assert!(!view.select(&endpoint, "%1", "42", &long_title));
    assert!(!view.select(&endpoint, "%0", "43", &long_title));
    assert!(
        serde_json::to_vec(&json!({"sessions":inventory.rows}))
            .unwrap()
            .len()
            < MAX_JSON
    );
}

#[test]
fn bounded_json_keeps_the_latest_unicode_without_terminal_controls() {
    let id = "a".repeat(64);
    assert!(!hex_id(&id.to_uppercase(), 64));
    assert!(!hex_id(&id[..63], 64));
    let tail = "\x1b]52;c;hidden\x1b\\\x1b[31mend\x1b[0m\r\n\u{202e}界";
    let response = snapshot(&id, &format!("{}{tail}", "界\t\n\"\\".repeat(MAX_JSON)));
    let text = response["text"].as_str().unwrap();
    assert!(text.ends_with("end\n界"));
    assert!(!text.contains("hidden"));
    assert!(serde_json::to_vec(&response).unwrap().len() < MAX_JSON);
}
