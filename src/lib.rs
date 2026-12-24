//! ferry: folder sync through one relay you run.

pub mod client;
pub mod conf;
pub mod crypt;
pub mod proto;
pub mod relay;
pub mod watch;

/// Files larger than this are not synced.
pub const MAX_FILE: usize = 64 << 20;

/// Local time now: year, month, day, hour, minute, second.
pub fn stamp() -> (i32, u32, u32, u32, u32, u32) {
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    split_time(t as i64)
}

fn split_time(t: i64) -> (i32, u32, u32, u32, u32, u32) {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let tt = t as libc::time_t;
    unsafe { libc::localtime_r(&tt, &mut tm) };
    (
        tm.tm_year + 1900,
        tm.tm_mon as u32 + 1,
        tm.tm_mday as u32,
        tm.tm_hour as u32,
        tm.tm_min as u32,
        tm.tm_sec as u32,
    )
}

pub fn fmt_time(t: i64) -> String {
    let (y, mo, d, h, mi, _) = split_time(t);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
}

/// One line to stderr, or to the file in FERRY_LOG (the phone has no stderr).
pub fn log(msg: &str) {
    let (y, mo, d, h, mi, s) = stamp();
    let line = format!("[{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}] {msg}\n");
    match std::env::var_os("FERRY_LOG") {
        Some(p) => {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = f.write_all(line.as_bytes());
            }
        }
        None => eprint!("{line}"),
    }
}
