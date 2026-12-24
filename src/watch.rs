//! Waits for file changes with inotify: no polling, no wake-ups while
//! nothing changes.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

/// Names ferry never syncs: Syncthing's own files and ferry's half-written files.
pub fn ignored(name: &str) -> bool {
    name == ".stfolder"
        || name == ".stversions"
        || name == ".stignore"
        || name.starts_with(".syncthing.")
        || name.starts_with("~syncthing~")
        || name.contains(".sync-conflict-")
        || name.starts_with(".ferry-tmp-")
        || name.contains('\n')
        || name.contains('\t')
}

/// True when no part of a relative path is ignored or climbs out.
pub fn good_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && rel.split('/').all(|p| !p.is_empty() && p != "." && p != ".." && !ignored(p))
}

const MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE
    | libc::IN_CREATE
    | libc::IN_DELETE_SELF;

pub struct Watch {
    pub fd: RawFd,
    wds: HashMap<i32, (usize, String)>,
}

/// The folder number given to the settings folder's watch.
pub const SETTINGS: usize = usize::MAX;

/// One change seen: which folder, and the relative path that changed.
pub struct Seen {
    pub folder: usize,
    pub path: String,
}

impl Watch {
    pub fn new() -> Result<Watch, String> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(format!("inotify: {}", std::io::Error::last_os_error()));
        }
        Ok(Watch { fd, wds: HashMap::new() })
    }

    /// Watch a folder and every folder inside it.
    pub fn add_tree(&mut self, folder: usize, root: &Path, rel: &str) {
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return };
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), MASK) };
        if wd < 0 {
            crate::log(&format!("cannot watch {}: {}", dir.display(), std::io::Error::last_os_error()));
            return;
        }
        self.wds.insert(wd, (folder, rel.to_string()));
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if ignored(&name) || !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let sub = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            self.add_tree(folder, root, &sub);
        }
    }

    /// Watch the settings folder for a new config file; only writes that
    /// finish count, so the device's own state files cost one wake each.
    pub fn add_settings(&mut self, dir: &Path) {
        let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return };
        let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO) };
        if wd >= 0 {
            self.wds.insert(wd, (SETTINGS, String::new()));
        }
    }

    /// Read what has changed. Returns true when the kernel dropped events
    /// (too many at once), which means every folder must be looked at again.
    pub fn read(&mut self, roots: &[PathBuf], out: &mut Vec<Seen>) -> bool {
        let mut overflow = false;
        let mut buf = [0u8; 16384];
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let mut i = 0usize;
            let hdr = std::mem::size_of::<libc::inotify_event>();
            while i + hdr <= n as usize {
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(i) as *const libc::inotify_event) };
                let name_bytes = &buf[i + hdr..i + hdr + ev.len as usize];
                let name = String::from_utf8_lossy(name_bytes.split(|&b| b == 0).next().unwrap_or(&[])).into_owned();
                i += hdr + ev.len as usize;
                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                    continue;
                }
                if ev.mask & libc::IN_IGNORED != 0 {
                    self.wds.remove(&ev.wd);
                    continue;
                }
                let Some((folder, dir)) = self.wds.get(&ev.wd).cloned() else { continue };
                if name.is_empty() || ignored(&name) {
                    continue;
                }
                let path = if dir.is_empty() { name } else { format!("{dir}/{name}") };
                let is_dir = ev.mask & libc::IN_ISDIR != 0;
                if is_dir && folder != SETTINGS && ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                    self.add_tree(folder, &roots[folder], &path);
                }
                out.push(Seen { folder, path });
            }
        }
        overflow
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syncthing_files_are_ignored() {
        assert!(ignored(".stversions"));
        assert!(ignored("todo.sync-conflict-20261224-101010-ABCDEF.hl"));
        assert!(ignored(".syncthing.todo.hl.tmp"));
        assert!(!ignored("todo.hl"));
        assert!(good_path("a/b.md"));
        assert!(!good_path("../a"));
        assert!(!good_path("a/.stversions/b"));
        assert!(!good_path("/etc/passwd"));
    }
}
