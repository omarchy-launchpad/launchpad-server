use crate::control::{Adapter, App, Fault, Result, Window};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{ChildStdout, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME,
    connection::Connection,
    errors::ReplyError,
    protocol::{
        ErrorKind, Event,
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt,
            EventMask, MapState, WindowClass,
        },
    },
    rust_connection::RustConnection,
};

const BRIDGE: Fault = Fault::new("bridge_failed", "x11-bridge-agent operation failed");
const TIMEOUT: Fault = Fault::new("bridge_timeout", "x11-bridge-agent did not respond in time");
const DISPLAY: Fault = Fault::new(
    "display_unavailable",
    "Cannot query the authenticated X11 display",
);
const NO_INPUT: Fault = Fault::new("unsupported", "The display does not provide XTEST input");
const NO_CLOSE: Fault = Fault::new("unsupported", "The window does not accept WM_DELETE_WINDOW");
const STALE: Fault = Fault::new("stale_handle", "Window handle is no longer valid");
const MAX_WINDOWS: u32 = 4096;

pub struct X11 {
    bridge: PathBuf,
    display: String,
    desktop: Option<Desktop>,
}

impl X11 {
    pub fn new() -> Result<Self> {
        let display = env::var("DISPLAY").map_err(|_| DISPLAY)?;
        if !display.strip_prefix(':').is_some_and(|local| {
            let mut parts = local.split('.');
            parts.next().is_some_and(number)
                && parts.next().is_none_or(number)
                && parts.next().is_none()
        }) {
            return Err(DISPLAY);
        }
        let bridge = env::var_os("LAUNCHPAD_X11_BRIDGE")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".local/bin/x11-bridge-agent"))
            })
            .filter(|path| path.is_absolute() && path.to_str().is_some())
            .ok_or(BRIDGE)?;
        Ok(Self {
            bridge,
            display,
            desktop: None,
        })
    }

    fn desktop(&mut self) -> Result<&Desktop> {
        if self.desktop.is_none() {
            self.desktop = Some(Desktop::connect(&self.display).map_err(|_| DISPLAY)?);
        }
        Ok(self.desktop.as_ref().expect("desktop opened"))
    }

    fn bridge_available(&self) -> bool {
        fs::metadata(&self.bridge)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }

    fn bridge(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.bridge);
        command.args(args).env("DISPLAY", &self.display);
        command
    }
}

fn number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn bounded<T: Send + 'static>(
    command: &mut Command,
    timeout: Duration,
    wait_for_exit: bool,
    read: impl FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
) -> Result<T> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| BRIDGE)?;
    let output = child.stdout.take().expect("piped stdout");
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        // Keep the pipe owned by the reader; killing the bridge closes its writer.
        let _ = send.send(read(output));
    });
    let deadline = Instant::now() + timeout;
    let result = match receive.recv_timeout(timeout) {
        Ok(Ok(value)) if wait_for_exit => loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break Ok(value),
                Ok(Some(_)) | Err(_) => break Err(BRIDGE),
                Ok(None) if Instant::now() >= deadline => break Err(TIMEOUT),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
            }
        },
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => Err(BRIDGE),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(TIMEOUT),
    };
    let _ = child.kill();
    let _ = child.wait();
    // A substituted tool may have left a descendant holding the pipe.
    if reader.is_finished() {
        let _ = reader.join();
    }
    result
}

impl Adapter for X11 {
    fn name(&self) -> &'static str {
        "x11-bridge"
    }

    fn capabilities(&mut self) -> Result<Vec<&'static str>> {
        let bridge_available = self.bridge_available();
        let result = self
            .desktop()
            .and_then(|desktop| desktop.capabilities(bridge_available));
        if result.is_err() {
            self.desktop = None;
        }
        result
    }

    fn apps(&mut self) -> Result<Vec<App>> {
        const MAX: u64 = 1024 * 1024;
        let output = bounded(
            &mut self.bridge(&["--desktop", "list"]),
            Duration::from_secs(5),
            true,
            |stdout| {
                let mut output = String::new();
                stdout.take(MAX + 1).read_to_string(&mut output)?;
                if output.len() as u64 > MAX {
                    return Err(io::Error::other("app list too large"));
                }
                Ok(output)
            },
        )?;
        output
            .lines()
            .map(|line| {
                let (id, name) = line
                    .split_once('\t')
                    .filter(|(id, name)| !id.is_empty() && !name.is_empty() && !name.contains('\t'))
                    .ok_or(BRIDGE)?;
                Ok(App {
                    id: id.into(),
                    name: name.into(),
                })
            })
            .collect()
    }

    fn inventory(&mut self) -> Result<(Vec<Window>, BTreeSet<u32>)> {
        let result = self
            .desktop()
            .and_then(|desktop| desktop.inventory().map_err(|_| DISPLAY));
        if result.is_err() {
            self.desktop = None;
        }
        result
    }

    fn launch(&mut self, app: &str) -> Result<u32> {
        if !self.desktop()?.extension(b"X-Resource")? {
            return Err(Fault::new(
                "unsupported",
                "The display does not provide XRes",
            ));
        }
        if app.is_empty() || app.len() > 4096 || !self.apps()?.iter().any(|entry| entry.id == app) {
            return Err(Fault::new(
                "unknown_app",
                "App ID is absent from the desktop catalogue",
            ));
        }
        let token = crate::daemon::nonce().map_err(|_| BRIDGE)?;
        bounded(
            &mut self.bridge(&["--desktop", "open", &token, app]),
            Duration::from_secs(23),
            false,
            |stdout| {
                let mut line = String::new();
                BufReader::new(stdout).take(33).read_line(&mut line)?;
                line.strip_suffix('\n')
                    .and_then(|id| id.parse::<u32>().ok())
                    .filter(|id| *id > 0)
                    .ok_or_else(|| io::Error::other("bridge returned no window"))
            },
        )
    }

    fn attach(&mut self, window: u32, input: bool) -> Result<Vec<String>> {
        if !self.bridge_available() {
            return Err(BRIDGE);
        }
        let desktop = self.desktop()?;
        if !desktop.extension(b"Composite")? || !desktop.extension(b"DAMAGE")? {
            return Err(Fault::new(
                "unsupported",
                "The display does not provide Composite and Damage",
            ));
        }
        if input && !desktop.extension(b"XTEST")? {
            return Err(NO_INPUT);
        }
        let mut argv = vec![
            self.bridge.to_string_lossy().into_owned(),
            "--display".into(),
            self.display.clone(),
            "--window".into(),
            window.to_string(),
        ];
        if input {
            argv.push("--allow-input".into());
        }
        Ok(argv)
    }

    fn close(&mut self, window: u32) -> Result<()> {
        self.desktop()?.close(window)
    }
}

struct Desktop {
    conn: RustConnection,
    root: u32,
    clients: Atom,
    title: Atom,
    utf8: Atom,
    protocols: Atom,
    delete: Atom,
    // Operations other than inventory can observe destroy events. Preserve them
    // until the service refresh invalidates the corresponding handles.
    destroyed: std::cell::RefCell<BTreeSet<u32>>,
}

type XResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

impl Desktop {
    fn connect(display: &str) -> XResult<Self> {
        let (conn, screen) = x11rb::connect(Some(display))?;
        let root = conn.setup().roots[screen].root;
        let intern =
            |name: &[u8]| -> XResult<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        Ok(Self {
            root,
            clients: intern(b"_NET_CLIENT_LIST")?,
            title: intern(b"_NET_WM_NAME")?,
            utf8: intern(b"UTF8_STRING")?,
            protocols: intern(b"WM_PROTOCOLS")?,
            delete: intern(b"WM_DELETE_WINDOW")?,
            conn,
            destroyed: Default::default(),
        })
    }

    fn extension(&self, name: &[u8]) -> Result<bool> {
        self.conn
            .query_extension(name)
            .map_err(|_| DISPLAY)?
            .reply()
            .map(|reply| reply.present)
            .map_err(|_| DISPLAY)
    }

    fn capabilities(&self, bridge_available: bool) -> Result<Vec<&'static str>> {
        let mut caps = vec!["snapshot", "close"];
        if bridge_available {
            caps.push("list_apps");
            if self.extension(b"X-Resource")? {
                caps.push("launch");
            }
            if self.extension(b"Composite")? && self.extension(b"DAMAGE")? {
                caps.push("resolve_attach");
                if self.extension(b"XTEST")? {
                    caps.push("input");
                }
            }
        }
        Ok(caps)
    }

    fn read_destroyed(&self) -> XResult<()> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::DestroyNotify(event) = event {
                self.destroyed.borrow_mut().insert(event.window);
            }
        }
        Ok(())
    }

    fn inventory(&self) -> XResult<(Vec<Window>, BTreeSet<u32>)> {
        let c = &self.conn;
        let property = c
            .get_property(
                false,
                self.root,
                self.clients,
                AtomEnum::WINDOW,
                0,
                MAX_WINDOWS,
            )?
            .reply()?;
        if property.bytes_after != 0 {
            return Err("window inventory too large".into());
        }
        let ids: BTreeSet<_> = match property.value32() {
            Some(ids) => ids.collect(),
            None => c
                .query_tree(self.root)?
                .reply()?
                .children
                .into_iter()
                .collect(),
        };
        if ids.len() > MAX_WINDOWS as usize {
            return Err("window inventory too large".into());
        }
        let mut windows = Vec::new();
        for id in ids {
            if id == self.root {
                continue;
            }
            match self.window(id) {
                Ok(Some(window)) => windows.push(window),
                Ok(None) => {}
                Err(error) if error.downcast_ref::<ReplyError>().is_some_and(
                    |error| matches!(error, ReplyError::X11Error(error) if matches!(error.error_kind, ErrorKind::Window | ErrorKind::Drawable))
                ) => {}
                Err(error) => return Err(error),
            }
        }
        self.read_destroyed()?;
        Ok((windows, self.destroyed.take()))
    }

    fn window(&self, id: u32) -> XResult<Option<Window>> {
        let c = &self.conn;
        let attrs = c.get_window_attributes(id)?.reply()?;
        if attrs.class != WindowClass::INPUT_OUTPUT
            || attrs.map_state != MapState::VIEWABLE
            || attrs.override_redirect
        {
            c.change_window_attributes(
                id,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            )?
            .check()?;
            return Ok(None);
        }
        c.change_window_attributes(
            id,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
        let geometry = c.get_geometry(id)?.reply()?;
        let mut title = c
            .get_property(false, id, self.title, self.utf8, 0, 128)?
            .reply()?;
        if title.type_ == 0 {
            title = c
                .get_property(false, id, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 128)?
                .reply()?;
        }
        Ok(Some(Window {
            id,
            title: String::from_utf8_lossy(&title.value).into_owned(),
            width: geometry.width,
            height: geometry.height,
        }))
    }

    fn close(&self, id: u32) -> Result<()> {
        let c = &self.conn;
        c.grab_server()
            .map_err(|_| DISPLAY)?
            .check()
            .map_err(|_| DISPLAY)?;
        let result = (|| {
            self.read_destroyed().map_err(|_| DISPLAY)?;
            if self.destroyed.borrow().contains(&id) {
                return Err(STALE);
            }
            let protocols = c
                .get_property(false, id, self.protocols, AtomEnum::ATOM, 0, 1024)
                .map_err(|_| DISPLAY)?
                .reply()
                .map_err(|_| STALE)?;
            if !protocols
                .value32()
                .is_some_and(|mut atoms| atoms.any(|atom| atom == self.delete))
            {
                return Err(NO_CLOSE);
            }
            let event = ClientMessageEvent::new(
                32,
                id,
                self.protocols,
                [self.delete, CURRENT_TIME, 0, 0, 0],
            );
            c.send_event(false, id, EventMask::NO_EVENT, event)
                .map_err(|_| DISPLAY)?
                .check()
                .map_err(|_| DISPLAY)?;
            Ok(())
        })();
        c.ungrab_server()
            .map_err(|_| DISPLAY)?
            .check()
            .map_err(|_| DISPLAY)?;
        result
    }
}
