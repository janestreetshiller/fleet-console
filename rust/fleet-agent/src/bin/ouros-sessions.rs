//! One-shot, read-only session inventory or snapshot. Never cache a target or its contents.
#[path = "ouros_sessions/multiplexers.rs"]
mod multiplexers;
#[path = "ouros_sessions/terminal.rs"]
mod terminal;
#[path = "ouros_sessions/transport.rs"]
mod transport;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use transport::{Endpoint, Kind};

const ROWS: usize = 64;
const MAX_JSON: usize = 48_000;

fn hex_id(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// The providers return rendered text, not a VT stream. Discard any remaining
// control sequences (including OSC payloads), not just the escape byte.
fn plain(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(mut c) = chars.next() {
        if c == '\x1b' {
            while matches!(chars.peek().copied(), Some(' '..='/')) {
                chars.next();
            }
            c = match chars.next() {
                Some('[') => '\u{9b}',
                Some(']' | 'P' | 'X' | '^' | '_') => '\u{9d}',
                _ => continue,
            };
        }
        match c {
            '\u{9b}' => {
                chars.find(|ch| ('@'..='~').contains(ch));
            }
            '\u{90}' | '\u{98}' | '\u{9d}'..='\u{9f}' => {
                while let Some(ch) = chars.next() {
                    if matches!(ch, '\x07' | '\u{9c}')
                        || (ch == '\x1b' && chars.next_if_eq(&'\\').is_some())
                    {
                        break;
                    }
                }
            }
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => (),
            _ if !c.is_control() => out.push(c),
            _ => (),
        }
    }
    out
}

fn title(name: &str) -> String {
    let clean = plain(name);
    let name = clean.trim();
    if name.is_empty() {
        return "Terminal".into();
    }
    name.chars()
        .take(96)
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect()
}

fn snapshot(id: &str, text: &str) -> Value {
    let text = plain(text);
    let text = text.trim_end();
    // Keep the latest complete UTF-8 scalars. After cleaning, only these four
    // characters expand in JSON. Leave space for the calling protocol's envelope.
    let mut budget = MAX_JSON - 1024;
    let mut start = text.len();
    for (offset, c) in text.char_indices().rev() {
        let size = if matches!(c, '\n' | '\t' | '"' | '\\') {
            2
        } else {
            c.len_utf8()
        };
        if size > budget {
            break;
        }
        start = offset;
        budget -= size;
    }
    json!({"id": id, "text": &text[start..]})
}

struct Query<'a> {
    wanted: Option<&'a str>,
    rows: Vec<Value>,
    deadline: Instant,
}

impl Query<'_> {
    fn done(&self) -> bool {
        self.rows.len() >= ROWS || Instant::now() >= self.deadline
    }

    // Hash prefixes let a refresh skip unrelated servers and keeper status
    // probes. Only the entire generation-bound digest authorizes a capture.
    fn accepts(&self, prefix: &str) -> bool {
        self.wanted.is_none_or(|id| id.starts_with(prefix))
    }

    fn select(&mut self, endpoint: &Endpoint, key: &str, generation: &str, name: &str) -> bool {
        let prefix = endpoint.prefix(key);
        if !self.accepts(&prefix) {
            return false;
        }
        let digest = Sha256::new()
            .chain_update(&prefix)
            .chain_update(key)
            .chain_update([0])
            .chain_update(generation)
            .finalize();
        let id = format!("{prefix}{}", &format!("{digest:x}")[..32]);
        if let Some(wanted) = self.wanted {
            return id == wanted;
        }
        if !self.done() && !self.rows.iter().any(|row| row["id"] == id) {
            self.rows
                .push(json!({"id":id, "source":endpoint.kind.source(), "title":title(name)}));
        }
        false
    }
}

fn run(wanted: Option<&str>) -> Option<Value> {
    let mut query = Query {
        wanted,
        rows: Vec::new(),
        deadline: Instant::now() + Duration::from_secs(2),
    };
    for endpoint in transport::discover() {
        if query.done() {
            break;
        }
        if !query.accepts(&endpoint.route) {
            continue;
        }
        let text = match endpoint.kind {
            Kind::Direct => terminal::direct(&endpoint, &mut query),
            Kind::Keeper => terminal::keeper(&endpoint, &mut query),
            Kind::Omp | Kind::Omux => terminal::omp(&endpoint, &mut query),
            Kind::Rex => multiplexers::rex(&endpoint, &mut query),
            Kind::Tmux => multiplexers::tmux(&endpoint, &mut query),
        };
        if let Some(text) = text {
            let id = wanted?;
            return endpoint.current().then(|| snapshot(id, &text));
        }
    }
    wanted.is_none().then(|| json!({"sessions":query.rows}))
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (op, arg) = (args.next(), args.next());
    let wanted = match (
        op.as_deref().and_then(|s| s.to_str()),
        arg.as_deref(),
        args.next(),
    ) {
        (Some("list"), None, None) => None,
        (Some("view"), Some(id), None) if id.to_str().is_some_and(|s| hex_id(s, 64)) => id.to_str(),
        _ => return ExitCode::from(2),
    };
    let Some(mut bytes) = run(wanted).and_then(|v| serde_json::to_vec(&v).ok()) else {
        return ExitCode::FAILURE;
    };
    bytes.push(b'\n');
    if bytes.len() <= MAX_JSON && io::stdout().lock().write_all(&bytes).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
#[path = "ouros_sessions/tests.rs"]
mod tests;
