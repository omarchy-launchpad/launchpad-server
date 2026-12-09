use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    if args.next().is_none() {
        match command.as_deref().and_then(std::ffi::OsStr::to_str) {
            Some("--version" | "-V") => {
                println!("launchpad-server {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            None | Some("--help" | "-h") => {
                println!("Usage: launchpad-server [--help | --version]");
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    eprintln!("Usage: launchpad-server [--help | --version]");
    ExitCode::from(2)
}
