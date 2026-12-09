use crate::{
    control::{self, Service},
    x11::X11,
};
use fs2::FileExt;
use nix::unistd::{geteuid, setsid};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_CONNECTIONS: usize = 16;

pub fn nonce() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn runtime() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("HOME must be absolute"))?;
    let path = home.join(".local/state/launchpad-server");
    fs::create_dir_all(path.parent().expect("has parent"))?;
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir()
        || metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(io::Error::other(
            "server state directory must be owned by the guest user with mode 0700",
        ));
    }
    Ok(path)
}

fn desktop_environment(command: &mut Command) -> io::Result<()> {
    if env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()) {
        return Ok(());
    }
    let output = Command::new("timeout")
        .args([
            "5s",
            "systemd-run",
            "--user",
            "--quiet",
            "--pipe",
            "--wait",
            "/usr/bin/env",
            "-0",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success()
        || !output.stdout.split(|byte| *byte == 0).any(|field| {
            field
                .strip_prefix(b"DISPLAY=")
                .is_some_and(|value| !value.is_empty())
        })
    {
        return Err(io::Error::other(
            "set DISPLAY and XAUTHORITY for the guest graphical session or import them into the systemd user environment",
        ));
    }
    for field in output.stdout.split(|byte| *byte == 0) {
        let Some(split) = field.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let (key, value) = (&field[..split], &field[split + 1..]);
        if matches!(
            key,
            b"DISPLAY"
                | b"XAUTHORITY"
                | b"WAYLAND_DISPLAY"
                | b"XDG_CURRENT_DESKTOP"
                | b"XDG_DATA_HOME"
                | b"XDG_DATA_DIRS"
                | b"XDG_RUNTIME_DIR"
                | b"DBUS_SESSION_BUS_ADDRESS"
                | b"HYPRLAND_INSTANCE_SIGNATURE"
        ) {
            command.env(OsStr::from_bytes(key), OsStr::from_bytes(value));
        }
    }
    Ok(())
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    fn attempt(path: &Path) -> io::Result<Option<UnixStream>> {
        match UnixStream::connect(path) {
            Ok(connection) => Ok(Some(connection)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    if let Some(connection) = attempt(path)? {
        return Ok(connection);
    }
    if path.as_os_str().as_bytes().len() >= 108 {
        return Err(io::Error::other(
            "server socket path exceeds the Linux Unix socket limit",
        ));
    }

    let mut command = Command::new(env::current_exe()?);
    desktop_environment(&mut command)?;
    let mut child = command
        .arg("_serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        // Reap losing launches. A winner detaches and outlives this relay.
        let _ = child.try_wait();
        if let Some(connection) = attempt(path)? {
            return Ok(connection);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err(io::Error::other(
        "guest server did not start; check DISPLAY, runtime permissions and LAUNCHPAD_IDLE_SECONDS",
    ))
}

// Control is interactive. Flush each chunk while the other direction remains open.
fn relay_bytes(mut read: impl Read, mut write: impl Write) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        match read.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                write.write_all(&buffer[..count])?;
                write.flush()?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

pub fn relay() -> io::Result<()> {
    let stream = connect(&runtime()?.join("control.sock"))?;
    let input = stream.try_clone()?;
    thread::spawn(move || {
        let _ = relay_bytes(io::stdin().lock(), &input);
        let _ = input.shutdown(Shutdown::Write);
    });
    relay_bytes(stream, io::stdout().lock())
}

struct Live {
    count: usize,
    idle_since: Instant,
}

struct ConnectionSlot(Arc<Mutex<Live>>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut live = self.0.lock().expect("connection count");
        live.count -= 1;
        if live.count == 0 {
            live.idle_since = Instant::now();
        }
    }
}

struct Socket(PathBuf);

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn idle_timeout() -> io::Result<Duration> {
    let seconds = match env::var("LAUNCHPAD_IDLE_SECONDS") {
        Err(env::VarError::NotPresent) => 300,
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=3600).contains(value))
            .ok_or_else(|| io::Error::other("LAUNCHPAD_IDLE_SECONDS must be 1 through 3600"))?,
        Err(error) => return Err(io::Error::other(error)),
    };
    Ok(Duration::from_secs(seconds))
}

pub fn serve() -> io::Result<()> {
    setsid()?;
    let dir = runtime()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .read(true)
        .write(true)
        .open(dir.join("server.lock"))?;
    match FileExt::try_lock_exclusive(&lock) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error),
    }
    let idle = idle_timeout()?;
    let adapter = X11::new()
        .map_err(|_| io::Error::other("expected local DISPLAY and an absolute bridge path"))?;
    let service = Arc::new(Mutex::new(Service::new(
        Box::new(adapter),
        nonce()?,
        env::current_exe()?
            .into_os_string()
            .into_string()
            .map_err(|_| io::Error::other("server executable path must be UTF-8"))?,
    )));
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;

    let path = dir.join("control.sock");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => return Err(io::Error::other("control.sock is not a socket")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    let _socket = Socket(path.clone());
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let live = Arc::new(Mutex::new(Live {
        count: 0,
        idle_since: Instant::now(),
    }));

    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                let mut current = live.lock().expect("connection count");
                if current.count == MAX_CONNECTIONS {
                    // Bound the accept loop even if an overloaded peer cannot read.
                    stream.set_nonblocking(true)?;
                    let _ = stream.write_all(b"{\"error\":{\"code\":\"busy\",\"message\":\"Too many control connections\"}}\n");
                    continue;
                }
                current.count += 1;
                drop(current);
                let slot = ConnectionSlot(live.clone());
                let service = service.clone();
                thread::spawn(move || {
                    let _slot = slot;
                    if let Ok(input) = stream.try_clone() {
                        let _ =
                            control::connection(&mut BufReader::new(input), &mut stream, &service);
                    }
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let current = live.lock().expect("connection count");
                if current.count == 0 && current.idle_since.elapsed() >= idle {
                    break;
                }
                drop(current);
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn run(command: Option<OsString>) -> Option<io::Result<()>> {
    match command.as_deref().and_then(OsStr::to_str) {
        Some("connect") => Some(relay()),
        Some("_serve") => Some(serve()),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
struct StreamTarget {
    argv: Vec<String>,
    xauthority: Option<String>,
}

pub fn stream(handle: &str, input: bool) -> io::Result<()> {
    // A stream must resolve against the running generation. A missing daemon
    // cannot authorize a handle that a previous generation issued.
    let mut socket = UnixStream::connect(runtime()?.join("control.sock"))?;
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut responses = BufReader::new(socket.try_clone()?);
    for request in [
        serde_json::json!({"op":"hello", "version":1}),
        serde_json::json!({"op":"_stream", "handle":handle, "input":input}),
    ] {
        serde_json::to_writer(&mut socket, &request)?;
        socket.write_all(b"\n")?;
        let mut response = String::new();
        (&mut responses).take(16384).read_line(&mut response)?;
        let mut value: serde_json::Value = serde_json::from_str(&response)?;
        if let Some(error) = value.get("error") {
            return Err(io::Error::other(error.to_string()));
        }
        if request["op"] == "_stream" {
            let target: StreamTarget = serde_json::from_value(value["ok"].take())?;
            drop(responses);
            drop(socket);
            let (program, args) = target
                .argv
                .split_first()
                .ok_or_else(|| io::Error::other("missing bridge executable"))?;
            let mut command = Command::new(program);
            match target.xauthority {
                Some(path) => {
                    command.env("XAUTHORITY", path);
                }
                None => {
                    command.env_remove("XAUTHORITY");
                }
            }
            return Err(command.args(args).exec());
        }
    }
    Err(io::Error::other("missing stream target"))
}
