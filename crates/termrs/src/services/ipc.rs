//! IPC server: named pipe (Windows) / Unix socket (Unix) for external tools.
//!
//! Protocol: JSON request line -> JSON response line.
//! Commands: `split-pane` (split focused pane, run command), `list` (pane status).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};

// File order (§7-module-map §3): §2 `Request`/`Response` types → §4
// `start_server`/`send_request` entries → §5 connection handlers → §7
// socket-path helpers.

/// Largest request line a client may send. Requests are a command name and a
/// few arguments; an unbounded `read_line` let any local process grow a
/// handler thread's buffer without limit.
const MAX_REQUEST_LINE: u64 = 1024 * 1024;

/// How long a handler waits for the UI thread to answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Request from an external CLI client.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Request {
    pub cmd: String,
    /// Command arguments for `split-pane` (e.g. ["cargo", "run"]).
    #[serde(default)]
    pub args: Vec<String>,
    /// Working directory for the new pane (defaults to focused pane's cwd).
    #[serde(default)]
    pub dir: Option<PathBuf>,
}

/// Response back to the CLI client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panes: Option<Vec<PaneInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One pane's status (for `list`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneInfo {
    pub pane_id: usize,
    pub workspace: usize,
    pub title: String,
    pub dead: bool,
    pub cwd: String,
}

/// Failure reply carrying `message`.
fn error_response(message: String) -> Response {
    Response { ok: false, pane_id: None, panes: None, error: Some(message) }
}

/// Serialize a response line. Our shapes are string-only (serialization is
/// infallible in practice), but a failure must log and skip the write —
/// never abort the server thread.
fn json_body(resp: &Response) -> Option<String> {
    match serde_json::to_string(resp) {
        Ok(body) => Some(body),
        Err(e) => {
            log::error!("ipc: cannot serialize response: {e}");
            None
        }
    }
}

/// Commands the IPC server sends to the app.
#[derive(Debug, Clone)]
pub enum IpcCommand {
    SplitPane { args: Vec<String>, dir: Option<PathBuf> },
    ListPanes,
}

/// One client call: the command plus the channel its answer goes back on.
/// A reply channel per call (rather than one shared channel) means two
/// clients talking at once can never receive each other's response.
pub struct IpcCall {
    pub cmd: IpcCommand,
    pub reply: Sender<Response>,
}

/// Handle returned by the IPC server (held by the app).
pub struct IpcServer {
    pub call_rx: Receiver<IpcCall>,
}

/// Environment variable pointing a client at the running instance's endpoint.
/// termrs sets it for every shell it spawns, like `$TMUX`.
pub const IPC_ENV: &str = "TERMRS_IPC";

/// Wrapper to make Windows pipe handles `Send`.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct SendHandle(usize);
#[cfg(windows)]
unsafe impl Send for SendHandle {}

/// Get the IPC pipe/socket path for this process.
pub fn ipc_path() -> PathBuf {
    let id = std::process::id();
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\termrs-{id}"))
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir().join(format!("termrs-{id}"))
    }
}

/// Directory where running servers advertise their endpoint. A client started
/// outside a termrs pane (no [`IPC_ENV`]) scans it to find the server, since
/// the endpoint itself is keyed by the *server's* pid.
fn registry_dir() -> PathBuf {
    std::env::temp_dir().join("termrs-ipc")
}

fn registry_file(pid: u32) -> PathBuf {
    registry_dir().join(format!("ipc-{pid}"))
}

/// Publish this process's endpoint so external clients can discover it.
fn register_endpoint(path: &Path) {
    let dir = registry_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!("ipc: cannot create registry dir {dir:?}: {e}");
        return;
    }
    let file = registry_file(std::process::id());
    if let Err(e) = std::fs::write(&file, path.to_string_lossy().as_bytes()) {
        log::warn!("ipc: cannot register endpoint {file:?}: {e}");
    }
}

/// A candidate endpoint plus the registry file that advertised it (if any),
/// so the client can drop stale entries when connecting fails.
struct Endpoint {
    path: PathBuf,
    registry: Option<PathBuf>,
}

/// Every advertised server, newest first, so the most recently launched
/// instance wins when several are running.
fn registered_endpoints() -> Vec<Endpoint> {
    let Ok(entries) = std::fs::read_dir(registry_dir()) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let file = entry.path();
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("ipc-") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        found.push((
            mtime,
            Endpoint {
                path: PathBuf::from(text),
                registry: Some(file),
            },
        ));
    }
    found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    found.into_iter().map(|(_, endpoint)| endpoint).collect()
}

/// Endpoints to try: the inherited [`IPC_ENV`] first (the exact instance the
/// pane belongs to), then every registered server as a fallback for stale
/// environment variables left behind by a quit instance.
fn endpoint_candidates() -> Vec<Endpoint> {
    let mut candidates = Vec::new();
    if let Some(raw) = std::env::var_os(IPC_ENV) {
        let raw = raw.to_string_lossy();
        let raw = raw.trim();
        if !raw.is_empty() {
            candidates.push(Endpoint {
                path: PathBuf::from(raw),
                registry: None,
            });
        }
    }
    for endpoint in registered_endpoints() {
        if !candidates.iter().any(|c| c.path == endpoint.path) {
            candidates.push(endpoint);
        }
    }
    candidates
}

/// Hand one command to the app and wait (bounded) for its answer.
fn dispatch(cmd: IpcCommand, call_tx: &Sender<IpcCall>) -> Response {
    let (reply, reply_rx) = crossbeam_channel::bounded::<Response>(1);
    if call_tx.send(IpcCall { cmd, reply }).is_err() {
        return error_response("termrs is shutting down".into());
    }
    reply_rx
        .recv_timeout(REPLY_TIMEOUT)
        .unwrap_or_else(|_| error_response("termrs did not answer in time".into()))
}

/// Serve one client: read a request line, run it, write one response line.
/// Shared by the Windows pipe and Unix socket listeners.
fn serve_connection<S: Read + Write>(stream: &mut S, call_tx: &Sender<IpcCall>) {
    let mut line = String::new();
    {
        // Borrowed, length-capped reader: read-ahead stays inside `stream`'s
        // ownership (the client sends its whole line before reading a reply).
        let mut reader = BufReader::new((&mut *stream).take(MAX_REQUEST_LINE));
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
    let resp = match serde_json::from_str::<Request>(&line) {
        Err(e) => error_response(format!("bad request: {e}")),
        Ok(req) => match req.cmd.as_str() {
            "split-pane" => dispatch(IpcCommand::SplitPane { args: req.args, dir: req.dir }, call_tx),
            "list" => dispatch(IpcCommand::ListPanes, call_tx),
            _ => error_response(format!("unknown cmd: {}", req.cmd)),
        },
    };
    if let Some(body) = json_body(&resp)
        && let Err(e) = writeln!(stream, "{body}")
    {
        log::debug!("ipc: reply write failed (cli gone?): {e}");
    }
}

/// Start the IPC server on a background thread. Returns the call receiver
/// for the app to poll.
pub fn start_server() -> IpcServer {
    let (call_tx, call_rx) = crossbeam_channel::unbounded::<IpcCall>();
    let path = ipc_path();
    register_endpoint(&path);

    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

            use windows_sys::Win32::System::Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            };
            const PIPE_ACCESS_DUPLEX: u32 = 0x00000003;

            let pipe_name: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            loop {
                let handle = unsafe {
                    CreateNamedPipeW(
                        pipe_name.as_ptr(),
                        PIPE_ACCESS_DUPLEX,
                        // Without REJECT_REMOTE_CLIENTS the pipe is reachable
                        // over SMB from other machines.
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                        PIPE_UNLIMITED_INSTANCES,
                        4096,
                        4096,
                        0,
                        std::ptr::null_mut(),
                    )
                };
                if handle == INVALID_HANDLE_VALUE {
                    log::error!("ipc: CreateNamedPipeW failed: {}", std::io::Error::last_os_error());
                    return;
                }
                log::info!("ipc: listening on {path:?}");
                let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
                if connected == 0 {
                    let err = std::io::Error::last_os_error();
                    // ERROR_PIPE_CONNECTED (233): a client connected between
                    // CreateNamedPipeW and ConnectNamedPipeW. That is success,
                    // not an error — closing here would drop the client.
                    if err.raw_os_error() != Some(233) {
                        log::error!("ipc: ConnectNamedPipe failed: {err}");
                        unsafe { CloseHandle(handle) };
                        continue;
                    }
                }
                let call_tx = call_tx.clone();
                let handle = SendHandle(handle as usize);
                std::thread::spawn(move || {
                    let SendHandle(handle) = handle;
                    // SAFETY: `handle` is the freshly accepted pipe instance,
                    // owned by this thread. `sock` is the ONLY `File` ever
                    // built from it, so the handle closes exactly once (when
                    // `sock` drops). A second `File` from the same handle
                    // would double-`CloseHandle` on thread exit.
                    let mut sock =
                        unsafe { std::fs::File::from_raw_handle(handle as *mut std::ffi::c_void) };
                    serve_connection(&mut sock, &call_tx);
                    // FlushFileBuffers on a pipe waits until the client has
                    // read what we wrote; DisconnectNamedPipe discards unread
                    // data, so without this a slow client could lose the reply.
                    if let Err(e) = sock.sync_all() {
                        log::debug!("ipc: flush before disconnect failed: {e}");
                    }
                    unsafe { DisconnectNamedPipe(handle as *mut std::ffi::c_void) };
                });
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;

            // Stale socket from a dead process; absence is the normal case.
            if let Err(e) = std::fs::remove_file(&path) {
                log::debug!("ipc: no stale socket to clear: {e}");
            }
            let listener = match std::os::unix::net::UnixListener::bind(&path) {
                Ok(l) => l,
                Err(e) => {
                    log::error!("ipc: cannot bind {path:?}: {e}");
                    return;
                }
            };
            // The socket lives in a shared temp dir; connecting needs write
            // permission, so owner-only keeps other users from driving panes.
            if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
                log::warn!("ipc: cannot restrict {path:?} to its owner: {e}");
            }
            log::info!("ipc: listening on {path:?}");
            for stream in listener.incoming() {
                match stream {
                    Ok(mut s) => {
                        let call_tx = call_tx.clone();
                        std::thread::spawn(move || {
                            // A client that connects and never sends a line
                            // must not park this thread forever.
                            if let Err(e) = s.set_read_timeout(Some(Duration::from_secs(10))) {
                                log::debug!("ipc: cannot set read timeout: {e}");
                            }
                            serve_connection(&mut s, &call_tx);
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    });

    IpcServer { call_rx }
}

/// Something the client can both write a request to and read a reply from.
trait Transport: std::io::Read + std::io::Write {}
impl<T: std::io::Read + std::io::Write> Transport for T {}

/// Connect to one endpoint. Kept separate so `send_request` can fall through
/// to the next registered server when one is stale.
#[cfg(windows)]
fn connect(path: &Path) -> Result<Box<dyn Transport>, String> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    let pipe_name: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            pipe_name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // One `File` owns the handle; reads and writes share it.
    let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
    Ok(Box::new(file))
}

#[cfg(not(windows))]
fn connect(path: &Path) -> Result<Box<dyn Transport>, String> {
    std::os::unix::net::UnixStream::connect(path)
        .map(|s| Box::new(s) as Box<dyn Transport>)
        .map_err(|e| e.to_string())
}

/// Connect, retrying briefly: a server registers its endpoint just before
/// its listener thread starts, so a client can race the first `CreateNamedPipeW`.
fn connect_retry(path: &Path) -> Result<Box<dyn Transport>, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        match connect(path) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                last_err = e;
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }
    Err(last_err)
}

/// Write one request line and read one response line.
fn exchange(stream: &mut dyn Transport, req: &Request) -> Result<Response, String> {
    let line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(b"\n").map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).map_err(|e| e.to_string())?;
    serde_json::from_str(&resp_line).map_err(|e| e.to_string())
}

/// Client: send a request and wait for the response. Uses [`IPC_ENV`] when
/// running inside a termrs pane, otherwise discovers a running server.
pub fn send_request(req: &Request) -> Result<Response, String> {
    let candidates = endpoint_candidates();
    if candidates.is_empty() {
        return Err("no running termrs instance found (is termrs running?)".into());
    }
    let mut last_err = None;
    for endpoint in candidates {
        match connect_retry(&endpoint.path) {
            Ok(mut stream) => return exchange(stream.as_mut(), req),
            Err(e) => {
                log::debug!("ipc: cannot connect to {:?}: {e}", endpoint.path);
                // Stale advertisement: drop it so later runs skip it.
                if let Some(file) = endpoint.registry
                    && let Err(e) = std::fs::remove_file(&file)
                {
                    log::debug!("ipc: cannot drop stale registry file {file:?}: {e}");
                }
                last_err = Some(format!(
                    "cannot connect to termrs at {:?} (is termrs running?)",
                    endpoint.path
                ));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "no running termrs instance found (is termrs running?)".into()))
}

#[cfg(test)]
#[path = "../test/ipc_tests.rs"]
mod tests;
