use super::{hex_id, transport::Endpoint, Query};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::time::Instant;

fn call<T: DeserializeOwned>(endpoint: &Endpoint, deadline: Instant, body: Value) -> Option<T> {
    let bytes = endpoint.request(serde_json::to_vec(&body).ok()?, deadline)?;
    serde_json::from_slice(&bytes).ok()
}

pub fn direct(endpoint: &Endpoint, q: &mut Query<'_>) -> Option<String> {
    #[derive(Deserialize)]
    struct Identity {
        panes: Vec<(u64, String)>,
    }
    #[derive(Deserialize)]
    struct View {
        id: String,
        text: String,
    }
    let identity: Identity = call(endpoint, q.deadline, json!({"op":"identity"}))?;
    for (number, id) in &identity.panes {
        if !hex_id(id, 32) || !q.select(endpoint, id, "", &format!("Terminal {number}")) {
            continue;
        }
        let view: View = call(endpoint, q.deadline, json!({"op":"view", "id":id}))?;
        return (view.id == *id).then_some(view.text);
    }
    None
}

fn keeper_call(endpoint: &Endpoint, deadline: Instant, request: Value) -> Option<Value> {
    let reply: Value = call(endpoint, deadline, request)?;
    (reply["version"] == 1 && reply["ok"] == true).then_some(reply)
}

fn running_pid(endpoint: &Endpoint, deadline: Instant, key: &str) -> Option<u64> {
    let status = keeper_call(endpoint, deadline, json!({"op":"status", "id":key}))?;
    let state = &status["state"];
    let pid = state["pid"].as_u64()?;
    (state["state"] == "running" && pid > 0).then_some(pid)
}

pub fn keeper(endpoint: &Endpoint, q: &mut Query<'_>) -> Option<String> {
    // List also contains exited sessions restored from disk. Status is the
    // non-capturing way to distinguish these and detect a respawn of "main".
    let list = keeper_call(endpoint, q.deadline, json!({"op":"list"}))?;
    for key in list["ids"].as_array()?.iter().filter_map(Value::as_str) {
        if q.done() {
            break;
        }
        if key.is_empty()
            || key.len() > 256
            || (q.wanted.is_some() && !q.accepts(&endpoint.prefix(key)))
        {
            continue;
        }
        let Some(pid) = running_pid(endpoint, q.deadline, key) else {
            continue;
        };
        let title = if key.starts_with("agent-") {
            "Agent"
        } else if key.starts_with("shell-") {
            "Shell"
        } else if key == "main" || key.contains('/') {
            "Terminal"
        } else {
            key
        };
        if q.select(endpoint, key, &pid.to_string(), title) {
            let mut capture = keeper_call(endpoint, q.deadline, json!({"op":"capture", "id":key}))?;
            if running_pid(endpoint, q.deadline, key)? != pid {
                return None;
            }
            if let Value::String(text) = capture["text"].take() {
                return Some(text);
            }
            return None;
        }
    }
    None
}

#[derive(Deserialize)]
struct Reply<T> {
    v: u32,
    id: String,
    ok: bool,
    error: Option<Value>,
    data: T,
}

fn omp_call<T: DeserializeOwned>(
    endpoint: &Endpoint,
    deadline: Instant,
    op: &str,
    args: Value,
) -> Option<T> {
    // Each connection carries exactly one request and one correlated reply.
    let body = json!({"v":1, "op":op, "id":op, "args":args});
    let reply: Reply<T> = call(endpoint, deadline, body)?;
    (reply.v == 1 && reply.id == op && reply.ok && reply.error.is_none()).then_some(reply.data)
}

#[derive(Deserialize)]
struct Session {
    id: String,
    name: String,
    status: String,
    created_at: String,
}

#[derive(Deserialize)]
struct List {
    sessions: Vec<Session>,
}

#[derive(Deserialize)]
struct Cell {
    c: String,
}

#[derive(Deserialize)]
struct Screen {
    cells: Vec<Vec<Cell>>,
}

impl Screen {
    fn text(self) -> String {
        let mut text = String::new();
        for row in self.cells {
            for cell in row {
                // OMUX omits wide continuations, but sends interior blanks as "".
                if cell.c.is_empty() {
                    text.push(' ');
                } else {
                    text.push_str(&cell.c);
                }
            }
            text.push('\n');
        }
        text
    }
}

pub fn omp(endpoint: &Endpoint, q: &mut Query<'_>) -> Option<String> {
    let deadline = q.deadline;
    let list = || omp_call::<List>(endpoint, deadline, "session.list", json!({}));
    let live = |s: &Session| {
        matches!(
            s.status.as_str(),
            "Running" | "Paused" | "Disconnected" | "Starting"
        )
    };
    for session in list()?.sessions.into_iter().filter(live) {
        if q.done() {
            break;
        }
        let key = &session.id;
        if key.is_empty() || key.len() > 256 || session.created_at.is_empty() {
            continue;
        }
        if q.select(endpoint, key, &session.created_at, &session.name) {
            let screen: Screen = omp_call(
                endpoint,
                q.deadline,
                "session.capture",
                json!({"session":key}),
            )?;
            // OMUX also resolves names when an ID disappears. Never return a
            // capture unless the original ID and creation time still exist.
            return list()?
                .sessions
                .iter()
                .any(|s| live(s) && s.id == *key && s.created_at == session.created_at)
                .then(|| screen.text());
        }
    }
    None
}
