# Launchpad server

[![CI and release](https://github.com/omarchy-launchpad/launchpad-server/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/omarchy-launchpad/launchpad-server/actions/workflows/ci.yml)

Launchpad server is the per-user Linux control service for [Omarchy Launchpad](https://github.com/omarchy-launchpad/omarchy-remote-launchpad). It lists desktop apps, opens or reuses their X11 windows, assigns window handles, and requests window closure. It uses [x11-bridge](https://github.com/omarchy-launchpad/x11-bridge) for app discovery and launch, and the existing bridge protocol for frames and input.

## Install and connect

Install a versioned server binary under the guest account, for example at `~/.local/bin/launchpad-server-v0.1.0`. Install a compatible `x11-bridge-agent` at `~/.local/bin/x11-bridge-agent` or set `LAUNCHPAD_X11_BRIDGE` to its absolute UTF-8 path. The [SSH fixture](tests/Dockerfile) pins the tested bridge revision. The guest needs a local, authenticated X11 or Xwayland session. Bridge app launch needs XRes 1.2 and the desktop's GIO launcher. Capture needs Composite and Damage. Input additionally needs XTEST.

Open a control connection through the guest's existing SSH login:

```sh
printf '%s\n' '{"op":"hello","version":1}' '{"op":"snapshot"}' |
  ssh -T user@guest '~/.local/bin/launchpad-server-v0.1.0 connect'
```

The first connection starts the server using the login process's `DISPLAY`, `XAUTHORITY` and desktop environment. Supply a local display such as `:0` or `:0.0`. If `DISPLAY` is unset, startup reads graphical session variables from the user's systemd manager. This fallback requires `timeout` and `systemd-run`. The daemon uses that environment until it exits. On a graphical session change, close control connections and let it expire before reconnecting with the new environment.

## Lifecycle and account boundary

- `connect` relays standard input and output over a Unix socket under `~/.local/state/launchpad-server/`. The directory must belong to the guest account and have mode `0700`. The socket has mode `0600`. The guest account needs a stable home and a socket path shorter than 108 bytes. The server opens no TCP listener and requires no root privileges.
- Concurrent starts share one daemon and one graphical session per guest account. Each active control connection maintains its own protocol handshake. The daemon accepts up to 16 simultaneous control connections and serializes desktop operations.
- The daemon exits after 300 seconds with zero control connections, measured from the last disconnect. `LAUNCHPAD_IDLE_SECONDS` can override this on startup with an integer from 1 through 3600. An open control connection keeps it alive. Established bridge streams do not count as control connections.
- Idle exit and normal termination remove the socket. An exclusive lock prevents concurrent daemons. The next startup replaces a stale socket after an abrupt exit. App processes and already-open bridge streams have their own lifetimes.
- To upgrade, install the new binary at a new path, close control connections, wait for the old daemon to exit, and reconnect through the new path. While the old daemon is running, either binary's `connect` joins it. Keep its binary path available until the daemon exits so its returned stream commands still work.
- The Unix account and its X11 authorization are the trust boundary. Anyone who can run commands as that guest account and use its graphical session can use the service. Anyone signed into a different Unix account gets separate control state.

## Control protocol v1

Control messages are newline-delimited UTF-8 JSON objects over SSH stdio. The client sends one request per line, at most 8,192 bytes including the newline. The daemon sends one response per request in order and sends no unsolicited events. A response contains either `{"ok":{…}}` or `{"error":{"code":"…","message":"…"}}`. Branch on `code`. Treat messages as diagnostic text. EOF closes the control connection. A malformed JSON request gets `bad_request`. An oversized or unterminated line also closes the connection after the error.

| Request | Success payload |
| --- | --- |
| `{"op":"hello","version":1}` | `version` is 1, `generation` identifies the running daemon, `adapter` is `x11-bridge`, and `capabilities` lists the adapter's available operations. Send this first on every connection. |
| `{"op":"list_apps"}` | `apps` contains objects with the desktop entry's `id` and display `name`. |
| `{"op":"snapshot"}` | `windows` is the complete current list of visible X11 top-level windows, with `handle`, `title`, `width`, and `height` in guest pixels. Replace the previous list with this one. |
| `{"op":"launch","app":"org.example.App.desktop"}` | `handle` identifies the first visible window returned by the bridge's open operation. The bridge may reuse an existing app window. A failed response does not roll back an app that already started. |
| `{"op":"resolve_attach","handle":"…","input":false}` | `transport` is `x11-bridge-stdio` and `argv` is a guest command to execute in a second SSH channel under the same account. `input` defaults to false. |
| `{"op":"close","handle":"…"}` | `accepted` is true when the server sends the standard `WM_DELETE_WINDOW` request. The app can show a confirmation or ignore it. Poll `snapshot` to confirm its disappearance. |

Capabilities include `snapshot` and `close` for an authenticated display. The presence of the bridge and the required X11 extensions adds `list_apps`, `launch`, `resolve_attach`, and `input` as available. Capabilities describe the available path. A specific window or app can still reject an operation. Names beginning with `_` are reserved for internal transport.

### Handles and streams

Each successful snapshot enumerates mapped top-level windows. It uses the window manager's EWMH list when present and otherwise examines the root's direct children. It excludes override-redirect windows. An unchanged visible window keeps one opaque handle across client reconnects to the same daemon. A daemon restart invalidates every old handle. A window that disappears from an observed snapshot, is destroyed, or can no longer be tracked after a display error gets a fresh handle if found again. Clients should refresh after reconnect and on `stale_handle`.

To attach, call `resolve_attach` and execute the returned `argv` directly on the guest. When using SSH remote shell syntax, shell-quote each argument individually. The stream command validates the handle before starting the bridge and checks it again after the bridge subscribes to window destruction. It forwards the binary handshake only after both checks pass. Keep the control generation alive until the stream opens. If the window disappears or its ID is recycled during attach, refresh and resolve again. After the handshake, the bridge owns stream lifecycle. The guest stream process forwards bridge output directly to SSH using Linux splice when supported by the output descriptor. The control channel carries no frames or input. Use the bridge's binary protocol on the second channel. Input is opt-in and the raw window transport applies the bridge's focused-input checks.

Close requests are cooperative. The server sends no process-kill signal to apps and never kills an X11 client to close a window. Native Wayland windows, file transfer, VM shares and Finder drops are outside v1. The Mac client integration and its direct-bridge fallback are tracked in [OML-23](https://linear.app/dokotd/issue/OML-23).

### Error codes

| Code | Meaning |
| --- | --- |
| `bad_request` | Malformed input, invalid fields or second handshake. |
| `handshake_required` | Send a successful version handshake first. |
| `incompatible_version` | The server requires v1. This leaves the connection available for a new handshake. |
| `busy` | All control slots are occupied. The connection closes after the error. |
| `display_unavailable` | The server could not access or query the selected graphical session. |
| `unsupported` | Unknown operation or unavailable capability for the requested display or window. |
| `unknown_app` | The supplied desktop entry ID is absent from the current catalogue. |
| `bridge_failed` / `bridge_timeout` | The bridge failed, returned invalid data, or did not respond within the operation's deadline. |
| `window_unavailable` | The bridge returned a window that was already absent from the current inventory. |
| `stale_handle` | The handle no longer identifies a visible window. Refresh the snapshot. |

SSH, relay startup and stream launch errors can occur before a protocol response. Check the process exit status and stderr for those failures.

## Build and check

Install Rust with rustup. The repository pins the compiler version.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
docker build -f tests/Dockerfile -t launchpad-server-e2e .
docker run --rm --network none launchpad-server-e2e
```

The fixture uses real SSH, Xvfb, the pinned bridge and two unprivileged users. It tests app launch, frame delivery, opt-in input, reconnect, idle restart, account isolation and window close.

## Linux artifacts and releases

CI builds static x86-64 and ARM64 binaries on native Linux runners. Pull requests and pushes to `main` produce smoke-tested archives and SHA-256 checksum files. Builds from `main` and version tags carry GitHub build attestations.

To publish, update the version in `Cargo.toml` and `Cargo.lock`, land the change on `main`, and push the matching `v<version>` tag. CI verifies that the tag points to a commit on `main`, checks both archives and their provenance, and publishes them to [GitHub Releases](https://github.com/omarchy-launchpad/launchpad-server/releases).

To verify a downloaded archive on Linux, run these commands from its directory. Use the ARM64 filename on ARM64.

```sh
sha256sum --check launchpad-server-v0.1.0-linux-x86_64.tar.gz.sha256
gh attestation verify launchpad-server-v0.1.0-linux-x86_64.tar.gz \
  --repo omarchy-launchpad/launchpad-server \
  --signer-workflow omarchy-launchpad/launchpad-server/.github/workflows/ci.yml
```
