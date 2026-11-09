//! IPC transport tests. These start the real pipe/socket server but never
//! touch the app, so they run without a window.

use super::*;

#[test]
fn client_discovers_started_server_and_gets_its_reply() {
    let server = start_server();
    // A command the server itself rejects: it never waits on the app, so
    // this exercises registration + connect + request/response end to end.
    let resp = send_request(&Request {
        cmd: "definitely-not-a-command".into(),
        args: Vec::new(),
        dir: None,
    })
    .expect("client should reach the server that just started");
    assert!(!resp.ok);
    let err = resp.error.unwrap_or_default();
    assert!(err.contains("unknown cmd"), "unexpected response: {err}");
    drop(server);
}
