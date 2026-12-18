use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Keeper,
    Direct,
    Omp,
    Omux,
    Rex,
    Tmux,
}

impl Kind {
    pub fn source(self) -> &'static str {
        match self {
            Self::Keeper | Self::Direct => "Termin8",
            Self::Omp => "OMP",
            Self::Omux => "OMUX",
            Self::Rex => "Rex",
            Self::Tmux => "tmux",
        }
    }
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

// No redirects through symlinked or writable ancestors. A sticky root-owned
// /tmp is safe only above a directory owned by this user.
pub fn trusted_dirs(dir: &Path) -> bool {
    dir.is_absolute()
        && !dir.components().any(|c| c == Component::ParentDir)
        && dir.ancestors().all(|p| {
            fs::symlink_metadata(p).is_ok_and(|m| {
                m.is_dir()
                    && (m.uid() == uid() || m.uid() == 0)
                    && (m.mode() & 0o022 == 0 || (m.uid() == 0 && m.mode() & 0o1000 != 0))
            })
        })
}

fn private_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.uid() == uid() && m.mode() & 0o077 == 0)
        && trusted_dirs(dir)
}

#[derive(PartialEq, Eq)]
struct Stamp(u64, u64, i64, i64);

fn stamp(path: &Path, kind: Kind) -> Option<Stamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    let parent = path.parent()?;
    // tmux normally creates a 0660 socket *inside* its private 0700 directory.
    let forbidden = if kind == Kind::Tmux { 0o007 } else { 0o077 };
    if !meta.file_type().is_socket() || meta.uid() != uid() || meta.mode() & forbidden != 0 {
        return None;
    }
    if matches!(kind, Kind::Omp | Kind::Omux) {
        if fs::symlink_metadata(parent).ok()?.uid() != uid() || !trusted_dirs(parent) {
            return None;
        }
    } else if !private_dir(parent) {
        return None;
    }
    Some(Stamp(
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

pub struct Endpoint {
    pub path: PathBuf,
    pub kind: Kind,
    pub route: String,
    stamp: Stamp,
}

impl Endpoint {
    pub fn new(path: PathBuf, kind: Kind) -> Option<Self> {
        let stamp = stamp(&path, kind)?;
        let key = format!(
            "ouros-sessions:v1:{kind:?}:{}:{}:{}:{}",
            stamp.0, stamp.1, stamp.2, stamp.3
        );
        let route = format!("{:x}", Sha256::digest(key))[..16].to_owned();
        Some(Self {
            path,
            kind,
            route,
            stamp,
        })
    }

    pub fn prefix(&self, key: &str) -> String {
        let hash = Sha256::digest(key);
        format!("{}{}", self.route, &format!("{hash:x}")[..16])
    }

    pub fn current(&self) -> bool {
        stamp(&self.path, self.kind).is_some_and(|s| self.stamp == s)
    }

    pub fn request(&self, mut request: Vec<u8>, deadline: Instant) -> Option<Vec<u8>> {
        let end = deadline.min(Instant::now() + Duration::from_millis(400));
        let mut stream = connect(&self.path, end)?;
        if !self.current() {
            return None;
        }
        stream
            .set_write_timeout(Some(end.checked_duration_since(Instant::now())?))
            .ok()?;
        if self.kind == Kind::Keeper {
            let mut header = [1u8; 5];
            header[1..].copy_from_slice(&(request.len() as u32).to_le_bytes());
            stream.write_all(&header).ok()?;
            stream.write_all(&request).ok()?;
            let mut header = [0; 5];
            read_exact(&mut stream, &mut header, end)?;
            let len = u32::from_le_bytes(header[1..].try_into().ok()?) as usize;
            if header[0] != 2 || len > 1 << 20 {
                return None;
            }
            let mut body = vec![0; len];
            read_exact(&mut stream, &mut body, end)?;
            return Some(body);
        }
        request.push(b'\n');
        stream.write_all(&request).ok()?;
        let mut body = Vec::new();
        let mut buffer = [0u8; 8192];
        let limit = if self.kind == Kind::Direct {
            1 << 20
        } else {
            8 << 20
        };
        loop {
            readable(&stream, end)?;
            let n = stream.read(&mut buffer).ok()?;
            if n == 0 || body.len() + n > limit {
                return None;
            }
            if let Some(i) = buffer[..n].iter().position(|&b| b == b'\n') {
                body.extend_from_slice(&buffer[..i]);
                return Some(body);
            }
            body.extend_from_slice(&buffer[..n]);
        }
    }
}

fn read_exact(stream: &mut UnixStream, mut bytes: &mut [u8], end: Instant) -> Option<()> {
    while !bytes.is_empty() {
        readable(stream, end)?;
        let n = stream.read(bytes).ok()?;
        if n == 0 {
            return None;
        }
        bytes = &mut bytes[n..];
    }
    Some(())
}

pub fn readable(fd: &impl AsRawFd, end: Instant) -> Option<()> {
    let left = end.checked_duration_since(Instant::now())?;
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis().max(1) as i32) };
    (ready > 0 && poll.revents & (libc::POLLIN | libc::POLLHUP) != 0).then_some(())
}

// A blocking UnixStream::connect can hang indefinitely on a full listen queue.
fn connect(path: &Path, end: Instant) -> Option<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() || Instant::now() >= end {
        return None;
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as _;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return None;
    }
    // Take sole ownership immediately so every failure below closes the fd.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    stream.set_nonblocking(true).ok()?;
    let result = unsafe {
        libc::connect(
            fd,
            std::ptr::addr_of!(addr).cast(),
            std::mem::size_of_val(&addr) as _,
        )
    };
    if result != 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                std::ptr::addr_of_mut!(peer).cast(),
                &mut size,
            )
        };
        if rc != 0 || peer.uid != uid() {
            return None;
        }
    }
    stream.set_nonblocking(false).ok()?;
    Some(stream)
}

fn sockets(dir: &Path, kind: Kind, paths: &mut Vec<(PathBuf, Kind)>) {
    if !private_dir(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let start = paths.len();
    for entry in entries.take(2048).flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_socket()) {
            continue;
        }
        let name = entry.file_name();
        if kind == Kind::Direct
            && !name
                .to_str()
                .and_then(|n| n.strip_suffix(".sock"))
                .is_some_and(|s| {
                    s.bytes().all(|b| b.is_ascii_digit())
                        && s.parse::<u32>().is_ok_and(|pid| pid > 0)
                })
        {
            continue;
        }
        paths.push((entry.path(), kind));
    }
    paths[start..].sort_unstable_by(|a, b| a.0.cmp(&b.0));
    paths.truncate(start + 128);
}

pub fn discover() -> impl Iterator<Item = Endpoint> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let mut paths = Vec::new();
    let mut runtimes = vec![PathBuf::from(format!("/run/user/{}", uid()))];
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if runtime != runtimes[0] {
            runtimes.insert(0, runtime);
        }
    }
    runtimes.retain(|p| private_dir(p));
    for runtime in &runtimes {
        sockets(&runtime.join("termin8/views"), Kind::Direct, &mut paths);
        sockets(&runtime.join("termin8/run"), Kind::Keeper, &mut paths);
    }
    if let Some(home) = &home {
        sockets(&home.join(".termin8/run"), Kind::Keeper, &mut paths);
    }
    // Same long-HOME fallback as termin8_core::session::runtime_dir.
    let mut hasher = DefaultHasher::new();
    home.hash(&mut hasher);
    let tmp = format!("/tmp/termin8-{}-{:08x}", uid(), hasher.finish() as u32);
    sockets(Path::new(&tmp), Kind::Keeper, &mut paths);
    for (key, kind) in [("OMP_SOCKET", Kind::Omp), ("OMUX_SOCKET", Kind::Omux)] {
        if let Some(path) = env::var_os(key) {
            paths.push((path.into(), kind));
        }
    }
    for root in runtimes
        .iter()
        .cloned()
        .chain(home.iter().map(|p| p.join(".local/state")))
    {
        for (name, kind) in [
            ("ouros/omp.sock", Kind::Omp),
            ("ouros/omux.sock", Kind::Omux),
            ("omux/omux.sock", Kind::Omux),
            ("ouros-omux/omux.sock", Kind::Omux),
            ("ouros-omux/omp.sock", Kind::Omp),
        ] {
            paths.push((root.join(name), kind));
        }
    }
    for runtime in &runtimes {
        paths.push((runtime.join("rex/server.sock"), Kind::Rex));
    }
    if let Some(dir) = env::var_os("REX_RUNTIME_DIR") {
        paths.push((PathBuf::from(dir).join("server.sock"), Kind::Rex));
    }
    for tmp in env::var_os("TMUX_TMPDIR")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/tmp")])
    {
        sockets(&tmp.join(format!("tmux-{}", uid())), Kind::Tmux, &mut paths);
    }
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(move |(path, _)| seen.insert(path.clone()))
        .filter_map(|(path, kind)| Endpoint::new(path, kind))
}
