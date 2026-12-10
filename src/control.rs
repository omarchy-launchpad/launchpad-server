use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, Read, Write},
    sync::Mutex,
};

const VERSION: u32 = 1;
const MAX_REQUEST: u64 = 8192;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Hello {
        version: u32,
    },
    ListApps,
    Snapshot,
    Launch {
        app: String,
    },
    ResolveAttach {
        handle: String,
        #[serde(default)]
        input: bool,
    },
    #[serde(rename = "_stream")]
    Stream {
        handle: String,
        #[serde(default)]
        input: bool,
    },
    Close {
        handle: String,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Serialize)]
pub struct Fault {
    code: &'static str,
    message: &'static str,
}

impl Fault {
    pub const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }
}

pub type Result<T> = std::result::Result<T, Fault>;

#[derive(Serialize)]
pub struct App {
    pub id: String,
    pub name: String,
}

pub struct Window {
    pub id: u32,
    pub title: String,
    pub width: u16,
    pub height: u16,
}

pub trait Adapter: Send {
    fn name(&self) -> &'static str;
    fn capabilities(&mut self) -> Result<Vec<&'static str>>;
    fn apps(&mut self) -> Result<Vec<App>>;
    fn inventory(&mut self) -> Result<(Vec<Window>, BTreeSet<u32>)>;
    fn launch(&mut self, app: &str) -> Result<u32>;
    fn attach(&mut self, window: u32, input: bool) -> Result<Vec<String>>;
    fn close(&mut self, window: u32) -> Result<()>;
}

pub struct Service {
    adapter: Box<dyn Adapter>,
    generation: String,
    executable: String,
    handles: BTreeMap<u32, String>,
    next: u64,
}

impl Service {
    pub fn new(adapter: Box<dyn Adapter>, generation: String, executable: String) -> Self {
        Self {
            adapter,
            generation,
            executable,
            handles: BTreeMap::new(),
            next: 0,
        }
    }

    fn refresh(&mut self) -> Result<Vec<Window>> {
        let (windows, destroyed) = match self.adapter.inventory() {
            Ok(inventory) => inventory,
            Err(error) => {
                // After an observation gap an XID can refer to a different window.
                self.handles.clear();
                return Err(error);
            }
        };
        let live: BTreeSet<_> = windows.iter().map(|window| window.id).collect();
        self.handles
            .retain(|id, _| live.contains(id) && !destroyed.contains(id));
        for id in live {
            self.handles.entry(id).or_insert_with(|| {
                self.next += 1;
                format!("{}-{}", self.generation, self.next)
            });
        }
        Ok(windows)
    }

    fn window(&mut self, handle: &str) -> Result<u32> {
        self.refresh()?;
        self.handles
            .iter()
            .find_map(|(&id, current)| (current == handle).then_some(id))
            .ok_or(Fault::new(
                "stale_handle",
                "Window handle is no longer valid",
            ))
    }

    fn execute(&mut self, request: Request) -> Result<serde_json::Value> {
        use serde_json::json;
        Ok(match request {
            Request::Hello { version: VERSION } => {
                let caps = self
                    .adapter
                    .capabilities()
                    .inspect_err(|_| self.handles.clear())?;
                json!({
                    "version": VERSION, "generation": self.generation,
                    "adapter": self.adapter.name(), "capabilities": caps,
                })
            }
            Request::Hello { .. } => {
                return Err(Fault::new(
                    "incompatible_version",
                    "Server requires protocol version 1",
                ));
            }
            Request::ListApps => json!({ "apps": self.adapter.apps()? }),
            Request::Snapshot => {
                let windows: Vec<_> = self
                    .refresh()?
                    .into_iter()
                    .map(|window| {
                        json!({
                            "handle": self.handles[&window.id], "title": window.title,
                            "width": window.width, "height": window.height,
                        })
                    })
                    .collect();
                json!({ "windows": windows })
            }
            Request::Launch { app } => {
                let id = self.adapter.launch(&app)?;
                self.refresh()?;
                let handle = self.handles.get(&id).ok_or(Fault::new(
                    "window_unavailable",
                    "Launched application has no visible X11 window",
                ))?;
                json!({ "handle": handle })
            }
            Request::ResolveAttach { handle, input } => {
                let id = self.window(&handle)?;
                self.adapter.attach(id, input)?;
                let mut argv = vec![&self.executable[..], "stream", &handle];
                if input {
                    argv.push("--input");
                }
                json!({ "transport": "x11-bridge-stdio", "argv": argv })
            }
            Request::Stream { handle, input } => {
                let id = self.window(&handle)?;
                json!({ "argv": self.adapter.attach(id, input)?, "xauthority": std::env::var("XAUTHORITY").ok() })
            }
            Request::Close { handle } => {
                let id = self.window(&handle)?;
                self.adapter.close(id)?;
                json!({ "accepted": true })
            }
            Request::Unsupported => {
                return Err(Fault::new("unsupported", "Unknown control operation"));
            }
        })
    }
}

pub fn connection(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    service: &Mutex<Service>,
) -> io::Result<()> {
    let mut negotiated = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.take(MAX_REQUEST + 1).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let oversized = line.len() as u64 > MAX_REQUEST || !line.ends_with(b"\n");
        let result = if oversized {
            Err(Fault::new(
                "bad_request",
                "Expected a newline-terminated request of at most 8192 bytes",
            ))
        } else {
            match serde_json::from_slice::<Request>(&line) {
                Ok(Request::Hello { .. }) if negotiated => {
                    Err(Fault::new("bad_request", "Already negotiated"))
                }
                Ok(request @ Request::Hello { .. }) => {
                    let result = service.lock().expect("control state").execute(request);
                    negotiated = result.is_ok();
                    result
                }
                Ok(request) if negotiated => {
                    service.lock().expect("control state").execute(request)
                }
                Ok(_) => Err(Fault::new("handshake_required", "Send hello first")),
                Err(_) => Err(Fault::new("bad_request", "Invalid request JSON or fields")),
            }
        };
        let response = match result {
            Ok(value) => serde_json::json!({ "ok": value }),
            Err(error) => serde_json::json!({ "error": error }),
        };
        serde_json::to_writer(&mut *writer, &response)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        if oversized {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{io::Cursor, sync::Arc};

    #[derive(Default)]
    struct Desktop {
        live: bool,
        reused: bool,
        offline: bool,
    }

    struct Fake(Arc<Mutex<Desktop>>);

    impl Adapter for Fake {
        fn name(&self) -> &'static str {
            "fixture"
        }
        fn capabilities(&mut self) -> Result<Vec<&'static str>> {
            Ok(vec!["snapshot"])
        }
        fn apps(&mut self) -> Result<Vec<App>> {
            Ok(vec![App {
                id: "fixture.desktop".into(),
                name: "Fixture".into(),
            }])
        }
        fn inventory(&mut self) -> Result<(Vec<Window>, BTreeSet<u32>)> {
            let mut desktop = self.0.lock().unwrap();
            if desktop.offline {
                return Err(Fault::new("display_unavailable", "fixture offline"));
            }
            let windows = desktop
                .live
                .then(|| Window {
                    id: 7,
                    title: "term".into(),
                    width: 80,
                    height: 24,
                })
                .into_iter()
                .collect();
            let destroyed = std::mem::take(&mut desktop.reused)
                .then_some(7)
                .into_iter()
                .collect();
            Ok((windows, destroyed))
        }
        fn launch(&mut self, app: &str) -> Result<u32> {
            if app != "fixture.desktop" {
                return Err(Fault::new("bridge_failed", "fixture launch failed"));
            }
            self.0.lock().unwrap().live = true;
            Ok(7)
        }
        fn attach(&mut self, window: u32, input: bool) -> Result<Vec<String>> {
            if input {
                return Err(Fault::new("unsupported", "fixture cannot inject input"));
            }
            Ok(vec!["fixture-agent".into(), window.to_string()])
        }
        fn close(&mut self, window: u32) -> Result<()> {
            assert_eq!(window, 7);
            self.0.lock().unwrap().live = false;
            Ok(())
        }
    }

    fn fixture() -> (Arc<Mutex<Desktop>>, Mutex<Service>) {
        let desktop = Arc::new(Mutex::new(Desktop::default()));
        let service = Mutex::new(Service::new(
            Box::new(Fake(desktop.clone())),
            "generation".into(),
            "/bin/server".into(),
        ));
        (desktop, service)
    }

    fn exchange(service: &Mutex<Service>, lines: &[Value]) -> Vec<Value> {
        let mut output = Vec::new();
        let input = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        connection(&mut Cursor::new(input), &mut output, service).unwrap();
        BufRead::lines(Cursor::new(output))
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect()
    }

    #[test]
    fn negotiates_and_preserves_handles_across_connections() {
        let (desktop, service) = fixture();
        let responses = exchange(
            &service,
            &[
                json!({"op":"snapshot"}),
                json!({"op":"hello","version":2}),
                json!({"op":"hello","version":1}),
                json!({"op":"list_apps"}),
                json!({"op":"launch","app":"bad"}),
                json!({"op":"launch","app":"fixture.desktop"}),
                json!({"op":"resolve_attach","handle":"generation-1","input":true}),
                json!({"op":"resolve_attach","handle":"generation-1"}),
                json!({"op":"file_transfer"}),
            ],
        );
        assert_eq!(responses[0]["error"]["code"], "handshake_required");
        assert_eq!(responses[1]["error"]["code"], "incompatible_version");
        assert_eq!(responses[2]["ok"]["capabilities"], json!(["snapshot"]));
        assert_eq!(responses[3]["ok"]["apps"][0]["id"], "fixture.desktop");
        assert_eq!(responses[4]["error"]["code"], "bridge_failed");
        assert_eq!(responses[5]["ok"]["handle"], "generation-1");
        assert_eq!(responses[6]["error"]["code"], "unsupported");
        assert_eq!(
            responses[7]["ok"]["argv"],
            json!(["/bin/server", "stream", "generation-1"])
        );
        assert_eq!(responses[8]["error"]["code"], "unsupported");

        let snapshot = || {
            exchange(
                &service,
                &[json!({"op":"hello","version":1}), json!({"op":"snapshot"})],
            )
        };
        assert_eq!(snapshot()[1]["ok"]["windows"][0]["handle"], "generation-1");
        desktop.lock().unwrap().reused = true;
        assert_eq!(snapshot()[1]["ok"]["windows"][0]["handle"], "generation-2");
        desktop.lock().unwrap().offline = true;
        assert_eq!(snapshot()[1]["error"]["code"], "display_unavailable");
        desktop.lock().unwrap().offline = false;
        assert_eq!(snapshot()[1]["ok"]["windows"][0]["handle"], "generation-3");
        let closed = exchange(
            &service,
            &[
                json!({"op":"hello","version":1}),
                json!({"op":"close","handle":"generation-2"}),
                json!({"op":"close","handle":"generation-3"}),
                json!({"op":"snapshot"}),
            ],
        );
        assert_eq!(closed[1]["error"]["code"], "stale_handle");
        assert_eq!(closed[2]["ok"]["accepted"], true);
        assert_eq!(closed[3]["ok"]["windows"], json!([]));
    }

    #[test]
    fn rejects_oversized_and_unterminated_lines() {
        let (_, service) = fixture();
        for line in [vec![b'x'; 8193], b"{\"op\":\"snapshot\"}".to_vec()] {
            let mut output = Vec::new();
            connection(&mut Cursor::new(line), &mut output, &service).unwrap();
            let fault: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(fault["error"]["code"], "bad_request");
        }
    }
}
