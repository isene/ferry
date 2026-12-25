//! The device side: watches the folders, sends what changes here to the
//! relay, and writes what changed on the other devices.
//!
//! It sleeps in one poll() on two things: the connection to the relay and
//! the file watcher. Between changes it wakes only to ping the relay.

use crate::conf::{home, private_dir, Conf};
use crate::crypt::Key;
use crate::proto::{n, pack, plain, rec, s, split_plain, unpack, Head, Rec};
use crate::relay::ws_config;
use crate::watch::{good_path, ignored, Seen, Watch};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tungstenite::{Error as WsError, Message, WebSocket};

/// What ferry knows about a file both this device and the relay have.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub version: u64,
    pub size: u64,
    pub mtime: i64,
    pub hmac: String,
}

/// The synced files of one folder, and how far into the relay's list of
/// changes this device has come.
#[derive(Default)]
pub struct State {
    pub seq: u64,
    pub files: BTreeMap<String, Entry>,
    ids: HashMap<String, String>,
}

impl State {
    pub fn load(p: &Path) -> State {
        let mut st = State::default();
        let Ok(text) = fs::read_to_string(p) else { return st };
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("seq ") {
                st.seq = v.parse().unwrap_or(0);
                continue;
            }
            let f: Vec<&str> = line.splitn(6, '\t').collect();
            if f.len() == 6 {
                let e = Entry {
                    version: f[0].parse().unwrap_or(0),
                    size: f[1].parse().unwrap_or(0),
                    mtime: f[2].parse().unwrap_or(0),
                    hmac: f[3].to_string(),
                    id: f[4].to_string(),
                };
                st.insert(f[5], e);
            }
        }
        st
    }

    pub fn save(&self, p: &Path) -> io::Result<()> {
        let mut out = format!("ferry-state 1\nseq {}\n", self.seq);
        for (path, e) in &self.files {
            out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\n", e.version, e.size, e.mtime, e.hmac, e.id, path));
        }
        let tmp = p.with_extension("tmp");
        fs::write(&tmp, out)?;
        fs::rename(tmp, p)
    }

    pub fn insert(&mut self, path: &str, e: Entry) {
        if let Some(old) = self.files.get(path) {
            self.ids.remove(&old.id);
        }
        self.ids.insert(e.id.clone(), path.to_string());
        self.files.insert(path.to_string(), e);
    }

    pub fn remove(&mut self, path: &str) {
        if let Some(old) = self.files.remove(path) {
            self.ids.remove(&old.id);
        }
    }

    pub fn path_of(&self, id: &str) -> Option<String> {
        self.ids.get(id).cloned()
    }
}

pub fn mtime_ns(m: &Metadata) -> i64 {
    m.mtime() * 1_000_000_000 + m.mtime_nsec()
}

fn state_path(name: &str) -> PathBuf {
    home().join("state").join(name)
}

/// The relay's connection, with or without TLS.
pub enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(t) => t,
            Stream::Tls(t) => t.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(t) => t.read(b),
            Stream::Tls(t) => t.read(b),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(t) => t.write(b),
            Stream::Tls(t) => t.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(t) => t.flush(),
            Stream::Tls(t) => t.flush(),
        }
    }
}

type Ws = WebSocket<Stream>;

fn connect(url: &str) -> Result<Ws, String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err("the relay address must start with wss://".into());
    };
    let hostport = rest.split('/').next().unwrap_or("");
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| "bad port in the relay address")?),
        None => (hostport, if tls { 443 } else { 80 }),
    };
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .next()
        .ok_or(format!("{host}: no address"))?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| e.to_string())?;
    tcp.set_nodelay(true).ok();
    tcp.set_read_timeout(Some(Duration::from_secs(20))).ok();
    let stream = if tls {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
        let conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(|e| e.to_string())?;
        Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
    } else {
        Stream::Plain(tcp)
    };
    let (ws, _) = tungstenite::client::client_with_config(url, stream, Some(ws_config())).map_err(|e| e.to_string())?;
    ws.get_ref().tcp().set_read_timeout(None).ok();
    Ok(ws)
}

fn send(ws: &mut Ws, h: Value, payload: &[u8]) -> Result<(), String> {
    ws.send(Message::Binary(pack(&h, payload))).map_err(|e| e.to_string())
}

/// The name of a conflict copy: `todo (conflict, phone, 2026-12-24 2315).hl`.
pub fn conflict_name(path: &str, device: &str) -> String {
    let (dir, file) = match path.rsplit_once('/') {
        Some((d, f)) => (format!("{d}/"), f),
        None => (String::new(), path),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => (&file[..i], &file[i..]),
        _ => (file, ""),
    };
    let t = crate::stamp();
    format!("{dir}{stem} (conflict, {device}, {:04}-{:02}-{:02} {:02}{:02}){ext}", t.0, t.1, t.2, t.3, t.4)
}

fn aad(fid: &str, id: &str) -> String {
    format!("{fid}/{id}")
}

/// Write a file whole: into a hidden file first, then renamed over, so a
/// reader never sees half of it.
fn write_file(full: &Path, data: &[u8], mtime: i64, mode: u32, tag: &str) -> io::Result<Metadata> {
    let dir = full.parent().ok_or_else(|| io::Error::other("no folder"))?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".ferry-tmp-{tag}"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        let mode = if mode & 0o777 == 0 { 0o644 } else { mode & 0o7777 };
        f.set_permissions(Permissions::from_mode(mode))?;
        f.set_modified(UNIX_EPOCH + Duration::from_nanos(mtime.max(0) as u64))?;
        f.sync_data()?;
    }
    fs::rename(&tmp, full)?;
    fs::symlink_metadata(full)
}

/// Move a file another device deleted into ferry's trash, dated, instead
/// of removing it.
fn trash(folder: &str, root: &Path, rel: &str) {
    let t = crate::stamp();
    let mut dest = home().join("trash").join(folder).join(format!("{:04}-{:02}-{:02}", t.0, t.1, t.2)).join(rel);
    if let Some(d) = dest.parent() {
        let _ = fs::create_dir_all(d);
    }
    let mut i = 1;
    while dest.exists() {
        dest = PathBuf::from(format!("{}.{i}", dest.display()));
        i += 1;
    }
    let src = root.join(rel);
    if fs::rename(&src, &dest).is_err() && fs::copy(&src, &dest).is_ok() {
        let _ = fs::remove_file(&src);
    }
}

/// Empty trash days older than `keep_days`.
fn prune_trash(keep_days: u64) {
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(keep_days * 86400);
    let Ok(folders) = fs::read_dir(home().join("trash")) else { return };
    for f in folders.flatten() {
        for day in fs::read_dir(f.path()).into_iter().flatten().flatten() {
            if day.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) {
                let _ = fs::remove_dir_all(day.path());
            }
        }
    }
}

/// Every file under `rel`, as paths relative to `root`.
fn walk(root: &Path, rel: &str, out: &mut Vec<String>) {
    let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
    let Ok(rd) = fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if ignored(&name) {
            continue;
        }
        let p = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(root, &p, out),
            Ok(t) if t.is_file() => out.push(p),
            _ => {}
        }
    }
}

struct Fold {
    name: String,
    root: PathBuf,
    key: Key,
    fid: String,
    state: State,
    ready: bool,
    full: bool,
    dirty: BTreeSet<String>,
    local: HashMap<String, String>,
    max_seq: u64,
    changed: bool,
}

enum Op {
    Put { path: String, hmac: String, size: u64, mtime: i64 },
    Del { path: String },
    Get,
}

const MAX_GETS: usize = 16;

struct Client {
    conf: Conf,
    folds: Vec<Fold>,
    watch: Watch,
    inflight: HashMap<(usize, String), Op>,
    want: VecDeque<(usize, String, u64)>,
    gets: usize,
    retry: BTreeSet<(usize, String)>,
    deadline: Option<Instant>,
    last_heard: Instant,
    last_save: Instant,
    /// The config file changed: start again with it.
    restart: bool,
    /// A file came into the shared folder: look for folders to join.
    check_join: bool,
}

/// Takes the pid file. Returns false when another ferry already runs.
fn take_pid() -> Result<bool, String> {
    let p = home().join("pid");
    if let Ok(old) = fs::read_to_string(&p) {
        let old = old.trim();
        let alive = fs::read_to_string(format!("/proc/{old}/comm")).is_ok_and(|c| c.trim() == "ferry");
        if alive && old != std::process::id().to_string() {
            return Ok(false);
        }
    }
    fs::write(&p, std::process::id().to_string()).map_err(|e| e.to_string())?;
    Ok(true)
}

/// A folder's key: its own file in ~/.ferry/keys, or made from ~/.ferry/key.
/// A server that should read only some folders gets only their files.
fn folder_key(name: &str) -> Result<Key, String> {
    let own = home().join("keys").join(name);
    if own.exists() {
        return Key::load(&own);
    }
    let p = home().join("key");
    let master = fs::read_to_string(&p).map_err(|_| format!("folder {name}: no key in {} or {}", own.display(), p.display()))?;
    let secret = crate::crypt::folder_secret(&master, name).ok_or(format!("{}: not a ferry key", p.display()))?;
    Key::from_hex(&secret).ok_or("bad key".into())
}

/// `ferry key <folder>`: print one folder's own key, for a device that
/// should sync that folder and read no other. It goes in ~/.ferry/keys/<folder> there.
pub fn print_key(name: Option<&String>) -> Result<(), String> {
    let name = name.ok_or("usage: ferry key <folder>")?;
    let p = home().join("key");
    let master = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    println!("{}", crate::crypt::folder_secret(&master, name).ok_or(format!("{}: not a ferry key", p.display()))?);
    Ok(())
}

/// `ferry`: sync until stopped, starting again when the settings change.
/// With a ferry already running, it shows the folders instead.
pub fn run() -> Result<(), String> {
    if !take_pid()? {
        return status();
    }
    loop {
        run_once()?;
        crate::log("the settings changed: starting again");
    }
}

fn run_once() -> Result<(), String> {
    let mut conf = Conf::load()?;
    if conf.folders.is_empty() {
        return Err("no folders in the settings yet".into());
    }
    private_dir(&home().join("state"))?;
    // With the full key, a device also shares the list of folders, one
    // file per folder, so the others can join a new one by themselves.
    if home().join("key").exists() {
        let shared = home().join("shared");
        private_dir(&shared)?;
        for (name, _) in &conf.folders {
            let f = shared.join(name);
            if !f.exists() {
                fs::write(&f, format!("{name}\n")).map_err(|e| format!("{}: {e}", f.display()))?;
            }
        }
        conf.folders.push((crate::conf::SHARED.to_string(), shared));
    }
    prune_trash(conf.keep_days);
    let mut folds = Vec::new();
    let mut watch = Watch::new()?;
    watch.add_settings(&home());
    for (name, root) in &conf.folders {
        if !root.exists() && !state_path(name).exists() {
            // Never synced here: start it empty.
            fs::create_dir_all(root).map_err(|e| format!("folder {name}: {}: {e}", root.display()))?;
        }
        if !root.is_dir() {
            // Synced before and gone now (a drive not mounted?): an empty
            // folder would send a delete for every file, so leave it alone.
            crate::log(&format!("folder {name}: {} is missing; skipped", root.display()));
            continue;
        }
        watch.add_tree(folds.len(), root, "");
        let mut files = Vec::new();
        walk(root, "", &mut files);
        let key = folder_key(name)?;
        let local = files.into_iter().map(|p| (key.file_id(name, &p), p)).collect();
        folds.push(Fold {
            name: name.clone(),
            root: root.clone(),
            fid: key.folder_id(name),
            key,
            state: State::load(&state_path(name)),
            ready: false,
            full: false,
            dirty: BTreeSet::new(),
            local,
            max_seq: 0,
            changed: false,
        });
    }
    let mut c = Client {
        conf,
        folds,
        watch,
        inflight: HashMap::new(),
        want: VecDeque::new(),
        gets: 0,
        retry: BTreeSet::new(),
        deadline: None,
        last_heard: Instant::now(),
        last_save: Instant::now(),
        restart: false,
        check_join: false,
    };
    crate::log(&format!("ferry {} with {} folders", env!("CARGO_PKG_VERSION"), c.folds.len()));
    let mut backoff = 5;
    loop {
        match connect(&c.conf.relay) {
            Ok(mut ws) => {
                crate::log("connected to the relay");
                backoff = 5;
                if let Err(e) = c.session(&mut ws) {
                    crate::log(&format!("lost the relay: {e}"));
                }
                let _ = ws.close(None);
            }
            Err(e) => crate::log(&format!("cannot reach the relay: {e}")),
        }
        c.save(true);
        if c.restart {
            return Ok(());
        }
        c.reset();
        c.wait(Duration::from_secs(backoff));
        if c.restart {
            c.save(true);
            return Ok(());
        }
        backoff = (backoff * 2).min(600);
    }
}

impl Client {
    /// Join the folders another device added since this one last looked.
    /// The first look only notes what is there: the folders a device
    /// starts with come from its own settings, never from the list.
    fn join_new(&mut self) {
        let Some(fi) = self.folds.iter().position(|f| f.name == crate::conf::SHARED) else { return };
        if !self.folds[fi].ready || self.want.iter().any(|w| w.0 == fi) || self.inflight.keys().any(|k| k.0 == fi) {
            return;
        }
        self.check_join = false;
        let mut listed: Vec<String> = fs::read_dir(&self.folds[fi].root)
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        listed.retain(|n| crate::conf::good_name(n) && n != crate::conf::SHARED);
        let seen_path = home().join("joined");
        let first = !seen_path.exists();
        let mut seen: BTreeSet<String> = fs::read_to_string(&seen_path).unwrap_or_default().lines().map(String::from).collect();
        let fresh: Vec<String> = listed.iter().filter(|n| !seen.contains(*n)).cloned().collect();
        if fresh.is_empty() && !first {
            return;
        }
        seen.extend(listed.iter().cloned());
        let text: String = seen.iter().map(|n| format!("{n}\n")).collect();
        if let Err(e) = fs::write(&seen_path, text) {
            return crate::log(&format!("cannot save the joined folders: {e}"));
        }
        if first {
            return;
        }
        for name in fresh {
            if self.folds.iter().any(|f| f.name == name) {
                continue;
            }
            match &self.conf.new_folders {
                Some(dir) => match crate::conf::add_folder(&name, &dir.join(&name)) {
                    Ok(()) => crate::log(&format!("joined the new folder {name}: {}", dir.join(&name).display())),
                    Err(e) => crate::log(&format!("cannot join the new folder {name}: {e}")),
                },
                None => crate::log(&format!("another device added the folder {name}; to sync it here: ferry add <path> {name}")),
            }
        }
    }

    fn reset(&mut self) {
        self.inflight.clear();
        self.want.clear();
        self.gets = 0;
        for (fi, p) in std::mem::take(&mut self.retry) {
            self.folds[fi].dirty.insert(p);
        }
        for f in &mut self.folds {
            f.ready = false;
        }
    }

    /// Wait before trying the relay again, still taking the watcher's news
    /// so the kernel's queue does not overflow.
    fn wait(&mut self, d: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end && !self.restart {
            let ms = end.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32;
            let mut fds = [libc::pollfd { fd: self.watch.fd, events: libc::POLLIN, revents: 0 }];
            if unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) } > 0 {
                self.read_watch();
            }
        }
    }

    fn read_watch(&mut self) {
        let roots: Vec<PathBuf> = self.folds.iter().map(|f| f.root.clone()).collect();
        let mut seen: Vec<Seen> = Vec::new();
        if self.watch.read(&roots, &mut seen) {
            for f in &mut self.folds {
                f.full = true;
            }
        }
        for s in seen {
            if s.folder == crate::watch::SETTINGS {
                self.restart |= s.path == "config";
            } else {
                self.folds[s.folder].dirty.insert(s.path);
            }
        }
        if self.deadline.is_none() && self.folds.iter().any(|f| !f.dirty.is_empty() || f.full) {
            self.deadline = Some(Instant::now() + Duration::from_millis(400));
        }
    }

    fn session(&mut self, ws: &mut Ws) -> Result<(), String> {
        send(ws, json!({"t": "hello", "token": self.conf.token, "device": self.conf.device, "v": 1}), &[])?;
        for f in &self.folds {
            send(ws, json!({"t": "sub", "folder": f.fid, "since": f.state.seq}), &[])?;
        }
        self.last_heard = Instant::now();
        let every = Duration::from_secs(self.conf.ping_minutes * 60);
        let mut next_ping = Instant::now() + every;
        let mut ping_sent: Option<Instant> = None;
        let sock = ws.get_ref().tcp().as_raw_fd();
        loop {
            self.pump(ws)?;
            self.save(false);
            let mut until = next_ping;
            if let Some(d) = self.deadline {
                until = until.min(d);
            }
            if let Some(p) = ping_sent {
                until = until.min(p + Duration::from_secs(60));
            }
            let ms = until.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32;
            let mut fds = [
                libc::pollfd { fd: sock, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: self.watch.fd, events: libc::POLLIN, revents: 0 },
            ];
            unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
            if fds[0].revents != 0 {
                self.drain(ws)?;
            }
            if fds[1].revents & libc::POLLIN != 0 {
                self.read_watch();
            }
            if self.restart {
                return Ok(());
            }
            if self.check_join {
                self.join_new();
            }
            let now = Instant::now();
            if let Some(p) = ping_sent {
                if self.last_heard >= p {
                    ping_sent = None;
                } else if now >= p + Duration::from_secs(60) {
                    return Err("the relay stopped answering".into());
                }
            }
            if now >= next_ping {
                ws.send(Message::Ping(Vec::new())).map_err(|e| e.to_string())?;
                ping_sent = Some(now);
                next_ping = now + every;
            }
        }
    }

    /// Read everything the relay has sent, without blocking.
    fn drain(&mut self, ws: &mut Ws) -> Result<(), String> {
        ws.get_ref().tcp().set_nonblocking(true).map_err(|e| e.to_string())?;
        let mut got = Vec::new();
        let res = loop {
            match ws.read() {
                Ok(Message::Binary(b)) => {
                    self.last_heard = Instant::now();
                    got.push(b);
                }
                Ok(Message::Close(_)) => break Err("the relay closed the connection".to_string()),
                Ok(_) => self.last_heard = Instant::now(),
                Err(WsError::Io(e)) if e.kind() == ErrorKind::WouldBlock => break Ok(()),
                Err(e) => break Err(e.to_string()),
            }
        };
        ws.get_ref().tcp().set_nonblocking(false).map_err(|e| e.to_string())?;
        for b in got {
            self.handle(&b);
        }
        let _ = ws.flush();
        res
    }

    /// Send what is waiting: file requests first, then what changed here.
    fn pump(&mut self, ws: &mut Ws) -> Result<(), String> {
        while self.gets < MAX_GETS {
            let Some((fi, id, version)) = self.want.pop_front() else { break };
            if self.inflight.contains_key(&(fi, id.clone())) {
                continue;
            }
            let fid = self.folds[fi].fid.clone();
            send(ws, json!({"t": "get", "folder": fid, "file": id, "version": version}), &[])?;
            self.inflight.insert((fi, id), Op::Get);
            self.gets += 1;
        }
        let due = self.deadline.is_some_and(|d| Instant::now() >= d);
        if due {
            self.deadline = None;
        }
        for fi in 0..self.folds.len() {
            if !self.folds[fi].ready {
                continue;
            }
            if self.folds[fi].full {
                self.folds[fi].full = false;
                self.folds[fi].dirty.clear();
                let mut files = Vec::new();
                walk(&self.folds[fi].root, "", &mut files);
                let known: Vec<String> = self.folds[fi].state.files.keys().cloned().collect();
                for p in &files {
                    self.scan_file(ws, fi, p)?;
                }
                let on_disk: BTreeSet<&String> = files.iter().collect();
                for p in known.iter().filter(|p| !on_disk.contains(p)) {
                    self.scan_file(ws, fi, p)?;
                }
            } else if due {
                for p in std::mem::take(&mut self.folds[fi].dirty) {
                    self.scan(ws, fi, &p)?;
                }
            }
        }
        Ok(())
    }

    /// Look at a changed path: a file, a folder, or something now gone.
    fn scan(&mut self, ws: &mut Ws, fi: usize, rel: &str) -> Result<(), String> {
        let full = self.folds[fi].root.join(rel);
        let mut paths: Vec<String> = Vec::new();
        match fs::symlink_metadata(&full) {
            Ok(m) if m.is_dir() => walk(&self.folds[fi].root, rel, &mut paths),
            Ok(m) if m.is_file() => paths.push(rel.to_string()),
            Ok(_) => {}
            Err(_) => {}
        }
        let prefix = format!("{rel}/");
        for p in self.folds[fi].state.files.keys() {
            if (p == rel || p.starts_with(&prefix)) && !paths.contains(p) {
                paths.push(p.clone());
            }
        }
        for p in paths {
            self.scan_file(ws, fi, &p)?;
        }
        Ok(())
    }

    fn scan_file(&mut self, ws: &mut Ws, fi: usize, rel: &str) -> Result<(), String> {
        if !good_path(rel) {
            return Ok(());
        }
        let f = &mut self.folds[fi];
        let id = f.key.file_id(&f.name, rel);
        f.local.insert(id.clone(), rel.to_string());
        if self.inflight.contains_key(&(fi, id.clone())) {
            self.retry.insert((fi, rel.to_string()));
            return Ok(());
        }
        let full = f.root.join(rel);
        match fs::symlink_metadata(&full) {
            Ok(m) if m.is_file() => {
                let (size, mtime) = (m.len(), mtime_ns(&m));
                if f.state.files.get(rel).is_some_and(|e| e.size == size && e.mtime == mtime) {
                    return Ok(());
                }
                if size > crate::MAX_FILE as u64 {
                    crate::log(&format!("{}/{rel}: too big to sync ({} MB)", f.name, size >> 20));
                    return Ok(());
                }
                let data = match fs::read(&full) {
                    Ok(d) => d,
                    Err(e) => {
                        crate::log(&format!("{}/{rel}: {e}", f.name));
                        return Ok(());
                    }
                };
                let hmac = f.key.data_mac(&data);
                if let Some(e) = f.state.files.get_mut(rel) {
                    if e.hmac == hmac {
                        e.size = size;
                        e.mtime = mtime;
                        f.changed = true;
                        return Ok(());
                    }
                }
                let base = f.state.files.get(rel).map(|e| e.version).unwrap_or(0);
                let head = Head { path: rel.to_string(), mtime, mode: m.permissions().mode() & 0o7777 };
                let blob = f.key.seal(&aad(&f.fid, &id), &plain(&head, &data));
                let fid = f.fid.clone();
                send(ws, json!({"t": "put", "folder": fid, "file": id, "base": base, "hmac": hmac, "size": size}), &blob)?;
                self.inflight.insert((fi, id), Op::Put { path: rel.to_string(), hmac, size, mtime });
            }
            Ok(_) => {}
            Err(_) => {
                if let Some(e) = f.state.files.get(rel) {
                    let (id, base, fid) = (e.id.clone(), e.version, f.fid.clone());
                    send(ws, json!({"t": "del", "folder": fid, "file": id, "base": base}), &[])?;
                    self.inflight.insert((fi, id), Op::Del { path: rel.to_string() });
                }
            }
        }
        Ok(())
    }

    fn handle(&mut self, b: &[u8]) {
        let Some((h, payload)) = unpack(b) else { return };
        let t = s(&h, "t");
        let Some(fi) = self.folds.iter().position(|f| f.fid == s(&h, "folder")) else {
            if t == "error" {
                crate::log(&format!("relay says: {}", s(&h, "msg")));
            }
            return;
        };
        match t {
            "change" => {
                if let Some(r) = rec(&h, "rec") {
                    self.on_change(fi, r);
                }
            }
            "uptodate" => {
                let f = &mut self.folds[fi];
                f.max_seq = f.max_seq.max(n(&h, "seq"));
                if !f.ready {
                    f.ready = true;
                    f.full = true;
                }
                self.check_join |= f.name == crate::conf::SHARED;
            }
            "ok" => {
                if let Some(r) = rec(&h, "rec") {
                    self.on_ok(fi, r);
                }
            }
            "conflict" => self.on_conflict(fi, s(&h, "file").to_string(), rec(&h, "rec")),
            "blob" => {
                if let Some(r) = rec(&h, "rec") {
                    self.on_blob(fi, r, payload);
                }
            }
            "error" => {
                crate::log(&format!("relay says about {}: {}", self.folds[fi].name, s(&h, "msg")));
                if let Some(Op::Get) = self.inflight.remove(&(fi, s(&h, "file").to_string())) {
                    self.gets = self.gets.saturating_sub(1);
                }
            }
            _ => {}
        }
        self.requeue();
    }

    /// Paths that changed while a request for them was out are looked at
    /// again once the answer is in.
    fn requeue(&mut self) {
        let ready: Vec<(usize, String)> = self
            .retry
            .iter()
            .filter(|(fi, p)| {
                let f = &self.folds[*fi];
                let id = f.key.file_id(&f.name, p);
                !self.inflight.contains_key(&(*fi, id))
            })
            .cloned()
            .collect();
        for (fi, p) in ready {
            self.retry.remove(&(fi, p.clone()));
            self.folds[fi].dirty.insert(p);
            self.deadline.get_or_insert_with(Instant::now);
        }
    }

    fn on_change(&mut self, fi: usize, r: Rec) {
        let f = &mut self.folds[fi];
        f.max_seq = f.max_seq.max(r.seq);
        f.changed = true;
        if self.inflight.contains_key(&(fi, r.file.clone())) {
            return; // the answer to our own request settles it
        }
        if let Some(path) = f.state.path_of(&r.file) {
            let e = f.state.files[&path].clone();
            if r.version <= e.version {
                return;
            }
            if !r.deleted && r.hmac == e.hmac {
                if let Some(x) = f.state.files.get_mut(&path) {
                    x.version = r.version;
                }
                return;
            }
            if r.deleted {
                let full = f.root.join(&path);
                match fs::symlink_metadata(&full) {
                    Err(_) => f.state.remove(&path),
                    Ok(m) if m.is_file() && m.len() == e.size && mtime_ns(&m) == e.mtime => {
                        trash(&f.name, &f.root, &path);
                        f.state.remove(&path);
                        crate::log(&format!("{}/{path}: deleted by {}, kept in the trash", f.name, r.device));
                    }
                    Ok(_) => {
                        // Changed here since: the change wins over the delete.
                        if let Some(x) = f.state.files.get_mut(&path) {
                            x.version = r.version;
                        }
                        f.dirty.insert(path);
                        self.deadline.get_or_insert_with(Instant::now);
                    }
                }
                return;
            }
            self.want.push_back((fi, r.file, r.version));
            return;
        }
        if r.deleted {
            return;
        }
        if let Some(path) = f.local.get(&r.file).cloned() {
            let full = f.root.join(&path);
            if let (Ok(m), Ok(d)) = (fs::symlink_metadata(&full), fs::read(&full)) {
                if m.is_file() && f.key.data_mac(&d) == r.hmac {
                    let e = Entry { id: r.file, version: r.version, size: m.len(), mtime: mtime_ns(&m), hmac: r.hmac };
                    f.state.insert(&path, e);
                    return;
                }
            }
        }
        self.want.push_back((fi, r.file, r.version));
    }

    fn on_ok(&mut self, fi: usize, r: Rec) {
        let op = self.inflight.remove(&(fi, r.file.clone()));
        let f = &mut self.folds[fi];
        f.changed = true;
        match op {
            Some(Op::Put { path, hmac, size, mtime }) => {
                crate::log(&format!("{}/{path}: sent", f.name));
                f.state.insert(&path, Entry { id: r.file, version: r.version, size, mtime, hmac });
            }
            Some(Op::Del { path }) => {
                crate::log(&format!("{}/{path}: delete sent", f.name));
                f.state.remove(&path)
            }
            _ => {}
        }
    }

    fn on_conflict(&mut self, fi: usize, file: String, cur: Option<Rec>) {
        let op = self.inflight.remove(&(fi, file.clone()));
        let f = &mut self.folds[fi];
        f.changed = true;
        match (op, cur) {
            (Some(Op::Put { path, hmac, size, mtime }), Some(c)) => {
                if c.deleted {
                    // Deleted elsewhere, changed here: send it again on top.
                    let e = Entry { id: file, version: c.version, size: u64::MAX, mtime: 0, hmac: String::new() };
                    f.state.insert(&path, e);
                    f.dirty.insert(path);
                    self.deadline.get_or_insert_with(Instant::now);
                } else if c.hmac == hmac {
                    f.state.insert(&path, Entry { id: file, version: c.version, size, mtime, hmac });
                } else {
                    self.want.push_back((fi, file, c.version));
                }
            }
            (Some(Op::Put { path, .. }), None) => {
                f.state.remove(&path);
                f.dirty.insert(path);
                self.deadline.get_or_insert_with(Instant::now);
            }
            (Some(Op::Del { path }), Some(c)) => {
                if c.deleted {
                    f.state.remove(&path);
                } else {
                    // Changed elsewhere, deleted here: bring it back.
                    self.want.push_back((fi, file, c.version));
                }
            }
            (Some(Op::Del { path }), None) => f.state.remove(&path),
            _ => {}
        }
    }

    fn on_blob(&mut self, fi: usize, r: Rec, payload: &[u8]) {
        if let Some(Op::Get) = self.inflight.remove(&(fi, r.file.clone())) {
            self.gets = self.gets.saturating_sub(1);
        }
        let f = &mut self.folds[fi];
        f.changed = true;
        let Some(pl) = f.key.open(&aad(&f.fid, &r.file), payload) else {
            crate::log(&format!("{}: a file from the relay does not open; is the key the same on every device?", f.name));
            return;
        };
        let Some((head, data)) = split_plain(&pl) else { return };
        if !good_path(&head.path) || f.key.file_id(&f.name, &head.path) != r.file {
            crate::log(&format!("{}: a file from the relay has a bad name", f.name));
            return;
        }
        let path = head.path.clone();
        let full = f.root.join(&path);
        let entry = f.state.files.get(&path).cloned();
        let local = fs::symlink_metadata(&full).ok();
        let fresh = |m: &Metadata| Entry {
            id: r.file.clone(),
            version: r.version,
            size: m.len(),
            mtime: mtime_ns(m),
            hmac: r.hmac.clone(),
        };
        let clean = match (&local, &entry) {
            (None, _) => true,
            (Some(m), Some(e)) => m.is_file() && m.len() == e.size && mtime_ns(m) == e.mtime,
            (Some(_), None) => false,
        };
        if clean {
            match write_file(&full, data, head.mtime, head.mode, &r.file) {
                Ok(m) => {
                    f.state.insert(&path, fresh(&m));
                    crate::log(&format!("{}/{path}: from {}", f.name, r.device));
                    self.check_join |= f.name == crate::conf::SHARED;
                }
                Err(e) => crate::log(&format!("{}/{path}: {e}", f.name)),
            }
            return;
        }
        let Some(m) = local else { return };
        if !m.is_file() {
            crate::log(&format!("{}/{path}: something else is there", f.name));
            return;
        }
        if f.key.data_mac(&fs::read(&full).unwrap_or_default()) == r.hmac {
            f.state.insert(&path, fresh(&m));
            return;
        }
        // Changed on both sides: keep both. The newer keeps the name.
        if head.mtime >= mtime_ns(&m) {
            let cp = conflict_name(&path, &self.conf.device);
            if fs::rename(&full, f.root.join(&cp)).is_ok() {
                if let Ok(m2) = write_file(&full, data, head.mtime, head.mode, &r.file) {
                    f.state.insert(&path, fresh(&m2));
                }
                f.dirty.insert(cp.clone());
            }
            crate::log(&format!("{}/{path}: changed on {} too; this device's copy is {cp}", f.name, r.device));
        } else {
            let cp = conflict_name(&path, &r.device);
            if write_file(&f.root.join(&cp), data, head.mtime, head.mode, &r.file).is_ok() {
                f.dirty.insert(cp.clone());
            }
            let e = Entry { id: r.file.clone(), version: r.version, size: u64::MAX, mtime: 0, hmac: r.hmac.clone() };
            f.state.insert(&path, e);
            f.dirty.insert(path.clone());
            crate::log(&format!("{}/{path}: changed on {} too; their copy is {cp}", f.name, r.device));
        }
        self.deadline.get_or_insert_with(Instant::now);
    }

    /// Write the state files. The change counter moves on only when every
    /// file asked for has arrived, so nothing is skipped after a crash.
    fn save(&mut self, force: bool) {
        let busy = !self.inflight.is_empty() || !self.want.is_empty();
        if !force && busy && self.last_save.elapsed() < Duration::from_secs(5) {
            return;
        }
        for fi in 0..self.folds.len() {
            let waiting = self.want.iter().any(|w| w.0 == fi)
                || self.inflight.iter().any(|((i, _), op)| *i == fi && matches!(op, Op::Get));
            let f = &mut self.folds[fi];
            if !waiting && f.max_seq > f.state.seq {
                f.state.seq = f.max_seq;
                f.changed = true;
            }
            if f.changed {
                if let Err(e) = f.state.save(&state_path(&f.name)) {
                    crate::log(&format!("cannot save the state of {}: {e}", f.name));
                }
                f.changed = false;
            }
        }
        self.last_save = Instant::now();
    }
}

/// `ferry status`: the folders, how many files each has synced, and when.
pub fn status() -> Result<(), String> {
    let conf = Conf::load()?;
    let pid = fs::read_to_string(home().join("pid")).unwrap_or_default();
    let running = fs::read_to_string(format!("/proc/{}/comm", pid.trim())).is_ok_and(|c| c.trim() == "ferry");
    println!("ferry is {}", if running { "running" } else { "not running" });
    for (name, root) in &conf.folders {
        let p = state_path(name);
        let st = State::load(&p);
        let when = fs::metadata(&p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| crate::fmt_time(d.as_secs() as i64))
            .unwrap_or_else(|| "never".into());
        println!("{name:<18} {:>6} files  last change {when}  {}", st.files.len(), root.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names() {
        let c = conflict_name("dir/todo.hl", "phone");
        assert!(c.starts_with("dir/todo (conflict, phone, "), "{c}");
        assert!(c.ends_with(").hl"), "{c}");
        assert!(conflict_name(".hidden", "x").starts_with(".hidden (conflict, x, "));
        assert!(conflict_name("plain", "x").ends_with(')'));
    }

    #[test]
    fn state_round_trip() {
        let dir = std::env::temp_dir().join(format!("ferry-state-{}", std::process::id()));
        let mut st = State { seq: 7, ..Default::default() };
        let e = Entry { id: "a".repeat(32), version: 3, size: 10, mtime: 99, hmac: "h".into() };
        st.insert("x y/z.md", e.clone());
        st.save(&dir).unwrap();
        let back = State::load(&dir);
        assert_eq!(back.seq, 7);
        assert_eq!(back.files["x y/z.md"], e);
        assert_eq!(back.path_of(&"a".repeat(32)).as_deref(), Some("x y/z.md"));
        let _ = fs::remove_file(&dir);
    }
}
