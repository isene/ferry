//! ferry: folder sync through one relay you run.

mod client;
mod conf;
mod crypt;
mod proto;
mod relay;
mod watch;

/// Files larger than this are not synced.
pub const MAX_FILE: usize = 64 << 20;

const HELP: &str = "\
ferry: folder sync through one relay you run

  ferry init           make the key and a settings file in ~/.ferry
  ferry                sync the folders in ~/.ferry/config until stopped
  ferry status         the folders and when each last changed
  ferry relay          run the relay (settings in ~/.ferry/relay)
  ferry token <name>   on the relay: add a device and print its token
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        None | Some("run") => client::run(),
        Some("init") => conf::init(),
        Some("status") => client::status(),
        Some("relay") => relay::run(),
        Some("token") => relay::token(args.get(1)),
        Some("-v") | Some("--version") => {
            println!("ferry {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h") | Some("--help") | Some("help") => {
            print!("{HELP}");
            Ok(())
        }
        Some(x) => Err(format!("unknown command {x}\n\n{HELP}")),
    };
    if let Err(e) = r {
        eprintln!("ferry: {e}");
        std::process::exit(1);
    }
}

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

pub fn log(msg: &str) {
    let (y, mo, d, h, mi, s) = stamp();
    eprintln!("[{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}] {msg}");
}
