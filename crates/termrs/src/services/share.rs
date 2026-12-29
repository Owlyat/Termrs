//! Per-pane terminal sharing over iroh (peer-to-peer QUIC).
//!
//! `Share terminal` starts a fresh iroh [`Endpoint`] + [`Router`] for the
//! focused pane and shows a ticket/link. A viewer (the termrs share page, with
//! iroh compiled to WebAssembly) dials the endpoint, receives a snapshot of the
//! pane plus a live stream of its output, and — if it is the first controller —
//! can type back. Closing sharing drops the endpoint and invalidates the
//! ticket. There is deliberately no way to run arbitrary host commands; a
//! viewer only ever drives the shared pane.
//!
//! Like the MCP server, the iroh accept loop runs on the window's tokio
//! runtime, but every touch of pane state is marshalled to the UI thread over a
//! crossbeam [`ShareQuery`] with a oneshot reply, answered in
//! [`crate::app::App::poll_share`].

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{Connection, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointId};
use iroh_tickets::endpoint::EndpointTicket;
use qrcode::{Color as QrColor, EcLevel, QrCode};
use termrs_share_proto::{ALPN, Frame, LEN_PREFIX, MAX_BODY, Mode, body_len};

// File order (§7-module-map §3): §2 `ShareQuery`/`ShareReply` types → §4
// `start_sharing` entry → §5 accept loop + frame handlers → §7 link/code
// helpers.

/// Capacity of the pane-output broadcast ring. A viewer that falls behind by
/// more than this gets a fresh snapshot instead of every missed byte.
const OUT_CAPACITY: usize = 2048;

/// Largest handshake frame accepted. `Hello` is 8 bytes plus a ≤64 KiB code;
/// nothing else is legitimate before the code check, and allocating 16 MiB for
/// an unauthenticated peer is a trivial memory DoS.
const MAX_HELLO_BODY: usize = 96 * 1024;

/// Largest frame a connected viewer may send afterwards (paste/keystrokes).
const MAX_VIEWER_BODY: usize = 4 * 1024 * 1024;

/// How long a peer may take to send its handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// White border around the QR matrix, in modules. Four is the QR spec's
/// quiet zone and keeps phone cameras reliable against a dark popup border.
const QR_QUIET_MODULES: usize = 4;

/// Wrong codes allowed before the session locks itself against further
/// guesses (a 6-character code has ~10^9 combinations; this keeps guessing
/// impractical without locking out a mistyped code).
const MAX_BAD_CODES: usize = 20;

/// A request from a share connection to the UI thread.
pub struct ShareQuery {
    pub pane_id: usize,
    pub kind: ShareQueryKind,
    /// UI thread fills this in; the connection awaits it.
    pub reply: tokio::sync::oneshot::Sender<ShareReply>,
}

/// What a share connection wants the UI thread to do.
pub enum ShareQueryKind {
    /// Full-screen redraw at the given viewer size (`0, 0` = pane's own size).
    Snapshot { cols: u16, rows: u16 },
    /// Keystrokes/paste from the controller, to write into the pane.
    Input(Vec<u8>),
}

/// The UI thread's answer.
pub enum ShareReply {
    Bytes(Vec<u8>),
    Ok,
    Err(String),
}

/// State shared between the UI thread and the running iroh accept loop.
#[derive(Debug)]
pub struct ShareShared {
    pub pane_id: usize,
    /// Session code a viewer must present; empty disables the check.
    pub code: String,
    /// When false, every viewer is read-only.
    pub allow_control: bool,
    /// Raw PTY output fanned out to connected viewers.
    pub out_tx: tokio::sync::broadcast::Sender<Vec<u8>>,
    pub(crate) query_tx: crossbeam_channel::Sender<ShareQuery>,
    /// The single viewer allowed to type, once one has claimed it.
    pub(crate) controller: Mutex<Option<EndpointId>>,
    /// Wrong session codes seen (guards against guessing the code).
    pub(crate) bad_codes: AtomicUsize,
}

impl ShareShared {
    async fn query(&self, kind: ShareQueryKind) -> Result<ShareReply, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.query_tx
            .send(ShareQuery {
                pane_id: self.pane_id,
                kind,
                reply: tx,
            })
            .map_err(|e| format!("pane is gone: {e}"))?;
        rx.await.map_err(|e| format!("pane did not answer: {e}"))
    }

    /// Ask the UI thread for a full-screen redraw.
    pub async fn snapshot(&self, cols: u16, rows: u16) -> Result<Vec<u8>, String> {
        match self.query(ShareQueryKind::Snapshot { cols, rows }).await? {
            ShareReply::Bytes(b) => Ok(b),
            ShareReply::Err(e) => Err(e),
            _ => Err("pane returned no snapshot".into()),
        }
    }

    /// Send input bytes to the UI thread for writing into the pane.
    pub async fn input(&self, bytes: Vec<u8>) -> Result<(), String> {
        match self.query(ShareQueryKind::Input(bytes)).await? {
            ShareReply::Err(e) => Err(e),
            _ => Ok(()),
        }
    }

    /// Claim the controller slot for `id`. The first claimant wins; it keeps
    /// control on reconnect, and other viewers stay read-only.
    pub(crate) fn claim_controller(&self, id: &EndpointId) -> bool {
        if !self.allow_control {
            return false;
        }
        let mut guard = self.controller.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            None => {
                *guard = Some(*id);
                true
            }
            Some(current) => current == id,
        }
    }

    pub(crate) fn release_controller(&self, id: &EndpointId) {
        let mut guard = self.controller.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref() == Some(id) {
            *guard = None;
        }
    }
}

/// A running share session owned by one pane.
pub struct ShareSession {
    pub code: String,
    /// iroh ticket locating the endpoint (the "code" a viewer pastes).
    pub ticket: String,
    /// Ready-to-share link (page URL with the ticket/code in the fragment).
    pub link: String,
    pub shared: Arc<ShareShared>,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ShareSession {
    /// Ask the endpoint to shut down. Idempotent.
    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take()
            && tx.send(()).is_err() {
                // Server task already gone: the idempotent-stop race.
                log::debug!("share: stop signal dropped (already stopped)");
            }
    }
}

/// Modal QR state for a live share session. The link is encoded once when the
/// overlay opens so drawing only walks a precomputed boolean matrix.
#[derive(Debug, Clone)]
pub struct ShareQr {
    pub pane_id: usize,
    pub code: String,
    pub link: String,
    /// Transient overlay footer note (e.g. "link copied").
    pub notice: Option<String>,
    modules: Vec<bool>,
    side: usize,
}

impl ShareQr {
    /// Encode `link` as a QR matrix, padded with a white quiet zone.
    pub fn new(pane_id: usize, code: &str, link: &str) -> Result<Self, String> {
        // Level L keeps the symbol as small as possible; the overlay is shown
        // on a clean screen, not printed or damaged.
        let qr = QrCode::with_error_correction_level(link.as_bytes(), EcLevel::L)
            .map_err(|e| format!("QR encode failed: {e}"))?;
        let width = qr.width();
        let side = width
            .checked_add(QR_QUIET_MODULES.saturating_mul(2))
            .ok_or_else(|| "QR matrix too large".to_string())?;
        let cells = side
            .checked_mul(side)
            .ok_or_else(|| "QR matrix too large".to_string())?;
        let mut modules = vec![false; cells];
        for (i, color) in qr.into_colors().into_iter().enumerate() {
            if color != QrColor::Dark {
                continue;
            }
            let x = i % width;
            let y = i / width;
            let idx = y
                .saturating_add(QR_QUIET_MODULES)
                .saturating_mul(side)
                .saturating_add(x.saturating_add(QR_QUIET_MODULES));
            if let Some(cell) = modules.get_mut(idx) {
                *cell = true;
            }
        }
        Ok(Self {
            pane_id,
            code: code.to_string(),
            link: link.to_string(),
            notice: None,
            modules,
            side,
        })
    }

    /// Matrix width/height in modules, quiet zone included.
    pub fn side(&self) -> usize {
        self.side
    }

    /// Number of terminal rows the matrix needs (two module rows per cell via
    /// the upper-half block glyph).
    pub fn rows(&self) -> usize {
        self.side.div_ceil(2)
    }

    /// Whether module `(x, y)` is dark. Out-of-bounds modules are light, which
    /// supplies the empty lower half of the last row when `side` is odd.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        if x >= self.side || y >= self.side {
            return false;
        }
        self.modules
            .get(y.saturating_mul(self.side).saturating_add(x))
            .copied()
            .unwrap_or(false)
    }
}

/// A short, unambiguous session code (no `0/O/1/I`).
pub fn generate_code(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let len = len.clamp(4, 16);
    (0..len)
        .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Build the link a viewer opens: the page URL with `#ticket=…&code=…`.
/// Without a page URL the ticket itself is returned (paste it into the page).
pub(crate) fn build_link(page_url: &str, ticket: &str, code: &str) -> String {
    let base = page_url.trim();
    if base.is_empty() {
        ticket.to_string()
    } else {
        format!("{base}#ticket={ticket}&code={code}")
    }
}

/// Start sharing `pane_id`. Binds a fresh iroh endpoint on `rt` and returns as
/// soon as it is ready, along with the ticket/link to show.
pub fn start(
    rt: &tokio::runtime::Handle,
    query_tx: crossbeam_channel::Sender<ShareQuery>,
    pane_id: usize,
    code: String,
    page_url: &str,
    allow_control: bool,
) -> Result<ShareSession, String> {
    let (out_tx, _keep) = tokio::sync::broadcast::channel::<Vec<u8>>(OUT_CAPACITY);
    let shared = Arc::new(ShareShared {
        pane_id,
        code: code.clone(),
        allow_control,
        out_tx,
        query_tx,
        controller: Mutex::new(None),
        bad_codes: AtomicUsize::new(0),
    });

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<String, String>>();
    let handler = ShareHandler {
        shared: Arc::clone(&shared),
    };

    rt.spawn(async move {
        let endpoint = match Endpoint::builder(presets::N0).bind().await {
            Ok(e) => e,
            Err(e) => {
                if ready_tx.send(Err(format!("iroh bind failed: {e}"))).is_err() {
                    log::warn!("share: bind-failure reply dropped (caller gone)");
                }
                return;
            }
        };
        // `bind()` returns before a home relay is chosen; wait until we are
        // online so the ticket carries a relay URL. Browsers are relay-only,
        // so without this they cannot dial the endpoint.
        endpoint.online().await;
        let ticket = EndpointTicket::new(endpoint.addr()).to_string();
        let router = Router::builder(endpoint)
            .accept(ALPN, handler)
            .spawn();
        if ready_tx.send(Ok(ticket)).is_err() {
            log::warn!("share: ticket reply dropped (caller gave up)");
        }
        if stop_rx.await.is_err() {
            // Stop handle dropped without stopping (pane closed): routine.
            log::debug!("share: stop channel closed without signal");
        }
        if let Err(e) = router.shutdown().await {
            log::warn!("share pane {pane_id}: endpoint shutdown failed: {e:?}");
        }
        log::info!("share pane {pane_id}: endpoint closed");
    });

    match ready_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(ticket)) => {
            let link = build_link(page_url, &ticket, &code);
            Ok(ShareSession {
                code,
                ticket,
                link,
                shared,
                stop_tx: Some(stop_tx),
            })
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err("iroh endpoint did not start in time".into()),
    }
}

/// iroh protocol handler: one per share session.
#[derive(Debug)]
struct ShareHandler {
    shared: Arc<ShareShared>,
}

impl ProtocolHandler for ShareHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        if let Err(e) = self.handle(connection).await {
            log::warn!("share: connection ended: {e}");
        }
        Ok(())
    }
}

impl ShareHandler {
    async fn handle(&self, conn: Connection) -> Result<(), String> {
        let remote = conn.remote_id();
        let (mut send, mut recv) = conn.accept_bi().await.map_err(|e| e.to_string())?;

        // First frame must be the handshake, capped and time-bounded: before
        // the code is checked the peer is untrusted.
        let handshake = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            read_frame_capped(&mut recv, MAX_HELLO_BODY),
        )
        .await
        .map_err(|_| "handshake timed out".to_string())?;
        let hello = match handshake? {
            Frame::Hello(h) => h,
            _ => {
                if write_frame(&mut send, &Frame::Error("expected hello".into())).await.is_err() {
                    log::debug!("share: handshake-error write failed (peer gone)");
                }
                return Err("first frame was not hello".into());
            }
        };
        if !self.shared.code.is_empty() {
            if self.shared.bad_codes.load(Ordering::Relaxed) >= MAX_BAD_CODES {
                log::warn!(
                    "share pane {}: too many invalid codes; refusing {remote}",
                    self.shared.pane_id
                );
                conn.close(1u8.into(), b"too many attempts");
                return Ok(());
            }
            if !code_matches(&self.shared.code, &hello.code) {
                let bad = self.shared.bad_codes.fetch_add(1, Ordering::Relaxed) + 1;
                log::warn!(
                    "share pane {}: invalid code from {remote} ({bad}/{MAX_BAD_CODES})",
                    self.shared.pane_id
                );
                if write_frame(&mut send, &Frame::Error("invalid code".into())).await.is_err() {
                    log::debug!("share: code-error write failed (peer gone)");
                }
                conn.close(1u8.into(), b"invalid code");
                return Ok(());
            }
        }
        let control = hello.mode == Mode::Control && self.shared.claim_controller(&remote);
        // Release the slot on every exit path (snapshot/write failure, panic
        // of an awaited future, ...), not just the happy one.
        let _control_guard = control.then(|| ControlGuard {
            shared: &self.shared,
            id: remote,
        });
        log::info!(
            "share pane {}: viewer {remote} connected ({})",
            self.shared.pane_id,
            if control { "control" } else { "read-only" }
        );

        // Seed the viewer with the current screen.
        let snapshot = self.shared.snapshot(hello.cols, hello.rows).await?;
        write_frame(&mut send, &Frame::Snapshot(snapshot)).await?;

        // Fan pane output out to this viewer until the stream dies.
        let shared = Arc::clone(&self.shared);
        let out_task = tokio::spawn(async move {
            let mut rx = shared.out_tx.subscribe();
            loop {
                match rx.recv().await {
                    Ok(bytes) => {
                        if write_frame(&mut send, &Frame::Output(bytes)).await.is_err() {
                            break;
                        }
                    }
                    // Fell behind: resend a full snapshot to resync.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        match shared.snapshot(0, 0).await {
                            Ok(snap) => {
                                if write_frame(&mut send, &Frame::Snapshot(snap))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Read viewer input (ignored unless this viewer controls).
        while let Ok(frame) = read_frame_capped(&mut recv, MAX_VIEWER_BODY).await {
            match frame {
                Frame::Input(bytes) if control => {
                    if let Err(e) = self.shared.input(bytes).await {
                        log::warn!("share: viewer input dropped: {e}");
                    }
                }
                // Resize is accepted for forward-compatibility but does not
                // resize the host pane (the local view stays authoritative).
                _ => {}
            }
        }

        out_task.abort();
        log::info!("share pane {}: viewer {remote} disconnected", self.shared.pane_id);
        Ok(())
    }
}

/// Releases the controller slot when the connection ends, however it ends.
struct ControlGuard<'a> {
    shared: &'a ShareShared,
    id: EndpointId,
}

impl Drop for ControlGuard<'_> {
    fn drop(&mut self) {
        self.shared.release_controller(&self.id);
    }
}

/// Constant-time comparison of a session code. `==` exits at the first
/// differing byte, which leaks how much of a guess was right.
pub(crate) fn code_matches(expected: &str, got: &str) -> bool {
    let (a, b) = (expected.as_bytes(), got.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Read one length-prefixed frame.
/// Only the (network) end-to-end tests read at the default cap now; the
/// server paths use [`read_frame_capped`].
#[allow(dead_code)]
pub(crate) async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Frame, String> {
    read_frame_capped(reader, MAX_BODY).await
}

/// Read one length-prefixed frame, refusing bodies larger than `max_body`.
/// The cap is checked before allocating, so an untrusted peer cannot ask for
/// a huge buffer.
pub(crate) async fn read_frame_capped<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_body: usize,
) -> Result<Frame, String> {
    use tokio::io::AsyncReadExt;
    let mut prefix = [0u8; LEN_PREFIX];
    reader
        .read_exact(&mut prefix)
        .await
        .map_err(|e| e.to_string())?;
    let len = body_len(prefix).map_err(|e| e.to_string())?;
    if len > max_body {
        return Err(format!("frame body {len} exceeds limit {max_body}"));
    }
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    let tag = body[0];
    Frame::decode(tag, &body[1..]).map_err(|e| e.to_string())
}

/// Write one length-prefixed frame.
pub(crate) async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    writer
        .write_all(&frame.encode())
        .await
        .map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())
}


