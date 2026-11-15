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

/// In-memory duplex stream: reads come from `input`, writes land in `output`.
struct Duplex {
    input: std::io::Cursor<Vec<u8>>,
    output: Vec<u8>,
}

impl Duplex {
    fn new(input: Vec<u8>) -> Self {
        Self { input: std::io::Cursor::new(input), output: Vec::new() }
    }
    fn reply(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }
}

impl Read for Duplex {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for Duplex {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.output.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn request_line(cmd: &str) -> Vec<u8> {
    let req = Request { cmd: cmd.into(), args: vec!["echo".into()], dir: None };
    let mut line = serde_json::to_vec(&req).expect("serialize");
    line.push(b'\n');
    line
}

/// A request line past the cap is cut off and rejected, not buffered whole.
#[test]
fn oversized_request_line_is_rejected() {
    let (call_tx, _call_rx) = crossbeam_channel::unbounded::<IpcCall>();
    let mut stream = Duplex::new(vec![b'x'; 2 * 1024 * 1024]);
    serve_connection(&mut stream, &call_tx);
    assert!(stream.reply().contains("bad request"), "{}", stream.reply());
}

/// An empty connection (client closed without sending) writes nothing.
#[test]
fn empty_connection_gets_no_reply() {
    let (call_tx, _call_rx) = crossbeam_channel::unbounded::<IpcCall>();
    let mut stream = Duplex::new(Vec::new());
    serve_connection(&mut stream, &call_tx);
    assert!(stream.output.is_empty());
}

/// Two clients in flight at once each get the answer to their own request.
/// With one shared response channel the fast `split-pane` answer could be
/// consumed by the slower `list` client.
#[test]
fn concurrent_clients_get_their_own_reply() {
    let (call_tx, call_rx) = crossbeam_channel::unbounded::<IpcCall>();
    // Stand-in for the app: `list` is slow, `split-pane` instant.
    std::thread::spawn(move || {
        while let Ok(call) = call_rx.recv() {
            let reply = call.reply;
            match call.cmd {
                IpcCommand::ListPanes => {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(300));
                        let resp = Response { ok: true, pane_id: None, panes: Some(Vec::new()), error: None };
                        if let Err(e) = reply.send(resp) {
                            panic!("list reply: {e}");
                        }
                    });
                }
                IpcCommand::SplitPane { .. } => {
                    let resp = Response { ok: true, pane_id: Some(7), panes: None, error: None };
                    if let Err(e) = reply.send(resp) {
                        panic!("split reply: {e}");
                    }
                }
            }
        }
    });

    let list_tx = call_tx.clone();
    let list = std::thread::spawn(move || {
        let mut s = Duplex::new(request_line("list"));
        serve_connection(&mut s, &list_tx);
        s.reply()
    });
    std::thread::sleep(Duration::from_millis(50));
    let mut split = Duplex::new(request_line("split-pane"));
    serve_connection(&mut split, &call_tx);

    let list_reply = list.join().expect("list handler");
    assert!(split.reply().contains("\"pane_id\":7"), "split got: {}", split.reply());
    assert!(list_reply.contains("\"panes\":[]"), "list got: {list_reply}");
    assert!(!list_reply.contains("pane_id"), "list got split's reply: {list_reply}");
}
