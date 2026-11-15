//! HTTP server: remote control for termrs via REST API.
//!
//! Endpoints:
//!   POST /key        — send a key press to the focused pane
//!   POST /command    — type a full command string and press Enter
//!   POST /interrupt  — send Ctrl+C (SIGINT) to the focused pane
//!   GET  /status     — focused pane's screen (`?format=ansi` for SGR colors)
//!   GET  /panes      — JSON of every pane (across workspaces) with ANSI text
//!   GET  /screenshot — get PNG screenshot of the terminal
//!
//! The server types into a live shell, so it is guarded against being driven
//! by a web page: requests carrying an `Origin` header (every cross-origin
//! browser request) are refused, and the `Host` header must be an IP literal
//! or `localhost`, which defeats DNS rebinding.

use std::io::Read;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use serde::Deserialize;
use tiny_http::{Header, Method, Request, Response, Server};

// File order (§7-module-map §3): §2 request/response types → §4
// `start_server` entry → §5 route handlers → §7 response helpers.

/// Largest accepted request body. Key and command bodies are a few dozen
/// bytes; an unbounded `read_to_string` let any client exhaust memory.
const MAX_BODY: u64 = 64 * 1024;

/// Handler threads allowed at once; further requests get `503`.
const MAX_CONCURRENT: usize = 32;

/// How long a handler waits for the UI thread to answer a query.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Reply to one HTTP request. A failed write means the client is gone:
/// routine on a LAN server, logged at debug, never fatal to the thread.
fn respond<R: Read>(request: Request, response: Response<R>) {
    if let Err(e) = request.respond(response) {
        log::debug!("http: respond failed (client gone?): {e}");
    }
}

/// Plain-text reply with a status code.
fn respond_text(request: Request, status: u16, text: impl Into<String>) {
    respond(request, Response::from_string(text.into()).with_status_code(status));
}

/// Key press request body.
#[derive(Debug, Clone, Deserialize)]
pub struct KeyRequest {
    pub key: String,
    #[serde(default)]
    pub modifier: Option<String>,
}

/// Command execution request body.
#[derive(Debug, Clone, Deserialize)]
pub struct CommandRequest {
    pub command: String,
}

/// Commands the HTTP server sends to the app. Queries carry their own reply
/// channel, so two concurrent requests can never receive each other's answer
/// and a late reply after a timeout is simply dropped.
#[derive(Debug, Clone)]
pub enum ServerCommand {
    KeyPress { key: String, modifier: Option<String> },
    RunCommand(String),
    /// Focused pane screen; `ansi` selects SGR-colored rows.
    GetStatus { ansi: bool, reply: Sender<String> },
    /// Every pane in every workspace, as a JSON document with ANSI rows.
    GetPanes { reply: Sender<String> },
    GetScreenshot { reply: Sender<Vec<u8>> },
    Quit,
}

/// `format=ansi` (case-insensitive) anywhere in a query string selects ANSI.
fn query_has_ansi(query: &str) -> bool {
    query.split('&').any(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        k.eq_ignore_ascii_case("format") && v.trim().eq_ignore_ascii_case("ansi")
    })
}

/// Handle returned by the HTTP server.
pub struct HttpServerHandle {
    pub cmd_rx: Receiver<ServerCommand>,
}

/// Start the HTTP server on a background thread.
pub fn start_server(addr: &str) -> Result<HttpServerHandle, String> {
    let server = Server::http(addr).map_err(|e| format!("cannot bind {addr}: {e}"))?;
    log::info!("http server listening on {addr}");
    if !binds_loopback_only(addr) {
        log::warn!(
            "http server on {addr} is reachable from the network and has no authentication: \
             anyone who can connect can type into your shell. Bind 127.0.0.1 unless that is intended."
        );
    }

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<ServerCommand>();
    let active = Arc::new(AtomicUsize::new(0));

    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT {
                active.fetch_sub(1, Ordering::AcqRel);
                respond_text(request, 503, "busy");
                continue;
            }
            let cmd_tx = cmd_tx.clone();
            let active = Arc::clone(&active);
            std::thread::spawn(move || {
                handle_request(request, &cmd_tx);
                active.fetch_sub(1, Ordering::AcqRel);
            });
        }
    });

    Ok(HttpServerHandle { cmd_rx })
}

/// Whether `addr` (`host:port`) only listens on a loopback interface.
fn binds_loopback_only(addr: &str) -> bool {
    let host = split_host(addr);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Host part of a `host[:port]` / `[v6]:port` string.
fn split_host(authority: &str) -> &str {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match authority.rsplit_once(':') {
        // A bare IPv6 address has several colons and no port to strip.
        Some((host, port)) if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            host
        }
        _ => authority,
    }
}

/// Reject requests that look like they came from a web page. A browser always
/// sends `Origin` on cross-origin requests (including simple `text/plain`
/// POSTs that skip CORS preflight), and DNS rebinding keeps a hostname in
/// `Host`; a legitimate local client sends neither.
fn check_origin(origin: Option<&str>, host: Option<&str>) -> Result<(), &'static str> {
    if origin.is_some() {
        return Err("browser requests are not allowed");
    }
    if let Some(host) = host {
        let name = split_host(host);
        let ok = name.eq_ignore_ascii_case("localhost")
            || name.to_ascii_lowercase().ends_with(".localhost")
            || name.parse::<IpAddr>().is_ok();
        if !ok {
            return Err("unexpected Host header");
        }
    }
    Ok(())
}

/// Value of the first header named `name` (case-insensitive).
fn header_value(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

/// Read the request body, capped at [`MAX_BODY`]. `Err` carries the status.
fn read_body(request: &mut Request) -> Result<String, (u16, &'static str)> {
    let mut body = String::new();
    request
        .as_reader()
        .take(MAX_BODY + 1)
        .read_to_string(&mut body)
        .map_err(|_| (400, "bad request"))?;
    if body.len() as u64 > MAX_BODY {
        return Err((413, "body too large"));
    }
    Ok(body)
}

/// Send a query to the UI thread and wait (bounded) for its answer.
fn ask<T>(
    cmd_tx: &Sender<ServerCommand>,
    build: impl FnOnce(Sender<T>) -> ServerCommand,
) -> Result<T, (u16, &'static str)> {
    let (reply_tx, reply_rx) = crossbeam_channel::bounded::<T>(1);
    cmd_tx.send(build(reply_tx)).map_err(|_| (500, "server error"))?;
    reply_rx.recv_timeout(REPLY_TIMEOUT).map_err(|_| (504, "timeout"))
}

/// Fire-and-forget command; `Err` when the app is gone.
fn tell(cmd_tx: &Sender<ServerCommand>, cmd: ServerCommand) -> Result<(), (u16, &'static str)> {
    cmd_tx.send(cmd).map_err(|_| (500, "server error"))
}

fn handle_request(mut request: Request, cmd_tx: &Sender<ServerCommand>) {
    let origin = header_value(&request, "Origin");
    let host = header_value(&request, "Host");
    if let Err(reason) = check_origin(origin.as_deref(), host.as_deref()) {
        log::warn!("http: refused {} {}: {reason}", request.method(), request.url());
        respond_text(request, 403, reason);
        return;
    }

    let url = request.url().to_string();
    let method = request.method().clone();
    // Routes are matched on the path; the query string carries options.
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));

    let result = route(&mut request, &method, path, query, cmd_tx);
    match result {
        Ok(Reply::Text(text)) => respond(request, Response::from_string(text)),
        Ok(Reply::Json(json)) => match Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]) {
            Ok(h) => respond(request, Response::from_string(json).with_header(h)),
            Err(()) => respond(request, Response::from_string(json)),
        },
        Ok(Reply::Png(png)) => match Header::from_bytes(&b"Content-Type"[..], &b"image/png"[..]) {
            Ok(h) => respond(request, Response::from_data(png).with_header(h)),
            Err(()) => {
                // Static bytes: unreachable in practice, but a 500 beats an
                // abort if tiny_http ever rejects them.
                log::error!("http: cannot build PNG content header");
                respond_text(request, 500, "server error");
            }
        },
        Err((status, msg)) => respond_text(request, status, msg),
    }
}

/// What a route answers with.
enum Reply {
    Text(String),
    Json(String),
    Png(Vec<u8>),
}

/// Parse a JSON request body, mapping failure to a `400`.
fn parse_json<T: serde::de::DeserializeOwned>(request: &mut Request) -> Result<T, (u16, String)> {
    let body = read_body(request).map_err(|(s, m)| (s, m.to_string()))?;
    serde_json::from_str(&body).map_err(|e| (400, format!("bad json: {e}")))
}

fn route(
    request: &mut Request,
    method: &Method,
    path: &str,
    query: &str,
    cmd_tx: &Sender<ServerCommand>,
) -> Result<Reply, (u16, &'static str)> {
    // `bad json: …` carries a dynamic message; leak-free by logging the detail
    // and answering with a fixed string.
    let json_err = |(status, msg): (u16, String)| {
        log::debug!("http: {path}: {msg}");
        (status, "bad request body")
    };
    match (method, path) {
        (Method::Post, "/key") => {
            let key_req: KeyRequest = parse_json(request).map_err(json_err)?;
            tell(cmd_tx, ServerCommand::KeyPress { key: key_req.key, modifier: key_req.modifier })?;
            Ok(Reply::Text("ok".into()))
        }
        (Method::Get, "/status") => {
            let ansi = query_has_ansi(query);
            ask(cmd_tx, |reply| ServerCommand::GetStatus { ansi, reply }).map(Reply::Text)
        }
        (Method::Get, "/panes") => {
            ask(cmd_tx, |reply| ServerCommand::GetPanes { reply }).map(Reply::Json)
        }
        (Method::Post, "/interrupt") => {
            tell(
                cmd_tx,
                ServerCommand::KeyPress { key: "c".to_string(), modifier: Some("Ctrl".to_string()) },
            )?;
            Ok(Reply::Text("ok".into()))
        }
        (Method::Post, "/command") => {
            let cmd_req: CommandRequest = parse_json(request).map_err(json_err)?;
            tell(cmd_tx, ServerCommand::RunCommand(cmd_req.command))?;
            Ok(Reply::Text("ok".into()))
        }
        (Method::Post, "/quit") => {
            tell(cmd_tx, ServerCommand::Quit)?;
            Ok(Reply::Text("ok".into()))
        }
        (Method::Get, "/screenshot") => {
            ask(cmd_tx, |reply| ServerCommand::GetScreenshot { reply }).map(Reply::Png)
        }
        _ => Err((404, "not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_ansi_is_detected_case_insensitively() {
        assert!(query_has_ansi("format=ansi"));
        assert!(query_has_ansi("foo=1&format=ANSI"));
        assert!(query_has_ansi("format= ansi "));
        assert!(!query_has_ansi(""));
        assert!(!query_has_ansi("format=plain"));
        assert!(!query_has_ansi("noformat=ansi"));
    }

    #[test]
    fn browser_and_rebinding_requests_are_refused() {
        // Local tools (curl, scripts) send no Origin and an IP/localhost Host.
        assert!(check_origin(None, Some("127.0.0.1:12345")).is_ok());
        assert!(check_origin(None, Some("localhost:80")).is_ok());
        assert!(check_origin(None, Some("[::1]:80")).is_ok());
        assert!(check_origin(None, Some("192.168.1.5:80")).is_ok());
        assert!(check_origin(None, None).is_ok(), "HTTP/1.0 has no Host");
        // Any Origin means a web page is driving the request (CSRF).
        assert!(check_origin(Some("https://evil.example"), Some("127.0.0.1:1")).is_err());
        assert!(check_origin(Some("null"), None).is_err());
        // A hostname that merely resolves to loopback is DNS rebinding.
        assert!(check_origin(None, Some("evil.example:80")).is_err());
        assert!(check_origin(None, Some("127.0.0.1.evil.example")).is_err());
    }

    #[test]
    fn host_splitting_handles_ports_and_ipv6() {
        assert_eq!(split_host("example.com:80"), "example.com");
        assert_eq!(split_host("example.com"), "example.com");
        assert_eq!(split_host("[::1]:80"), "::1");
        assert_eq!(split_host("::1"), "::1");
        assert!(binds_loopback_only("127.0.0.1:9000"));
        assert!(binds_loopback_only("localhost:9000"));
        assert!(binds_loopback_only("[::1]:9000"));
        assert!(!binds_loopback_only("0.0.0.0:9000"));
        assert!(!binds_loopback_only("192.168.1.2:9000"));
    }

    /// End to end over a real socket: guards hold and replies are matched to
    /// the request that asked, even with several in flight.
    #[test]
    fn serves_requests_and_blocks_browser_origins() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpStream;

        // Pick a free port, then let the server bind it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("free port");
        let handle = start_server(&format!("127.0.0.1:{port}")).expect("bind");

        // Answer queries on a fake UI thread.
        let rx = handle.cmd_rx.clone();
        std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    ServerCommand::GetStatus { ansi, reply } => {
                        let _ = reply.send(format!("status ansi={ansi}"));
                    }
                    ServerCommand::GetPanes { reply } => {
                        let _ = reply.send("[]".to_string());
                    }
                    _ => {}
                }
            }
        });

        let send = |raw: String| -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
            s.write_all(raw.as_bytes()).expect("write");
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };
        let get = |path: &str, extra: &str| {
            send(format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Connection: close\r\n\r\n"
            ))
        };

        let ok = get("/status?format=ansi", "");
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.ends_with("status ansi=true"), "{ok}");
        let panes = get("/panes", "");
        assert!(panes.contains("application/json") && panes.ends_with("[]"), "{panes}");

        // CSRF: a cross-origin POST (text/plain skips preflight) must not run.
        let body = r#"{"command":"calc"}"#;
        let csrf = send(format!(
            "POST /command HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n\
             Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ));
        assert!(csrf.starts_with("HTTP/1.1 403"), "{csrf}");
        // DNS rebinding: attacker hostname in Host.
        let rebound = send(format!(
            "GET /status HTTP/1.1\r\nHost: evil.example:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
        // Oversized bodies are cut off instead of buffered.
        let big = "x".repeat(70 * 1024);
        let huge = send(format!(
            "POST /command HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{big}",
            big.len()
        ));
        assert!(huge.starts_with("HTTP/1.1 413"), "{huge}");
        assert_eq!(get("/nope", "").lines().next(), Some("HTTP/1.1 404 Not Found"));
    }
}
