//! End to end: a relay and devices on this machine, each in its own
//! scratch folder, syncing over a local port.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Lab {
    dir: PathBuf,
    port: u16,
    kids: Vec<(String, Child)>,
}

impl Lab {
    fn new(name: &str) -> Lab {
        let dir = std::env::temp_dir().join(format!("ferry-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut lab = Lab { dir, port, kids: Vec::new() };
        let home = lab.dir.join("relay-home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("relay"),
            format!("listen 127.0.0.1:{port}\ntoken tok-a a\ntoken tok-b b\ntoken tok-c c\n"),
        )
        .unwrap();
        lab.start("relay", &home, &["relay"]);
        lab
    }

    fn start(&mut self, name: &str, home: &Path, args: &[&str]) {
        let log = fs::File::create(self.dir.join(format!("{name}.log"))).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_ferry"))
            .args(args)
            .env("FERRY_HOME", home)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.kids.push((name.to_string(), child));
        std::thread::sleep(Duration::from_millis(200));
    }

    /// A device's files folder; made on first use.
    fn files(&self, dev: &str) -> PathBuf {
        let p = self.dir.join(format!("{dev}-files"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn device(&mut self, dev: &str) {
        let home = self.dir.join(format!("{dev}-home"));
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("key"), KEY).unwrap();
        let files = self.files(dev);
        fs::write(
            home.join("config"),
            format!(
                "relay ws://127.0.0.1:{}/ferry\ntoken tok-{dev}\ndevice {dev}\nfolder notes {}\n",
                self.port,
                files.display()
            ),
        )
        .unwrap();
        self.start(dev, &home, &[]);
    }

    fn stop(&mut self, name: &str) {
        if let Some(i) = self.kids.iter().position(|(n, _)| n == name) {
            let (_, mut c) = self.kids.remove(i);
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(format!("{name}.log"))).unwrap_or_default()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        for (_, c) in &mut self.kids {
            let _ = c.kill();
            let _ = c.wait();
        }
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn until(what: &str, lab: &Lab, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "timed out: {what}\n--- relay\n{}\n--- a\n{}\n--- b\n{}\n--- c\n{}",
        lab.log("relay"),
        lab.log("a"),
        lab.log("b"),
        lab.log("c")
    );
}

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with(".ferry-tmp-"))
        .collect();
    v.sort();
    v
}

#[test]
fn files_travel_both_ways_and_deletes_go_to_the_trash() {
    let mut lab = Lab::new("ways");
    lab.device("a");
    lab.device("b");
    let (a, b) = (lab.files("a"), lab.files("b"));

    fs::write(a.join("x.md"), "one").unwrap();
    until("x.md reaches b", &lab, || read(&b.join("x.md")) == "one");

    fs::write(b.join("x.md"), "two").unwrap();
    until("the edit reaches a", &lab, || read(&a.join("x.md")) == "two");

    fs::create_dir_all(a.join("sub/deep")).unwrap();
    fs::write(a.join("sub/deep/y.md"), "why").unwrap();
    until("a file in a new folder reaches b", &lab, || read(&b.join("sub/deep/y.md")) == "why");

    fs::remove_file(a.join("x.md")).unwrap();
    until("the delete reaches b", &lab, || !b.join("x.md").exists());
    let trash = lab.dir.join("b-home/trash/notes");
    let day = fs::read_dir(&trash).unwrap().flatten().next().unwrap().path();
    assert_eq!(read(&day.join("x.md")), "two", "the deleted file is kept in b's trash");

    // Syncthing's files are left alone.
    fs::create_dir_all(a.join(".stversions")).unwrap();
    fs::write(a.join(".stversions/old.md"), "old").unwrap();
    fs::write(a.join("z.md"), "zed").unwrap();
    until("z.md reaches b", &lab, || read(&b.join("z.md")) == "zed");
    assert!(!b.join(".stversions").exists());
}

#[test]
fn a_change_on_both_sides_keeps_both_copies() {
    let mut lab = Lab::new("both");
    lab.device("a");
    lab.device("b");
    let (a, b) = (lab.files("a"), lab.files("b"));
    fs::write(a.join("c.md"), "first").unwrap();
    until("c.md reaches b", &lab, || read(&b.join("c.md")) == "first");

    lab.stop("b");
    fs::write(a.join("c.md"), "from a").unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    fs::write(b.join("c.md"), "from b").unwrap();
    lab.device("b");

    let both = |d: &Path| {
        let n = names(d);
        n.len() == 2
            && read(&d.join("c.md")) == "from b"
            && n.iter().any(|x| x.starts_with("c (conflict, a, ") && read(&d.join(x)) == "from a")
    };
    until("both devices keep both copies, b's newer one under the name", &lab, || both(&a) && both(&b));
}

#[test]
fn a_device_that_already_has_the_files_takes_them_as_they_are() {
    let mut lab = Lab::new("fresh");
    let (a, c) = (lab.files("a"), lab.files("c"));
    for i in 0..20 {
        fs::write(a.join(format!("f{i}.md")), format!("file {i}")).unwrap();
        fs::write(c.join(format!("f{i}.md")), format!("file {i}")).unwrap();
    }
    lab.device("a");
    until("a has sent its 20 files", &lab, || {
        read(&lab.dir.join("a-home/state/notes")).lines().filter(|l| l.contains('\t')).count() == 20
    });
    lab.device("c");
    until("c knows its 20 files", &lab, || {
        read(&lab.dir.join("c-home/state/notes")).lines().filter(|l| l.contains('\t')).count() == 20
    });
    assert_eq!(names(&c).len(), 20, "no conflict copies");
    assert!(!lab.log("c").contains("from a"), "c fetched nothing it already had:\n{}", lab.log("c"));
}

#[test]
fn the_relay_keeps_everything_over_a_restart() {
    let mut lab = Lab::new("restart");
    lab.device("a");
    let a = lab.files("a");
    fs::write(a.join("k.md"), "kept").unwrap();
    until("a has sent k.md", &lab, || read(&lab.dir.join("a-home/state/notes")).contains("k.md"));
    lab.stop("relay");
    let home = lab.dir.join("relay-home");
    lab.start("relay", &home, &["relay"]);
    lab.device("b");
    let b = lab.files("b");
    until("k.md reaches b from the restarted relay", &lab, || read(&b.join("k.md")) == "kept");
}

#[test]
fn a_token_added_while_the_relay_runs_counts_at_once() {
    let mut lab = Lab::new("token");
    lab.device("a");
    let a = lab.files("a");
    fs::write(a.join("t.md"), "for d").unwrap();
    let relay = lab.dir.join("relay-home/relay");
    let conf = read(&relay);
    fs::write(&relay, conf + "token tok-d d\n").unwrap();
    lab.device("d");
    let d = lab.files("d");
    until("t.md reaches the new device d", &lab, || read(&d.join("t.md")) == "for d");
}
