#[cfg(any(target_os = "linux", test))]
mod control;
#[cfg(target_os = "linux")]
mod daemon;
#[cfg(target_os = "linux")]
mod x11;

use std::process::ExitCode;

const USAGE: &str =
    "Usage: launchpad-server [connect | stream HANDLE [--input] | --help | --version]";

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    #[cfg(target_os = "linux")]
    if command.as_deref() == Some(std::ffi::OsStr::new("stream")) {
        let handle = args.next();
        let input = args.next();
        if let Some(handle) = handle.as_deref().and_then(std::ffi::OsStr::to_str)
            && handle.len() <= 64
            && input.as_deref().is_none_or(|flag| flag == "--input")
            && args.next().is_none()
        {
            return finish(daemon::stream(handle, input.is_some()));
        }
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    if args.next().is_none() {
        match command.as_deref().and_then(std::ffi::OsStr::to_str) {
            Some("--version" | "-V") => {
                println!("launchpad-server {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            None | Some("--help" | "-h") => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
        #[cfg(target_os = "linux")]
        if let Some(result) = daemon::run(command) {
            return finish(result);
        }
        #[cfg(not(target_os = "linux"))]
        if command.as_deref() == Some(std::ffi::OsStr::new("connect")) {
            eprintln!("launchpad-server: connect requires Linux");
            return ExitCode::FAILURE;
        }
    }
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

#[cfg(target_os = "linux")]
fn finish(result: std::io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("launchpad-server: {error}");
            ExitCode::FAILURE
        }
    }
}
