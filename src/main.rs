//! ferry: folder sync through one relay you run.

use ferry::{client, conf, relay};

const HELP: &str = "\
ferry: folder sync through one relay you run

  ferry init           make the key and a settings file in ~/.ferry
  ferry                sync the folders in ~/.ferry/config until stopped
  ferry status         the folders and when each last changed
  ferry add <path> [name]  sync one more folder; the other devices join it
  ferry key <folder>   print one folder's own key, for a device that may read only it
  ferry relay          run the relay (settings in ~/.ferry/relay)
  ferry token <name>   on the relay: add a device and print its token
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        None | Some("run") => client::run(),
        Some("init") => conf::init(),
        Some("status") => client::status(),
        Some("key") => client::print_key(args.get(1)),
        Some("add") => conf::add(&args[1..]),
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
