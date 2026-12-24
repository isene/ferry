//! Settings: where ferry keeps its files, and the device's config file.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The folder that holds the key, the config, the state and the trash.
/// `FERRY_HOME` moves it (tests run several devices on one machine).
pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("FERRY_HOME") {
        return PathBuf::from(h);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".ferry")
}

/// `~/x` becomes the user's home joined with `x`.
pub fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(p),
    }
}

/// The lines of a settings file as (word, rest) pairs, without blank
/// lines and `#` comments.
pub fn read_lines(path: &Path) -> Result<Vec<(String, String)>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(text
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            let (k, v) = l.split_once(char::is_whitespace).unwrap_or((l, ""));
            Some((k.to_string(), v.trim().to_string()))
        })
        .collect())
}

/// A device's settings, from `~/.ferry/config`.
pub struct Conf {
    pub relay: String,
    pub token: String,
    pub device: String,
    pub folders: Vec<(String, PathBuf)>,
    pub ping_minutes: u64,
    pub keep_days: u64,
    /// Where a folder another device adds is made here, by itself.
    pub new_folders: Option<PathBuf>,
}

/// The folder every device with the full key shares, to tell the others
/// which folders exist. Its files are named after the folders.
pub const SHARED: &str = "ferry";

/// A folder name is the same on every device and names the folder on the
/// relay, so it is kept to plain letters.
pub fn good_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

impl Conf {
    pub fn load() -> Result<Conf, String> {
        let path = home().join("config");
        let mut c = Conf {
            relay: String::new(),
            token: String::new(),
            device: hostname(),
            folders: Vec::new(),
            ping_minutes: 15,
            keep_days: 30,
            new_folders: None,
        };
        for (k, v) in read_lines(&path)? {
            match k.as_str() {
                "relay" => c.relay = v,
                "token" => c.token = v,
                "device" => c.device = v,
                "ping_minutes" => c.ping_minutes = v.parse().unwrap_or(15).max(1),
                "keep_days" => c.keep_days = v.parse().unwrap_or(30),
                "new_folders" => c.new_folders = Some(expand(&v)),
                "folder" => {
                    let (name, p) = v
                        .split_once(char::is_whitespace)
                        .ok_or(format!("a folder line needs a name and a path: {v}"))?;
                    if !good_name(name) {
                        return Err(format!("folder names use letters, digits, . _ and -: {name}"));
                    }
                    if name == SHARED {
                        return Err(format!("the folder name {SHARED} is ferry's own"));
                    }
                    c.folders.push((name.to_string(), expand(p.trim())));
                }
                _ => return Err(format!("{}: unknown setting {k}", path.display())),
            }
        }
        if c.relay.is_empty() || c.token.is_empty() {
            return Err(format!("{}: relay and token must be set", path.display()));
        }
        Ok(c)
    }
}

/// Add a folder line to ~/.ferry/config, making the folder if it is not
/// there. A running ferry sees the change and starts again with it.
pub fn add_folder(name: &str, path: &Path) -> Result<(), String> {
    if !good_name(name) || name == SHARED {
        return Err(format!("not a folder name: {name} (letters, digits, . _ and -)"));
    }
    let c = Conf::load()?;
    if let Some((_, p)) = c.folders.iter().find(|(n, _)| n == name) {
        return Err(format!("folder {name} is already set: {}", p.display()));
    }
    fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut f = fs::OpenOptions::new().append(true).open(home().join("config")).map_err(|e| e.to_string())?;
    use std::io::Write;
    writeln!(f, "folder {name} {}", path.display()).map_err(|e| e.to_string())
}

/// `ferry add <path> [name]`: sync one more folder. The name is the
/// folder's own name without a leading dot unless given.
pub fn add(args: &[String]) -> Result<(), String> {
    let p = args.first().ok_or("usage: ferry add <path> [name]")?;
    let path = std::path::absolute(expand(p)).map_err(|e| e.to_string())?;
    let name = match args.get(1) {
        Some(n) => n.clone(),
        None => path.file_name().map(|n| n.to_string_lossy().trim_start_matches('.').to_string()).unwrap_or_default(),
    };
    add_folder(&name, &path)?;
    println!("Added folder {name}: {}", path.display());
    println!("A device with new_folders in its settings joins it by itself; on any other: ferry add <path> {name}");
    Ok(())
}

/// This machine's name, the default device name.
pub fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "device".into())
}

/// Make a folder that only the user can read.
pub fn private_dir(p: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// Write a file that only the user can read, unless it is there already.
pub fn write_new_private(p: &Path, text: &str) -> Result<bool, String> {
    if p.exists() {
        return Ok(false);
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(p)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(true)
}

const TEMPLATE: &str = "\
# ferry settings. One setting per line.
#
# relay   the relay's address, wss://host/path (ws:// only for tests)
# token   this device's token, made on the relay with `ferry token <device>`
# device  this device's name, shown in conflict copies
# folder  <name> <path>; the name must be the same on every device

relay wss://example.org/ferry
token PASTE-THE-TOKEN-HERE
# device laptop
# folder notes ~/.notes
# new_folders ~/Sync    where a folder another device adds is made, by itself
";

/// `ferry init`: make the key and a config to fill in.
pub fn init() -> Result<(), String> {
    let h = home();
    private_dir(&h)?;
    let key = h.join("key");
    if write_new_private(&key, &(crate::crypt::Key::generate().hex() + "\n"))? {
        println!("Made a new key: {}", key.display());
        println!("Every device needs the same key: copy this file to each one.");
    } else {
        println!("Key kept: {}", key.display());
    }
    let conf = h.join("config");
    if write_new_private(&conf, TEMPLATE)? {
        println!("Fill in the settings: {}", conf.display());
    } else {
        println!("Settings kept: {}", conf.display());
    }
    Ok(())
}
