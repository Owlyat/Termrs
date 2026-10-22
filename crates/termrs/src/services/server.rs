//! HTTP server: remote control for termrs via REST API.
//!
//! Endpoints:
//!   POST /key        — send a key press to the focused pane
//!   POST /command    — type a full command string and press Enter
//!   POST /interrupt  — send Ctrl+C (SIGINT) to the focused pane
//!   GET  /status     — focused pane's screen (`?format=ansi` for SGR colors)
//!   GET  /panes      — JSON of every pane (across workspaces) with ANSI text
//!   GET  /screenshot — get PNG screenshot of the terminal

use crossbeam_channel::{Receiver, Sender};
use serde::Deserialize;
use tiny_http::{Header, Method, Request, Response, Server};

// File order (§7-module-map §3): §2 request/response types → §4
// `start_server` entry → §5 route handlers → §7 response helpers.

/// Reply to one HTTP request. A failed write means the client is gone:
/// routine on a LAN server, logged at debug, never fatal to the thread.
fn respond<R: std::io::Read>(request: Request, response: Response<R>) {
    if let Err(e) = request.respond(response) {
        log::debug!("http: respond failed (client gone?): {e}");
    }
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

/// Commands the HTTP server sends to the app.
#[derive(Debug, Clone)]
pub enum ServerCommand {
    KeyPress { key: String, modifier: Option<String> },
    RunCommand(String),
    /// Focused pane screen; `ansi` selects SGR-colored rows.
    GetStatus { ansi: bool },
    /// Every pane in every workspace, as a JSON document with ANSI rows.
    GetPanes,
    GetScreenshot,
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
    pub status_tx: Sender<String>,
    pub screenshot_tx: Sender<Vec<u8>>,
}

/// Start the HTTP server on a background thread.
pub fn start_server(addr: &str) -> Result<HttpServerHandle, String> {
    let server = Server::http(addr).map_err(|e| format!("cannot bind {addr}: {e}"))?;
    log::info!("http server listening on {addr}");

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<ServerCommand>();
    let (status_tx, status_rx) = crossbeam_channel::unbounded::<String>();
    let (screenshot_tx, screenshot_rx) = crossbeam_channel::unbounded::<Vec<u8>>();

    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let cmd_tx = cmd_tx.clone();
            let status_rx = status_rx.clone();
            let screenshot_rx = screenshot_rx.clone();
            std::thread::spawn(move || {
                handle_request(request, cmd_tx, status_rx, screenshot_rx);
            });
        }
    });

    Ok(HttpServerHandle {
        cmd_rx,
        status_tx,
        screenshot_tx,
    })
}

fn handle_request(
    mut request: Request,
    cmd_tx: Sender<ServerCommand>,
    status_rx: Receiver<String>,
    screenshot_rx: Receiver<Vec<u8>>,
) {
    let url = request.url().to_string();
    let method = request.method().clone();
    // Routes are matched on the path; the query string carries options.
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));

    match (method, path) {
        (Method::Post, "/key") => {
            let mut body = String::new();
            if request.as_reader().read_to_string(&mut body).is_err() {
                respond(request, Response::from_string("bad request").with_status_code(400));
                return;
            }
            let key_req: KeyRequest = match serde_json::from_str(&body) {
                Ok(r) => r,
                Err(e) => {
                    respond(request, Response::from_string(format!("bad json: {e}")).with_status_code(400));
                    return;
                }
            };
            if cmd_tx.send(ServerCommand::KeyPress { key: key_req.key, modifier: key_req.modifier }).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            respond(request, Response::from_string("ok"));
        }
        (Method::Get, "/status") => {
            let ansi = query_has_ansi(query);
            if cmd_tx.send(ServerCommand::GetStatus { ansi }).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            match status_rx.recv() {
                Ok(text) => {
                    respond(request, Response::from_string(text));
                }
                Err(_) => {
                    respond(request, Response::from_string("timeout").with_status_code(500));
                }
            }
        }
        (Method::Get, "/panes") => {
            if cmd_tx.send(ServerCommand::GetPanes).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            match status_rx.recv() {
                Ok(json) => {
                    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .ok();
                    let response = Response::from_string(json);
                    match header {
                        Some(h) => respond(request, response.with_header(h)),
                        None => respond(request, response),
                    }
                }
                Err(_) => {
                    respond(request, Response::from_string("timeout").with_status_code(500));
                }
            }
        }
        (Method::Post, "/interrupt") => {
            if cmd_tx.send(ServerCommand::KeyPress { key: "c".to_string(), modifier: Some("Ctrl".to_string()) }).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            respond(request, Response::from_string("ok"));
        }
        (Method::Post, "/command") => {
            let mut body = String::new();
            if request.as_reader().read_to_string(&mut body).is_err() {
                respond(request, Response::from_string("bad request").with_status_code(400));
                return;
            }
            let cmd_req: CommandRequest = match serde_json::from_str(&body) {
                Ok(r) => r,
                Err(e) => {
                    respond(request, Response::from_string(format!("bad json: {e}")).with_status_code(400));
                    return;
                }
            };
            if cmd_tx.send(ServerCommand::RunCommand(cmd_req.command)).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            respond(request, Response::from_string("ok"));
        }
        (Method::Post, "/quit") => {
            if cmd_tx.send(ServerCommand::Quit).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            respond(request, Response::from_string("ok"));
        }
        (Method::Get, "/screenshot") => {
            if cmd_tx.send(ServerCommand::GetScreenshot).is_err() {
                respond(request, Response::from_string("server error").with_status_code(500));
                return;
            }
            match screenshot_rx.recv() {
                Ok(png) => match Header::from_bytes(&b"Content-Type"[..], &b"image/png"[..]) {
                    Ok(header) => {
                        respond(request, Response::from_data(png).with_header(header));
                    }
                    Err(_) => {
                        // Static bytes: unreachable in practice, but a 500
                        // beats an abort if tiny_http ever rejects them.
                        log::error!("http: cannot build PNG content header");
                        respond(request, Response::from_string("server error").with_status_code(500));
                    }
                },
                Err(_) => {
                    respond(request, Response::from_string("timeout").with_status_code(500));
                }
            }
        }
        _ => {
            respond(request, Response::from_string("not found").with_status_code(404));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::query_has_ansi;

    #[test]
    fn format_ansi_is_detected_case_insensitively() {
        assert!(query_has_ansi("format=ansi"));
        assert!(query_has_ansi("foo=1&format=ANSI"));
        assert!(query_has_ansi("format= ansi "));
        assert!(!query_has_ansi(""));
        assert!(!query_has_ansi("format=plain"));
        assert!(!query_has_ansi("noformat=ansi"));
    }
}
