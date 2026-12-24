//! The relay: the one place every device talks to. It stores sealed
//! files it cannot read, keeps every delete as a record, keeps old
//! versions for `keep_days`, and tells the other devices about each change.
//!
//! It listens for plain WebSocket on a local port; a web server in front
//! (nginx) adds TLS. One thread per device; a thread sleeps in poll()
//! until its device sends something or another device changes a file.

use crate::conf::{expand, home, private_dir, read_lines};
use crate::crypt::{hex, random};
use crate::proto::{good_id, n, pack, s, unpack, Rec};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error as WsError, Message};

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn ws_config() -> WebSocketConfig {
    let mut c = WebSocketConfig::default();
    c.max_message_size = Some(crate::MAX_FILE + (1 << 20));
    c.max_frame_size = Some(crate::MAX_FILE + (1 << 20));
    c
}

struct RelayConf {
    listen: String,
    store: PathBuf,
    keep_days: u64,
    tokens: Vec<(String, String)>,
}

fn relay_conf_path() -> PathBuf {
    home().join("relay")
}

impl RelayConf {
    fn load() -> Result<RelayConf, String> {
        let mut c = RelayConf {
            listen: "127.0.0.1:7788".into(),
            store: home().join("store"),
            keep_days: 30,
            tokens: Vec::new(),
        };
        for (k, v) in read_lines(&relay_conf_path())? {
            match k.as_str() {
                "listen" => c.listen = v,
                "store" => c.store = expand(&v),
                "keep_days" => c.keep_days = v.parse().unwrap_or(30),
                "token" => {
                    let (t, dev) = v.split_once(char::is_whitespace).unwrap_or((&v, "device"));
                    c.tokens.push((t.to_string(), dev.trim().to_string()));
                }
                _ => return Err(format!("{}: unknown setting {k}", relay_conf_path().display())),
            }
        }
        Ok(c)
    }
}

/// `ferry token <device>`: add a device to the relay and print its token.
pub fn token(name: Option<&String>) -> Result<(), String> {
    let name = name.ok_or("usage: ferry token <device name>")?;
    if !crate::conf::good_name(name) {
        return Err("device names use letters, digits, . _ and -".into());
    }
    private_dir(&home())?;
    let p = relay_conf_path();
    crate::conf::write_new_private(&p, "# ferry relay settings\nlisten 127.0.0.1:7788\nkeep_days 30\n")?;
    let t = hex(&random::<32>());
    let mut f = OpenOptions::new().append(true).open(&p).map_err(|e| e.to_string())?;
    writeln!(f, "token {t} {name}").map_err(|e| e.to_string())?;
    println!("{t}");
    Ok(())
}

/// One folder on the relay: a log of every change, and the sealed files.
struct Folder {
    dir: PathBuf,
    seq: u64,
    latest: HashMap<String, Rec>,
    hist: HashMap<String, Vec<Rec>>,
    log: File,
}

impl Folder {
    fn open(dir: PathBuf) -> Result<Folder, String> {
        private_dir(&dir.join("blobs"))?;
        let path = dir.join("log");
        let mut f = Folder { dir, seq: 0, latest: HashMap::new(), hist: HashMap::new(), log: open_append(&path)? };
        if let Ok(file) = File::open(&path) {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(r) = serde_json::from_str::<Rec>(&line) else { continue };
                f.seq = f.seq.max(r.seq);
                f.hist.entry(r.file.clone()).or_default().push(r.clone());
                f.latest.insert(r.file.clone(), r);
            }
        }
        Ok(f)
    }

    fn blob_path(&self, file: &str, version: u64) -> PathBuf {
        self.dir.join("blobs").join(format!("{file}-{version}"))
    }

    fn commit(&mut self, r: Rec, blob: Option<&[u8]>, keep_days: u64) -> Result<(), String> {
        if let Some(b) = blob {
            let p = self.blob_path(&r.file, r.version);
            let tmp = p.with_extension("tmp");
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(b).and_then(|_| f.sync_data()).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
        }
        let line = serde_json::to_string(&r).map_err(|e| e.to_string())?;
        writeln!(self.log, "{line}").and_then(|_| self.log.sync_data()).map_err(|e| e.to_string())?;
        self.seq = self.seq.max(r.seq);
        self.hist.entry(r.file.clone()).or_default().push(r.clone());
        let file = r.file.clone();
        self.latest.insert(file.clone(), r);
        self.prune(&file, keep_days);
        Ok(())
    }

    /// Remove the sealed bytes of versions replaced more than `keep_days`
    /// ago. The records stay, so a delete is never forgotten.
    fn prune(&self, file: &str, keep_days: u64) {
        let cutoff = now().saturating_sub(keep_days * 86400);
        let Some(h) = self.hist.get(file) else { return };
        for w in h.windows(2) {
            if w[1].time < cutoff && !w[0].deleted {
                let _ = fs::remove_file(self.blob_path(file, w[0].version));
            }
        }
    }
}

fn open_append(p: &Path) -> Result<File, String> {
    OpenOptions::new().create(true).append(true).open(p).map_err(|e| format!("{}: {e}", p.display()))
}

struct Conn {
    device: String,
    wake: RawFd,
    outbox: Vec<Vec<u8>>,
    subs: HashSet<String>,
}

struct Shared {
    store: PathBuf,
    keep_days: u64,
    folders: HashMap<String, Folder>,
    conns: HashMap<u64, Conn>,
    next: u64,
    /// When each device was last connected, for the devices file.
    seen: BTreeMap<String, i64>,
}

/// ~/.ferry/devices: one line per device, "laptop up" or "phone down
/// <unix time last seen>", so a program on the relay's host can tell
/// whether a device is online. Written only when a device comes or goes.
fn devices_path() -> PathBuf {
    home().join("devices")
}

impl Shared {
    fn write_devices(&mut self) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let up: HashSet<&String> = self.conns.values().map(|c| &c.device).collect();
        for d in &up {
            self.seen.insert((*d).clone(), now);
        }
        let mut out = String::new();
        for (d, t) in &self.seen {
            if up.contains(d) {
                out.push_str(&format!("{d} up\n"));
            } else {
                out.push_str(&format!("{d} down {t}\n"));
            }
        }
        let p = devices_path();
        let tmp = p.with_extension("tmp");
        if fs::write(&tmp, out).and_then(|_| fs::rename(&tmp, &p)).is_err() {
            crate::log("relay: cannot write the devices file");
        }
    }

    fn folder(&mut self, fid: &str) -> Result<&mut Folder, String> {
        if !self.folders.contains_key(fid) {
            let f = Folder::open(self.store.join(fid))?;
            self.folders.insert(fid.to_string(), f);
        }
        Ok(self.folders.get_mut(fid).expect("just added"))
    }

    fn reply(&mut self, cid: u64, h: Value, payload: &[u8]) {
        if let Some(c) = self.conns.get_mut(&cid) {
            c.outbox.push(pack(&h, payload));
        }
    }

    /// Tell every other device that has this folder open.
    fn tell_others(&mut self, cid: u64, fid: &str, r: &Rec) {
        let msg = pack(&json!({"t": "change", "folder": fid, "rec": r}), &[]);
        for (id, c) in self.conns.iter_mut() {
            if *id != cid && c.subs.contains(fid) {
                c.outbox.push(msg.clone());
                let one = [1u8];
                unsafe { libc::write(c.wake, one.as_ptr() as *const libc::c_void, 1) };
            }
        }
    }

    fn handle(&mut self, cid: u64, b: &[u8]) {
        let Some((h, payload)) = unpack(b) else { return };
        let fid = s(&h, "folder").to_string();
        let file = s(&h, "file").to_string();
        if !good_id(&fid) || (!file.is_empty() && !good_id(&file)) {
            self.reply(cid, json!({"t": "error", "msg": "bad name"}), &[]);
            return;
        }
        if let Err(e) = self.handle_in(cid, &h, &fid, &file, payload) {
            crate::log(&format!("relay: {e}"));
            self.reply(cid, json!({"t": "error", "folder": fid, "file": file, "msg": e}), &[]);
        }
    }

    fn handle_in(&mut self, cid: u64, h: &Value, fid: &str, file: &str, payload: &[u8]) -> Result<(), String> {
        let device = self.conns.get(&cid).map(|c| c.device.clone()).unwrap_or_default();
        let keep = self.keep_days;
        match s(h, "t") {
            "sub" => {
                let since = n(h, "since");
                if let Some(c) = self.conns.get_mut(&cid) {
                    c.subs.insert(fid.to_string());
                }
                let f = self.folder(fid)?;
                let mut recs: Vec<Rec> = f.latest.values().filter(|r| r.seq > since).cloned().collect();
                recs.sort_by_key(|r| r.seq);
                let seq = f.seq;
                for r in recs {
                    self.reply(cid, json!({"t": "change", "folder": fid, "rec": r}), &[]);
                }
                self.reply(cid, json!({"t": "uptodate", "folder": fid, "seq": seq}), &[]);
            }
            "put" | "del" => {
                let put = s(h, "t") == "put";
                let base = n(h, "base");
                let hmac = s(h, "hmac").to_string();
                if put && payload.is_empty() {
                    return Err("a put needs the file".into());
                }
                let f = self.folder(fid)?;
                let cur = f.latest.get(file).cloned();
                let cv = cur.as_ref().map(|r| r.version).unwrap_or(0);
                let same = cur.as_ref().is_some_and(|c| if put { !c.deleted && c.hmac == hmac } else { c.deleted });
                if same || (!put && cur.is_none()) {
                    let reply = match cur {
                        Some(c) => json!({"t": "ok", "folder": fid, "rec": c}),
                        None => json!({"t": "conflict", "folder": fid, "file": file, "rec": null}),
                    };
                    self.reply(cid, reply, &[]);
                    return Ok(());
                }
                if base != cv {
                    self.reply(cid, json!({"t": "conflict", "folder": fid, "file": file, "rec": cur}), &[]);
                    return Ok(());
                }
                let r = Rec {
                    seq: f.seq + 1,
                    file: file.to_string(),
                    version: cv + 1,
                    deleted: !put,
                    hmac: if put { hmac } else { String::new() },
                    size: if put { n(h, "size") } else { 0 },
                    device,
                    time: now(),
                };
                f.commit(r.clone(), if put { Some(payload) } else { None }, keep)?;
                self.reply(cid, json!({"t": "ok", "folder": fid, "rec": r}), &[]);
                self.tell_others(cid, fid, &r);
            }
            "get" => {
                let version = n(h, "version");
                let f = self.folder(fid)?;
                let r = f.hist.get(file).and_then(|v| v.iter().find(|r| r.version == version)).cloned();
                let blob = r.as_ref().and_then(|_| fs::read(f.blob_path(file, version)).ok());
                match (r, blob) {
                    (Some(r), Some(b)) => self.reply(cid, json!({"t": "blob", "folder": fid, "rec": r}), &b),
                    _ => self.reply(cid, json!({"t": "error", "folder": fid, "file": file, "msg": "gone"}), &[]),
                }
            }
            t => return Err(format!("unknown message {t}")),
        }
        Ok(())
    }
}

/// `ferry relay`: run the relay.
pub fn run() -> Result<(), String> {
    let rc = RelayConf::load()?;
    if rc.tokens.is_empty() {
        return Err("no devices yet: add one with `ferry token <device>`".into());
    }
    private_dir(&rc.store)?;
    let mut shared = Shared {
        store: rc.store.clone(),
        keep_days: rc.keep_days,
        folders: HashMap::new(),
        conns: HashMap::new(),
        next: 1,
        seen: fs::read_to_string(devices_path())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                let d = w.next()?.to_string();
                // A device that was up when the relay stopped was seen just now.
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let t = if w.next()? == "down" { w.next()?.parse().ok()? } else { now };
                Some((d, t))
            })
            .collect(),
    };
    for e in fs::read_dir(&rc.store).map_err(|e| e.to_string())?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if good_id(&name) {
            shared.folder(&name)?;
        }
    }
    for f in shared.folders.values() {
        for file in f.hist.keys() {
            f.prune(file, rc.keep_days);
        }
    }
    let listener = TcpListener::bind(&rc.listen).map_err(|e| format!("{}: {e}", rc.listen))?;
    crate::log(&format!("relay on {} with {} folders", rc.listen, shared.folders.len()));
    let shared = Arc::new(Mutex::new(shared));
    {
        let s = shared.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(86400));
            let g = s.lock().unwrap_or_else(|p| p.into_inner());
            for f in g.folders.values() {
                for file in f.hist.keys() {
                    f.prune(file, g.keep_days);
                }
            }
        });
    }
    for stream in listener.incoming().flatten() {
        let s = shared.clone();
        std::thread::spawn(move || {
            // Read the tokens for each new connection, so `ferry token` and a
            // deleted token line count at once, with no restart.
            let t = match RelayConf::load() {
                Ok(c) => c.tokens,
                Err(e) => return crate::log(&format!("relay: {e}")),
            };
            if let Err(e) = serve(stream, s, &t) {
                crate::log(&format!("relay: {e}"));
            }
        });
    }
    Ok(())
}

fn serve(stream: TcpStream, shared: Arc<Mutex<Shared>>, tokens: &[(String, String)]) -> Result<(), String> {
    stream.set_read_timeout(Some(Duration::from_secs(15))).map_err(|e| e.to_string())?;
    let mut ws = tungstenite::accept_with_config(stream, Some(ws_config())).map_err(|e| e.to_string())?;
    let hello = match ws.read().map_err(|e| e.to_string())? {
        Message::Binary(b) => b,
        _ => return Err("expected hello".into()),
    };
    let (h, _) = unpack(&hello).ok_or("bad hello")?;
    let given = s(&h, "token");
    let device = tokens
        .iter()
        .find(|(t, _)| t.len() == given.len() && t.bytes().zip(given.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0)
        .map(|(_, d)| d.clone())
        .ok_or("wrong token")?;
    let mut pipe = [0 as RawFd; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err("no pipe".into());
    }
    let cid = {
        let mut g = shared.lock().unwrap_or_else(|p| p.into_inner());
        let cid = g.next;
        g.next += 1;
        g.conns.insert(cid, Conn { device: device.clone(), wake: pipe[1], outbox: Vec::new(), subs: HashSet::new() });
        g.reply(cid, json!({"t": "welcome", "device": device}), &[]);
        g.write_devices();
        cid
    };
    crate::log(&format!("{device} connected"));
    let sock = ws.get_ref().as_raw_fd();
    ws.get_ref().set_read_timeout(None).map_err(|e| e.to_string())?;
    ws.get_ref().set_nonblocking(true).map_err(|e| e.to_string())?;
    let r = conn_loop(&mut ws, &shared, cid, sock, pipe[0]);
    {
        let mut g = shared.lock().unwrap_or_else(|p| p.into_inner());
        g.conns.remove(&cid);
        g.write_devices();
    }
    unsafe {
        libc::close(pipe[0]);
        libc::close(pipe[1]);
    }
    crate::log(&format!("{device} left"));
    r
}

fn conn_loop(
    ws: &mut tungstenite::WebSocket<TcpStream>,
    shared: &Arc<Mutex<Shared>>,
    cid: u64,
    sock: RawFd,
    wake: RawFd,
) -> Result<(), String> {
    // The hello was read blocking, and what the device sent right behind
    // it may already sit in tungstenite's buffer, where poll cannot see it.
    let mut readable = true;
    loop {
        if readable {
            loop {
                match ws.read() {
                    Ok(Message::Binary(b)) => shared.lock().unwrap_or_else(|p| p.into_inner()).handle(cid, &b),
                    Ok(Message::Close(_)) => return Ok(()),
                    Ok(_) => {}
                    Err(WsError::Io(e)) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(WsError::ConnectionClosed) | Err(WsError::AlreadyClosed) => return Ok(()),
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        // Send what is waiting. The socket never blocks: what the device
        // has not taken yet stays queued, so the relay keeps reading.
        let out = std::mem::take(
            &mut shared.lock().unwrap_or_else(|p| p.into_inner()).conns.get_mut(&cid).ok_or("gone")?.outbox,
        );
        for m in out {
            match ws.write(Message::Binary(m)) {
                Ok(()) => {}
                Err(WsError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        let want_write = match ws.flush() {
            Ok(()) => false,
            Err(WsError::Io(e)) if e.kind() == ErrorKind::WouldBlock => true,
            Err(e) => return Err(e.to_string()),
        };
        let mut fds = [
            libc::pollfd { fd: sock, events: libc::POLLIN | if want_write { libc::POLLOUT } else { 0 }, revents: 0 },
            libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            continue;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 256];
            while unsafe { libc::read(wake, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) } > 0 {}
        }
        readable = fds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0;
    }
}
