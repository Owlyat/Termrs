//! One emulated terminal pane: `portable-pty` child + `vt100` screen.
//!
//! Each pane owns one tokio blocking task that pumps the PTY master into a
//! bounded crossbeam channel; the UI thread drains it in [`Pane::poll`]. The
//! CPU-heavy parts (ANSI stripping for the yank buffer) run on that reader
//! task, so panes strip in parallel and the UI thread stays responsive.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, bounded};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::keys::{KeyKind, KeyPress, to_bytes_in_mode};

// §1 Tunables (all spawn/size/query behavior knobs live here, top of file).

/// Default size before first layout assigns real rows/cols.
const FALLBACK_ROWS: u16 = 24;
const FALLBACK_COLS: u16 = 80;

// §2 Types: `Chunk` (reader-thread → UI-thread mail) and `Pane`
// (owned child + `vt100` parser + channels).

/// One chunk of PTY output: raw bytes for the vt100 parser, plus the text
/// already stripped of escape sequences (with prompt-marker offsets) for the
/// yank buffer, plus any OSC 7 directory reports for cwd tracking.
/// Stripping happens on the pane's reader task.
pub struct Chunk {
    raw: Vec<u8>,
    text: String,
    marks: Vec<usize>,
    osc7: Vec<std::path::PathBuf>,
}

/// Single terminal pane.
pub struct Pane {
    pub id: usize,
    pub title: String,
    parser: vt100::Parser,
    rx: Receiver<Chunk>,
    writer: Box<dyn Write + Send>,
    #[allow(dead_code)]
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    /// Last size pushed to PTY; skip redundant resizes.
    size: (u16, u16),
    /// True once child exited; pane keeps scrollback visible.
    pub dead: bool,
    /// Tail of the previous chunk, so a query split across reads (e.g. a
    /// trailing `ESC[1` + `6t` head) is still answered.
    query_tail: Vec<u8>,
    /// Character cell size in pixels `(width, height)`, pushed from the GPU
    /// backend (`window.rs`). Used for `CSI 16 t` replies and for reporting
    /// real window pixels on PTY resize (`None` until the first frame).
    cell_px: Option<(u32, u32)>,
    /// ANSI-stripped recent output (bounded), used for yanking.
    capture: String,
    /// Start index in `capture` of the shell's last command output
    /// (used only when the shell emits no prompt markers).
    last_cmd: usize,
    /// Output offsets of OSC 133 prompt markers (shell integration).
    markers: Vec<usize>,
    /// The line currently being typed, and the last submitted command line,
    /// so the shell's echo of the command can be dropped when yanking.
    input_line: String,
    last_input: String,
    /// Most recent prompt text (e.g. `F:\x>`), used to strip a prompt glued
    /// to the end of the final output line.
    last_prompt: Option<String>,
    /// Working directory of the shell, tracked passively from its output
    /// (OSC 7 reports, cmd/PowerShell prompts -- so `cd`, `pushd` and the
    /// yazi `y.cmd` wrapper are all followed) plus the explicit
    /// [`Pane::request_cwd`] query as fallback.
    cwd: std::path::PathBuf,
    /// Bumped every time a cwd reply updates [`Pane::cwd`], so the UI can
    /// refresh completions exactly when the fresh value lands.
    cwd_seq: u64,
    /// Shell flavour, so the cwd query uses the right syntax.
    shell_kind: ShellKind,
    /// When the last chunk arrived, for the command-gap heuristic.
    last_out: std::time::Instant,
    /// ConPTY requested `win32-input-mode` (`CSI ? 9001 h`). When set, keys are
    /// forwarded as win32 input records so the child sees key press *and*
    /// release with real timing (held keys, sliders, modifiers).
    win32_input_mode: bool,
    /// Whether the foreground app enabled color-scheme update reports
    /// (`DECSET 2031`). The current scheme is echoed once when it flips on,
    /// the way a real terminal pushes dark/light mode to the app.
    scheme_updates: bool,
    /// Resolved theme background pushed from the app; answers `OSC 11`
    /// background queries and derives the dark/light scheme report.
    theme_bg: [u8; 3],
    /// Status line for a pane-scoped MCP server (see `crate::mcp`), shown at
    /// the top of the pane while the server runs. `None` for normal panes.
    pub mcp_status: Option<String>,
    /// Status line for an active share session (see `crate::share`).
    pub share_status: Option<String>,
    /// When set, raw PTY output is also broadcast here (to share viewers).
    share_out: Option<tokio::sync::broadcast::Sender<Vec<u8>>>,
    /// Kitty graphics received from programs in this pane (album art, charts);
    /// drawn through the GPU post-process pass.
    kitty: crate::kitty::KittyStore,
    /// Cleared on drop to stop the reader task (see `Pane::spawn_in`).
    alive: Arc<AtomicBool>,
}

impl Drop for Pane {
    /// Closing a pane must end its shell: without this the child lingers (a
    /// zombie on Unix, a shell that ignores SIGHUP anywhere) and the reader
    /// task keeps polling a dead pty.
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        let exited = matches!(self.child.try_wait(), Ok(Some(_)));
        if !exited {
            match self.child.kill() {
                // SIGKILL / TerminateProcess is prompt, so reaping cannot
                // block; skip the wait if the kill itself failed.
                Ok(()) => {
                    if let Err(e) = self.child.wait() {
                        log::debug!("pane {}: wait after kill failed: {e}", self.id);
                    }
                }
                Err(e) => log::debug!("pane {}: kill on close failed: {e}", self.id),
            }
        }
    }
}

/// Sleep between empty reads: 1 ms while output is bursty (~50 ms of
/// consecutive empties), 5 ms once the pty is idle or closed.
fn idle_backoff(consecutive_empty: u32) -> Duration {
    if consecutive_empty > 50 {
        Duration::from_millis(5)
    } else {
        Duration::from_millis(1)
    }
}

/// How the child shell spells a "print my cwd" command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellKind {
    Cmd,
    PowerShell,
    Posix,
}

/// Marker printed around the cwd so it can be parsed out of the output.
const CWD_MARK: &str = "TERMRS_CWD:";

/// Cap on retained plain-text output per pane (~a few thousand lines).
const CAPTURE_CAP: usize = 512 * 1024;

/// Cap on remembered OSC 133 prompt markers (see `Pane::record_output`).
const MAX_MARKERS: usize = 4096;

/// Bytes after which a quiet gap starts a new command's output.
const CMD_GAP: std::time::Duration = std::time::Duration::from_millis(100);

/// ConPTY asks the terminal for the cursor position and blocks until it gets
/// an answer. Without this reply the shell never prints a prompt, so typing
/// appears broken.
const DSR: &[u8] = b"\x1b[6n";

/// Generic device-status query (`CSI 5 n`): TUIs (e.g. `ratatui-image`'s
/// capability probe) end their query burst with this and wait for *some*
/// reply before giving up. Answer `CSI 0 n` ("OK, no malfunction") so the
/// probe terminates instead of hanging until its timeout.
const DSR_STATUS: &[u8] = b"\x1b[5n";
const DSR_STATUS_REPLY: &[u8] = b"\x1b[0n";

/// Cell-size query (`CSI 16 t`, XTWINOPS): reports one character cell in
/// pixels as `CSI 6 ; height ; width t`. Graphics probes (`ratatui-image`
/// `Picker::from_query_stdio`) need this for a correct halfblock aspect;
/// without it they fall back to a guessed 10x20 cell and images look
/// stretched on top of being cell-based.
const CELL_SIZE: &[u8] = b"\x1b[16t";

/// Primary device-attributes request (`CSI 0 c` / `CSI c`, DA1). TUIs (yazi)
/// probe with this and stop waiting once it is answered. The reply advertises
/// a VT220 with color (`62;22`) and deliberately omits sixel (`4`), which
/// termrs cannot draw; `attrs.contains(&4)` would make a client send sixel.
const DA1: &[u8] = b"\x1b[0c";
const DA1_BARE: &[u8] = b"\x1b[c";
const DA1_REPLY: &[u8] = b"\x1b[?62;22c";

/// Terminal dark/light probes. `CSI ? 996 n` queries the current scheme,
/// `DECSET 2031` enables update reports, and `OSC 11 ; ?` asks the background
/// colour. A flavor-aware app (yazi's dark/light flavor picker) only recolours
/// itself once one of these is answered, so without them it stays on its
/// built-in preset theme.
const COLOR_SCHEME_QUERY: &[u8] = b"\x1b[?996n";
const COLOR_SCHEME_ON: &[u8] = b"\x1b[?2031h";
const COLOR_SCHEME_OFF: &[u8] = b"\x1b[?2031l";
const BG_QUERY: &[u8] = b"\x1b]11;?";

/// ConPTY asks the terminal to switch keyboard input into `win32-input-mode`
/// on startup (`CSI ? 9001 h` / `l`). Honouring it is what preserves key-up
/// events; without it a hosted console app never sees a key release.
const WIN32_INPUT_ON: &[u8] = b"\x1b[?9001h";
const WIN32_INPUT_OFF: &[u8] = b"\x1b[?9001l";

/// Bytes kept across chunks so a query split over two reads is still seen.
/// Longest sequence is `WIN32_INPUT_ON` (8 bytes); keep a little more.
const QUERY_TAIL_KEEP: usize = 12;

/// Background assumed before the app pushes the resolved theme (`[theme]
/// background`, default `#101014`). Only used for the first frames' capability
/// replies, so a wrong guess self-corrects on the next `poll`.
const DEFAULT_THEME_BG: [u8; 3] = [0x10, 0x10, 0x14];

/// Toggle termrs's own Ctrl+C immunity (see `install_console_guard`).
// §3 Spawn constructors (OS-specific) — start here to change how shells boot.
#[cfg(windows)]
fn set_ctrlc_ignored(ignored: bool) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe {
        SetConsoleCtrlHandler(None, if ignored { 1 } else { 0 });
    }
}

/// Spawn the shell without passing on termrs's Ctrl+C immunity.
///
/// `SetConsoleCtrlHandler(NULL, TRUE)` (our startup guard so a child's
/// console event cannot kill termrs) is *inherited* by child processes. A
/// shell spawned while immunity is on keeps ignoring `CTRL_C_EVENT`, and so
/// does everything it launches -- including a `cargo run` server, which then
/// survives Ctrl+C. Interactive TUIs that read `0x03` from stdin (opencode)
/// still work, which is why this looked "semi working".
///
/// Clearing immunity for the duration of `spawn_command` (re-armed right
/// after, on both success and failure) gives the new shell normal Ctrl+C
/// handling while termrs itself stays immune.
#[cfg(windows)]
fn spawn_without_ctrlc_inherit(
    slave: &(dyn portable_pty::SlavePty + Send),
    cmd: portable_pty::CommandBuilder,
    shell: &str,
) -> Result<Box<dyn Child + Send + Sync>, String> {
    set_ctrlc_ignored(false);
    let result = slave
        .spawn_command(cmd)
        .map_err(|e| format!("spawn {shell:?}: {e}"));
    set_ctrlc_ignored(true);
    result
}

/// Non-Windows spawn: no console control handlers to worry about.
#[cfg(not(windows))]
fn spawn_without_ctrlc_inherit(
    slave: &(dyn portable_pty::SlavePty + Send),
    cmd: portable_pty::CommandBuilder,
    shell: &str,
) -> Result<Box<dyn Child + Send + Sync>, String> {
    slave
        .spawn_command(cmd)
        .map_err(|e| format!("spawn {shell:?}: {e}"))
}

impl Pane {
    // §4 Main loop: `spawn*` constructors → `poll` (drains reader, answers
    // queries, feeds parser) → `write`/`write_key`/`paste`/`resize`/
    // `interrupt` → `grid_lines`/`grid_lines_ansi` readers.

    /// Spawn `shell` (empty = auto) in a new PTY, pumping output on its own
    /// tokio blocking thread (`rt`). Every delivered chunk also pings `wake`
    /// so the UI thread redraws without waiting for its poll heartbeat.
    pub fn spawn(
        id: usize,
        shell: &str,
        scrollback: usize,
        rt: &tokio::runtime::Handle,
        wake: &crossbeam_channel::Sender<()>,
    ) -> Result<Self, String> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        Self::spawn_in(id, shell, scrollback, rt, wake, &cwd)
    }

    /// Spawn like [`spawn`], but start the shell in `cwd` instead of the
    /// process directory (used by split so the new pane inherits the focused
    /// pane's directory). Falls back to the process directory when `cwd`
    /// does not exist, so a deleted directory never fails the split.
    pub fn spawn_in(
        id: usize,
        shell: &str,
        scrollback: usize,
        rt: &tokio::runtime::Handle,
        wake: &crossbeam_channel::Sender<()>,
        cwd: &std::path::Path,
    ) -> Result<Self, String> {
        let system = native_pty_system();
        let size = PtySize {
            rows: FALLBACK_ROWS,
            cols: FALLBACK_COLS,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = system
            .openpty(size)
            .map_err(|e| format!("openpty: {e}"))?;

        let (prog, args) = split_shell(shell);
        let shell_kind = detect_shell(&prog);
        let mut cmd = CommandBuilder::new(prog);
        cmd.args(args);
        let start_cwd = if cwd.is_dir() {
            cwd.to_path_buf()
        } else {
            log::debug!("spawn_in: {cwd:?} missing, using process directory");
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        };
        cmd.cwd(&start_cwd);
        // Advertise a capable terminal so shells enable color.
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // ratatui-image and peers pick their protocol from `TERM_PROGRAM` and
        // only recognize a fixed list of names; termrs renders the iTerm2
        // inline-image protocol, so claim the one such programs already treat
        // as iTerm2-capable. Without it they detect nothing usable (the kitty
        // capability reply is dropped by ConPTY) and fall back to half-blocks.
        cmd.env("TERM_PROGRAM", "WezTerm");
        // Point `termrs list` / `termrs split-pane` at this instance, like
        // `$TMUX`: the endpoint is keyed by the *server's* pid, which the CLI
        // process cannot otherwise know.
        cmd.env(
            crate::ipc::IPC_ENV,
            crate::ipc::ipc_path().to_string_lossy().as_ref(),
        );
        // cmd.exe prompt with an OSC 133;A marker ($E = ESC), so yank can
        // find exactly where a command's output starts. Other shells ignore
        // PROMPT, and users can override it in their own profile.
        if std::env::var_os("PROMPT").is_none() {
            cmd.env("PROMPT", "$E]133;A$E\\$P$G");
        }

        let child = spawn_without_ctrlc_inherit(&*pair.slave, cmd, shell)?;
        drop(pair.slave);
        log::debug!("pane {id} spawned {shell:?}");

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("pty reader: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("pty writer: {e}"))?;

        // Bounded so a runaway child cannot grow memory without limit; the
        // blocking reader simply waits when the UI falls behind.
        let (tx, rx) = bounded::<Chunk>(128);
        let wake = wake.clone();
        // Cleared when the pane is dropped, so a reader parked on a closed PTY
        // (EOF reads as `Ok(0)` / `EIO`, never a send failure) can exit.
        let alive = Arc::new(AtomicBool::new(true));
        let reader_alive = Arc::clone(&alive);
        rt.spawn_blocking(move || {
            let mut buf = [0u8; 8192];
            // Tail of the previous read, so an OSC 7 report split across
            // reads is still seen whole (512 chars cover any real URI).
            let mut tail = String::new();
            // Consecutive empty reads: short sleeps while output is bursty,
            // longer ones once the pty has gone quiet or closed.
            let mut idle = 0u32;
            while reader_alive.load(Ordering::Relaxed) {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        // No data right now (ConPTY idles like this); back
                        // off only briefly so bursty shell output is picked
                        // up with ~1ms latency instead of a full frame.
                        idle = idle.saturating_add(1);
                        std::thread::sleep(idle_backoff(idle));
                    }
                    Ok(n) => {
                        idle = 0;
                        let raw = buf[..n].to_vec();
                        // Strip escape sequences here (not on the UI thread):
                        // panes do this in parallel on their own reader tasks.
                        let lossy = String::from_utf8_lossy(&raw).into_owned();
                        let (text, marks) = crate::ansi::strip_ansi_markers(&lossy);
                        // Scan `tail + lossy` so split OSC 7 reports survive;
                        // the extractor stops at an unterminated tail, which
                        // becomes next round's head.
                        let scan = format!("{tail}{lossy}");
                        let osc7 = crate::ansi::extract_osc7_dirs(&scan);
                        tail = char_tail(&scan, 512);
                        if tx.send(Chunk {
                            raw,
                            text,
                            marks,
                            osc7,
                        })
                        .is_err()
                        {
                            break;
                        }
                        // Nudge the UI thread: output is waiting. The extra
                        // redraw requests coalesce, so floods stay cheap.
                        // The UI is gone only during teardown; logged, never fatal.
                        if let Err(e) = wake.send(()) {
                            log::debug!("pty{}: wake nudge failed: {e}", id);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
                    Err(_) => {
                        // Transient ConPTY blip: keep pumping instead of
                        // killing the pane's output forever.
                        idle = idle.saturating_add(1);
                        std::thread::sleep(idle_backoff(idle));
                    }
                }
            }
        });

        Ok(Self {
            id,
            title: if shell.is_empty() {
                "shell".into()
            } else {
                shell.into()
            },
            parser: vt100::Parser::new(FALLBACK_ROWS, FALLBACK_COLS, scrollback.max(1)),
            rx,
            writer,
            master: pair.master,
            child,
            size: (FALLBACK_COLS, FALLBACK_ROWS),
            dead: false,
            query_tail: Vec::new(),
            cell_px: None,
            capture: String::new(),
            last_cmd: 0,
            markers: Vec::new(),
            input_line: String::new(),
            last_input: String::new(),
            last_prompt: None,
            cwd: start_cwd,
            cwd_seq: 0,
            shell_kind,
            last_out: std::time::Instant::now(),
            win32_input_mode: false,
            scheme_updates: false,
            theme_bg: DEFAULT_THEME_BG,
            mcp_status: None,
            share_status: None,
            share_out: None,
            kitty: crate::kitty::KittyStore::new(),
            alive,
        })
    }

    /// Drain reader channel into vt100 parser; poll child exit.
    /// Returns bytes consumed (for workspace activity tracking).
    pub fn poll(&mut self) -> usize {
        let mut n = 0;
        while let Ok(chunk) = self.rx.try_recv() {
            n += chunk.raw.len();
            // Query order matters: the status reply (`ESC[0n`) must go last,
            // after the cell-size and kitty replies, so a capability probe
            // reads them before it stops (see `answer_queries`).
            let status = self.answer_queries(&chunk.raw);
            // Terminal image protocols (kitty APC, iTerm2 OSC 1337): the feed
            // forwards plain bytes to the parser itself and intercepts the
            // image sequences between them, so an iTerm2 image lands on the
            // cursor at the point it is written. It returns any reply the
            // child is waiting for (the kitty capability query).
            let replies = self.kitty.feed(&chunk.raw, &mut self.parser);
            if !replies.is_empty() {
                self.write_reply(&replies);
            }
            if status > 0 {
                let reply = DSR_STATUS_REPLY.repeat(status);
                self.write_reply(&reply);
            }
            self.record_output(&chunk.text, chunk.marks, &chunk.osc7);
            // Mirror raw output to share viewers (if any) before parsing.
            // No viewers attached is routine (broadcast has no receivers).
            if let Some(tx) = &self.share_out
                && let Err(e) = tx.send(chunk.raw.clone()) {
                    log::debug!("pty{}: share mirror failed: {e}", self.id);
                }
        }
        if !self.dead
            && let Ok(Some(_)) = self.child.try_wait() {
                self.dead = true;
                self.parser.process(b"\r\n[termrs] shell exited\r\n");
            }
        n
    }

    /// Append already-stripped text to the yank buffer, recording prompt
    /// markers and (without markers) where the most recent burst began.
    /// The stripping itself happens on the reader task.
    ///
    /// The tracked cwd follows the shell without asking it anything: OSC 7
    /// directory reports win when present, otherwise a cmd/PowerShell prompt
    /// (`F:\dir>`, `PS C:\dir>`) at the end of a line reveals the directory
    /// the shell just landed in -- including `cd`, `pushd` and the `yazi`
    /// `y.cmd` wrapper, which all end with `cd /d <dir>`. Candidates must
    /// exist on disk, so stray output that merely looks like a path is
    /// ignored. The explicit [`Pane::request_cwd`] query stays as a fallback
    /// (image-prompt completions).
    fn record_output(&mut self, text: &str, marks: Vec<usize>, osc7: &[std::path::PathBuf]) {
        if text.is_empty() && marks.is_empty() && osc7.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        if now.duration_since(self.last_out) > CMD_GAP {
            self.last_cmd = self.capture.len();
        }
        self.last_out = now;
        self.parse_cwd(text);
        for dir in osc7 {
            if is_local_path(dir) && dir.is_dir() {
                self.cwd = dir.clone();
                self.cwd_seq = self.cwd_seq.wrapping_add(1);
            }
        }
        for line in text.lines() {
            if let Some(dir) = cwd_from_prompt_line(line)
                && is_local_path(&dir)
                && dir.is_dir() {
                    self.cwd = dir;
                    self.cwd_seq = self.cwd_seq.wrapping_add(1);
                }
        }
        let base = self.capture.len();
        for m in marks {
            self.markers.push(base + m);
        }
        // Prompt markers normally trim away with the capture, but a stream of
        // empty-text markers never grows it; bound the list so it cannot grow
        // without limit (yank only ever reads the last two).
        if self.markers.len() > MAX_MARKERS {
            let excess = self.markers.len() - MAX_MARKERS / 2;
            self.markers.drain(..excess);
        }
        // Remember bare prompt lines (no spaces, short, promptish) so a
        // prompt glued to the final output line can be trimmed later.
        for line in text.lines() {
            let t = line.trim_end();
            if promptish(t) && t.len() <= 60 && !t.contains(' ') {
                self.last_prompt = Some(t.to_string());
            }
        }
        self.capture.push_str(text);
        if self.capture.len() > CAPTURE_CAP {
            // Trim on a char boundary (multibyte text would otherwise panic
            // `String::drain`), keeping marker offsets in sync.
            let cut = char_floor(&self.capture, self.capture.len() - CAPTURE_CAP);
            self.capture.drain(..cut);
            self.last_cmd = self.last_cmd.saturating_sub(cut);
            self.markers.retain_mut(|m| {
                if *m >= cut {
                    *m -= cut;
                    true
                } else {
                    false
                }
            });
        }
    }

    /// Plain text of the shell's most recent command output, trimmed.
    ///
    /// With prompt markers, takes the text between the last two prompts and
    /// drops its first line (which holds the prompt and echoed command).
    /// Without markers, falls back to the last output burst with its final
    /// line (the next prompt) removed.
    pub fn last_output(&self) -> String {
        // Marker/`last_cmd` offsets are byte positions; clamp them onto char
        // boundaries before slicing (the capture holds arbitrary UTF-8).
        let end = char_floor(&self.capture, self.markers.last().copied().unwrap_or(self.capture.len()));
        let text = if self.markers.len() >= 2 {
            let start = char_floor(&self.capture, self.markers[self.markers.len() - 2]);
            let start = start.min(end);
            drop_first_line(&self.capture[start..end]).to_string()
        } else if let Some(&start) = self.markers.first() {
            let start = char_floor(&self.capture, start).min(end);
            drop_first_line(&self.capture[start..end]).to_string()
        } else {
            // No prompt markers (e.g. cmd.exe/Clink): work on the last output
            // burst, dropping the leading prompt/echo lines and any trailing
            // prompt - including one glued to the last output line.
            let burst = &self.capture[self.last_cmd.min(self.capture.len())..];
            let cmd = self.last_input.trim();
            let mut lines: Vec<String> = burst.lines().map(|l| l.to_string()).collect();
            // Trim a prompt suffix stuck to the final output line.
            if let Some(p) = self.last_prompt.as_deref()
                && let Some(last) = lines.iter_mut().rev().find(|l| !l.trim().is_empty())
                    && last.ends_with(p) && last.trim_end().len() > p.len() {
                        let keep = last.len() - p.len();
                        last.truncate(keep);
                    }
            while lines
                .last()
                .is_some_and(|l| l.trim().is_empty() || promptish(l))
            {
                lines.pop();
            }
            while let Some(first) = lines.first() {
                if promptish(first) || (!cmd.is_empty() && first.trim() == cmd) {
                    lines.remove(0);
                } else {
                    break;
                }
            }
            lines.join("\n")
        };
        text.trim_matches('\n').trim_end().to_string()
    }

    /// Reply to terminal queries in `bytes`:
    /// - `ESC[6n`: cursor position (ConPTY blocks for `ESC[<row>;<col>R`
    ///   at startup; without it the shell stalls before its first prompt),
    /// - `ESC[16t`: cell size in pixels (`ESC[6;<h>;<w>t`; lets TUIs size
    ///   halfblock art to the real cell aspect instead of a 10x20 guess),
    /// - `ESC[0c` / `ESC[c` (DA1): device attributes, so a probe stops waiting,
    /// - `ESC[?996n` / `DECSET 2031` / `OSC 11 ; ?`: dark/light scheme and
    ///   background colour, so a flavor-aware TUI (yazi) loads its real theme
    ///   instead of a built-in preset.
    ///
    /// The `ESC[5n` device-status reply (`ESC[0n`) is deliberately *not* sent
    /// here: a capability probe (e.g. `ratatui-image`) reads until it sees the
    /// status and then stops, so writing it before the cell-size (and kitty)
    /// replies made the probe discard them and fall back to half-blocks. The
    /// caller writes that reply last; this returns how many are pending.
    ///
    /// A chunk boundary can split a sequence, so the previous tail is
    /// prepended for scanning.
    fn answer_queries(&mut self, bytes: &[u8]) -> usize {
        let skip = self.query_tail.len();
        let mut scan = Vec::with_capacity(skip + bytes.len());
        scan.extend_from_slice(&self.query_tail);
        scan.extend_from_slice(bytes);
        let (dsr, status, cell) = count_queries(&scan, skip);
        let reports = count_reports(&scan, skip);
        // ConPTY requests win32-input-mode on startup; track it so key events
        // can be forwarded as win32 records (press *and* release).
        let mode = match (rfind(&scan, WIN32_INPUT_ON), rfind(&scan, WIN32_INPUT_OFF)) {
            (Some(on), Some(off)) => Some(on > off),
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        };
        if let Some(mode) = mode
            && mode != self.win32_input_mode
        {
            self.win32_input_mode = mode;
            log::info!("pane {}: win32-input-mode {}", self.id, if mode { "on" } else { "off" });
        }
        // A fresh `DECSET 2031h` asks the terminal to push the current scheme.
        let mut scheme_push = false;
        if let Some(on) = reports.scheme_updates
            && on != self.scheme_updates
        {
            self.scheme_updates = on;
            scheme_push = on;
        }
        // Keep a short tail in case an escape is split across chunks.
        let keep = QUERY_TAIL_KEEP.min(scan.len());
        self.query_tail = scan[scan.len() - keep..].to_vec();
        if dsr == 0 && cell == 0 && reports.is_empty() && !scheme_push {
            return status;
        }
        let mut reply = Vec::new();
        if dsr > 0 {
            let (row, col) = self.parser.screen().cursor_position();
            let report = format!("\x1b[{};{}R", row + 1, col + 1);
            for _ in 0..dsr {
                reply.extend_from_slice(report.as_bytes());
            }
        }
        // Without known cell pixels there is nothing truthful to report
        // (a guess would distort images more than the probe's own default).
        if cell > 0 && let Some((w, h)) = self.cell_px {
            let report = format!("\x1b[6;{h};{w}t");
            for _ in 0..cell {
                reply.extend_from_slice(report.as_bytes());
            }
        }
        // Capability reports, all derived from the resolved theme background:
        // the scheme answer goes out once per query and once when the app flips
        // DECSET 2031 on; the background answer once per `OSC 11` query.
        for _ in 0..reports.da1 {
            reply.extend_from_slice(DA1_REPLY);
        }
        let scheme = scheme_report(self.theme_bg);
        for _ in 0..(reports.color_scheme + usize::from(scheme_push)) {
            reply.extend_from_slice(scheme.as_bytes());
        }
        let background = background_report(self.theme_bg);
        for _ in 0..reports.bg {
            reply.extend_from_slice(background.as_bytes());
        }
        if !reply.is_empty() {
            self.write_reply(&reply);
        }
        status
    }

    /// Write a query/graphics reply back to the child's stdin and flush it.
    /// Failures are logged, never fatal: a closed pipe just means the program
    /// is gone.
    fn write_reply(&mut self, bytes: &[u8]) {
        if let Err(e) = self.writer.write_all(bytes) {
            log::warn!("pty{}: query reply write failed: {e}", self.id);
        }
        if let Err(e) = self.writer.flush() {
            log::warn!("pty{}: query reply flush failed: {e}", self.id);
        }
    }

    /// Remember the GPU cell size in pixels (pushed by the window host).
    /// Drives `CSI 16 t` replies and the pixel dimensions reported on PTY
    /// resize (`TIOCGWINSZ` `ws_xpixel`/`ws_ypixel`).
    pub fn set_cell_px(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.cell_px = Some((width, height));
            self.kitty.set_cell_px(width, height);
        }
    }

    /// Remember the resolved theme background (pushed by the app). Drives the
    /// background (`OSC 11`) and dark/light scheme replies so a hosted TUI
    /// picks a palette that matches what termrs actually draws.
    pub fn set_theme_bg(&mut self, bg: [u8; 3]) {
        self.theme_bg = bg;
    }

    /// Resize PTY + parser when layout rect changes. Pixel dimensions come
    /// from the last known cell size so children see a truthful window size
    /// (halfblock/image probes use the `ioctl` fallback on Unix).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(2);
        let rows = rows.max(2);
        if (cols, rows) == self.size {
            return;
        }
        self.size = (cols, rows);
        let (pixel_width, pixel_height) = self
            .cell_px
            .map(|(w, h)| {
                (
                    (cols as u32 * w).min(u16::MAX as u32) as u16,
                    (rows as u32 * h).min(u16::MAX as u32) as u16,
                )
            })
            .unwrap_or((0, 0));
        if let Err(e) = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width,
            pixel_height,
        }) {
            log::warn!("pty{}: resize failed: {e}", self.id);
        }
        self.parser.screen_mut().set_size(rows, cols);
        // Absolute image placements no longer line up with the resized grid;
        // the program re-sends whatever it still shows at the new size.
        self.kitty.clear_placements();
    }

    /// Send Ctrl+C to the foreground process.
    ///
    /// Always writes `0x03` (ETX) into the PTY: on Unix the line discipline
    /// turns it into `SIGINT`, and at a bare `cmd.exe` prompt it cancels the
    /// current line. That byte alone does NOT stop a running server on
    /// Windows (e.g. `node server.js`, `python -m http.server`, `ping -t`):
    /// when the foreground process is not the shell reading input, ConPTY
    /// drops the ETX instead of raising `CTRL_C_EVENT`. So on Windows this
    /// also delivers a real console control event to every process attached
    /// to the child's console (the shell plus its grandchildren).
    pub fn interrupt(&mut self) {
        if self.dead {
            return;
        }
        if self.parser.screen().scrollback() > 0 {
            self.parser.screen_mut().set_scrollback(0);
        }
        if let Err(e) = self.writer.write_all(&[0x03]) {
            log::warn!("pty{}: interrupt write failed: {e}", self.id);
        }
        if let Err(e) = self.writer.flush() {
            log::warn!("pty{}: interrupt flush failed: {e}", self.id);
        }
        #[cfg(windows)]
        self.send_ctrl_c_event();
    }

    /// Deliver `CTRL_C_EVENT` to the child's console (Windows only).
    ///
    /// The child lives on its own (pseudo-)console, so the event is sent via
    /// a temporary attach: detach from our console (if any), attach to the
    /// child's, generate the event for process group 0 (everyone attached
    /// there), then detach and re-attach to our parent console when there is
    /// one. Our own process ignores Ctrl+C (see `install_console_guard`), so
    /// generating the event cannot kill termrs itself.
    #[cfg(windows)]
    fn send_ctrl_c_event(&self) {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        use windows_sys::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole, GenerateConsoleCtrlEvent,
            SetConsoleCtrlHandler, SetStdHandle, CTRL_C_EVENT, STD_ERROR_HANDLE,
            STD_OUTPUT_HANDLE,
        };
        const GENERIC_WRITE: u32 = 0x4000_0000;
        let Some(pid) = self.child.process_id() else {
            return;
        };
        unsafe {
            // Must detach before attaching elsewhere; ignore errors (we may
            // have no console at all in release GUI launches).
            FreeConsole();
            if AttachConsole(pid) == 0 {
                // Child gone or unreachable: try to restore our console.
                AttachConsole(ATTACH_PARENT_PROCESS);
                return;
            }
            // Stay alive when the event fires (belt and braces; the startup
            // guard already ignores Ctrl+C for this process).
            SetConsoleCtrlHandler(None, 1);
            // NOTE: CTRL_C_EVENT cannot target a group: the pid argument must
            // be 0 (everyone attached to the child's console). A nonzero id
            // succeeds but delivers nothing.
            let ok = GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0);
            if ok == 0 {
                log::debug!("interrupt: GenerateConsoleCtrlEvent failed, pid={pid}");
            }
            FreeConsole();
            // Restore the parent console when launched from a terminal
            // (`cargo run`); no-op from Explorer. Rewire stdout/stderr onto
            // it like `attach_parent_console` in `main.rs`.
            if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
                let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
                let handle = CreateFileW(
                    name.as_ptr(),
                    GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                );
                if handle != INVALID_HANDLE_VALUE {
                    SetStdHandle(STD_OUTPUT_HANDLE, handle);
                    SetStdHandle(STD_ERROR_HANDLE, handle);
                }
            }
        }
    }

    /// Write raw bytes to child stdin.
    pub fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.dead {
            return;
        }
        // A raw ETX reaching `write` directly (paste, macro) gets the same
        // console event as a Ctrl+C keypress, so it can also stop a server.
        if bytes == [0x03] {
            self.interrupt();
            return;
        }
        // Typing jumps back to the live screen (common terminal behavior).
        if self.parser.screen().scrollback() > 0 {
            self.parser.screen_mut().set_scrollback(0);
        }
        self.track_input(bytes);
        if let Err(e) = self.writer.write_all(bytes) {
            log::warn!("pty{}: write failed: {e}", self.id);
        }
        if let Err(e) = self.writer.flush() {
            log::warn!("pty{}: flush failed: {e}", self.id);
        }
    }

    /// Forward one key event to the child.
    ///
    /// When ConPTY asked for `win32-input-mode`, press/repeat/release each
    /// become a win32 input record (so the child sees a held key and its
    /// release). Otherwise the legacy VT encoding is used; releases have no VT
    /// representation and are dropped.
    pub fn write_key(&mut self, press: &KeyPress) {
        if self.dead {
            return;
        }
        #[cfg(windows)]
        {
            if self.win32_input_mode {
                let bytes = crate::keys::to_win32_bytes(press);
                // No virtual key (IME/composed text): fall back to raw text.
                if bytes.is_empty() {
                    if press.kind != KeyKind::Release
                        && press.text.as_deref().is_some_and(|t| !t.is_empty())
                    {
                        self.write(&to_bytes_in_mode(press, self.parser.screen().application_cursor()));
                    }
                    return;
                }
                {
                    if self.parser.screen().scrollback() > 0 {
                        self.parser.screen_mut().set_scrollback(0);
                    }
                    if let Err(e) = self.writer.write_all(&bytes) {
                        log::warn!("pty{}: win32 key write failed: {e}", self.id);
                    }
                    if let Err(e) = self.writer.flush() {
                        log::warn!("pty{}: win32 key flush failed: {e}", self.id);
                    }
                    // Keep the typed-line tracker in sync (win32 records are
                    // not literal bytes, so the normal path cannot track them).
                    if press.kind != KeyKind::Release
                        && !press.mods.contains(crate::keys::Mods::CONTROL)
                        && !press.mods.contains(crate::keys::Mods::ALT)
                    {
                        let mut t = Vec::new();
                        match press.key {
                            crate::keys::Key::Char(c) if !c.is_control() => {
                                let mut buf = [0u8; 4];
                                t.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                            }
                            crate::keys::Key::Space => t.push(b' '),
                            crate::keys::Key::Backspace => t.push(0x7f),
                            crate::keys::Key::Enter => t.push(b'\r'),
                            _ => {}
                        }
                        if !t.is_empty() {
                            self.track_input(&t);
                        }
                    }
                }
                return;
            }
        }
        if press.kind != KeyKind::Release {
            self.write(&to_bytes_in_mode(press, self.parser.screen().application_cursor()));
        }
    }

    /// Track the line being typed so the shell's echo can be recognized.
    /// Approximate: printable bytes append, DEL deletes, CR/NL submits.
    fn track_input(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match b {
                0x7f | 0x08 => {
                    self.input_line.pop();
                }
                b'\r' | b'\n' => {
                    let line = self.input_line.trim().to_string();
                    if !line.is_empty() {
                        self.last_input = line;
                    }
                    self.input_line.clear();
                }
                // Skip escapes/controls (arrows, ctrl combos) entirely.
                0x00..=0x1f => {}
                _ => self.input_line.push(b as char),
            }
        }
    }

    /// Ask the shell to print its working directory (marked for parsing).
    /// The reply arrives asynchronously and updates [`Pane::cwd`].
    pub fn request_cwd(&mut self) {
        let cmd = match self.shell_kind {
            ShellKind::Cmd => format!("echo {CWD_MARK}%CD%"),
            ShellKind::PowerShell => format!("echo {CWD_MARK}$($PWD.Path)"),
            ShellKind::Posix => format!("echo {CWD_MARK}$PWD"),
        };
        self.write(format!("{cmd}\r").as_bytes());
    }

    /// Scan freshly received text for a cwd marker reply.
    fn parse_cwd(&mut self, text: &str) {
        for line in text.lines() {
            let Some(idx) = line.find(CWD_MARK) else {
                continue;
            };
            let value = line[idx + CWD_MARK.len()..].trim();
            // Skip the echoed command itself (unexpanded `%CD%` / `$PWD`).
            if value.is_empty() || value.contains('%') || value.contains('$') {
                continue;
            }
            self.cwd = std::path::PathBuf::from(value);
            self.cwd_seq = self.cwd_seq.wrapping_add(1);
        }
    }

    /// Test hook: feed stripped output through the same path live PTY bytes
    /// take (marker + OSC 7 + prompt tracking, without the vt100 parser).
    #[cfg(test)]
    pub(crate) fn feed_text_for_test(&mut self, text: &str, osc7: &[std::path::PathBuf]) {
        self.record_output(text, Vec::new(), osc7);
    }

    /// Monotonic identifier of the last cwd update (see [`Pane::request_cwd`]).
    pub fn cwd_seq(&self) -> u64 {
        self.cwd_seq
    }

    /// Number of OSC 133 prompt markers seen so far. Increments each time the
    /// shell prints a ready prompt, so an increase after sending a command
    /// means that command has finished.
    pub fn prompt_count(&self) -> usize {
        self.markers.len()
    }

    /// Working directory last reported by the shell.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// What mouse reports the hosted app wants, from its DECSET tracking
    /// mode (9 press-only, 1000 press+release, 1002 +drag, 1003 +free
    /// motion) and encoding flag (1006/1005/default).
    pub fn mouse_state(&self) -> crate::mouse::MouseState {
        use crate::mouse::{MouseEncoding, MouseState};
        use vt100::{MouseProtocolEncoding as E, MouseProtocolMode as M};
        let screen = self.screen();
        let (tracking, release, any_motion, drag_motion) = match screen.mouse_protocol_mode() {
            M::None => (false, false, false, false),
            M::Press => (true, false, false, false),
            M::PressRelease => (true, true, false, false),
            M::ButtonMotion => (true, true, false, true),
            M::AnyMotion => (true, true, true, true),
        };
        let encoding = match screen.mouse_protocol_encoding() {
            E::Sgr => MouseEncoding::Sgr,
            E::Utf8 => MouseEncoding::Utf8,
            E::Default => MouseEncoding::X10,
        };
        MouseState {
            tracking,
            release,
            any_motion,
            drag_motion,
            encoding,
        }
    }

    /// Set the tracked cwd directly (tests).
    #[cfg(test)]
    pub fn set_cwd_for_test(&mut self, path: std::path::PathBuf) {
        self.cwd = path;
    }

    /// Scroll the emulated screen's scrollback by `delta` rows (positive =
    /// up into history); clamped by vt100.
    pub fn scroll(&mut self, delta: i32) {
        let s = self.parser.screen_mut();
        let cur = s.scrollback() as i32;
        s.set_scrollback((cur + delta).max(0) as usize);
    }

    /// Jump back to the live screen.
    #[allow(dead_code)]
    pub fn scroll_to_bottom(&mut self) {
        self.parser.screen_mut().set_scrollback(0);
    }

    /// Type pasted text, wrapping it in bracketed-paste markers when the
    /// foreground program asked for them.
    pub fn paste(&mut self, text: &str) {
        if text.is_empty() || self.dead {
            return;
        }
        let bracketed = self.parser.screen().bracketed_paste();
        let bytes = paste_bytes(text, bracketed);
        self.write(&bytes);
    }

    /// Kill the child shell (best effort). Test cleanup uses this so shells
    /// never outlive the suite and pile up ConPTY pressure for later tests.
    #[cfg(test)]
    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// Current emulated screen (read-only for renderer).
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// Kitty graphics to draw for this pane, anchored to its `inner` cell
    /// rectangle `(x, y, width, height)` on the full screen. `cell_px` (from
    /// the GPU backend) sizes images placed without explicit cell dimensions.
    pub fn graphics(
        &self,
        pane_id: usize,
        inner: (u16, u16, u16, u16),
    ) -> Vec<crate::kitty::PaneGraphic> {
        let cell_px = self.cell_px.unwrap_or((10, 20));
        self.kitty
            .graphics(self.parser.screen(), pane_id, inner, cell_px)
    }

    /// Install (or clear) the broadcast sink raw PTY output is mirrored to for
    /// share viewers. See [`crate::share`].
    pub fn set_share_out(&mut self, tx: Option<tokio::sync::broadcast::Sender<Vec<u8>>>) {
        self.share_out = tx;
    }

    /// Feed bytes straight into the parser (tests only).
    #[cfg(test)]
    pub(crate) fn feed_for_test(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// Visible grid as rows padded to the pane width (for select mode).
    /// Uses display width so wide glyphs occupy the right number of columns.
    pub fn grid_lines(&self) -> Vec<String> {
        use unicode_width::UnicodeWidthStr;
        let s = self.parser.screen();
        let (rows, cols) = s.size();
        let mut out = Vec::with_capacity(rows as usize);
        for r in 0..rows {
            let mut line = String::new();
            let mut used = 0usize;
            for c in 0..cols {
                let Some(cell) = s.cell(r, c) else { continue };
                let text = cell.contents();
                // vt100 reports blank cells as ""; emit a real space so
                // columns stay aligned instead of collapsing the row.
                let (chunk, w) = if text.is_empty() {
                    (" ", 1usize)
                } else {
                    (text, text.width().max(1))
                };
                if used + w > cols as usize {
                    break;
                }
                line.push_str(chunk);
                used += w;
            }
            while used < cols as usize {
                line.push(' ');
                used += 1;
            }
            out.push(line);
        }
        out
    }

    /// Visible grid as rows with ANSI SGR color/attribute escapes (for MCP
    /// `format: "ansi"`). Same cells and widths as [`Pane::grid_lines`], but
    /// runs with a non-default fg/bg or bold/dim/italic/underline/inverse are
    /// wrapped in `\x1b[...m` (emitted only on change, reset at end of line).
    /// Trailing blanks are trimmed, so blank lines are `""`; use the plain
    /// sibling when exact padding/alignment matters.
    pub fn grid_lines_ansi(&self) -> Vec<String> {
        use unicode_width::UnicodeWidthStr;
        let s = self.parser.screen();
        let (rows, cols) = s.size();
        let mut out = Vec::with_capacity(rows as usize);
        for r in 0..rows {
            // Last column holding real text: trailing blanks (even with a
            // background color) are dropped to keep MCP payloads small.
            let mut last: Option<u16> = None;
            for c in 0..cols {
                let Some(cell) = s.cell(r, c) else { continue };
                if !cell.contents().is_empty() {
                    last = Some(c);
                }
            }
            let Some(last) = last else {
                out.push(String::new());
                continue;
            };
            let mut line = String::new();
            let mut used = 0usize;
            let mut cur_fg = vt100::Color::Default;
            let mut cur_bg = vt100::Color::Default;
            let mut cur_bold = false;
            let mut cur_dim = false;
            let mut cur_italic = false;
            let mut cur_underline = false;
            let mut cur_inverse = false;
            let mut sgr_used = false;
            for c in 0..=last {
                let Some(cell) = s.cell(r, c) else { continue };
                let text = cell.contents();
                // Same blank handling as `grid_lines`: vt100 reports blank
                // cells as "", emit a real space so columns stay aligned.
                let (chunk, w) = if text.is_empty() {
                    (" ", 1usize)
                } else {
                    (text, text.width().max(1))
                };
                if used + w > cols as usize {
                    break;
                }
                let (fg, bg) = (cell.fgcolor(), cell.bgcolor());
                let (bold, dim, italic, underline, inverse) = (
                    cell.bold(),
                    cell.dim(),
                    cell.italic(),
                    cell.underline(),
                    cell.inverse(),
                );
                if (fg, bg, bold, dim, italic, underline, inverse)
                    != (
                        cur_fg,
                        cur_bg,
                        cur_bold,
                        cur_dim,
                        cur_italic,
                        cur_underline,
                        cur_inverse,
                    )
                {
                    // Anything turning off (or a color back to default) needs
                    // a reset first, then re-apply: SGR has no single "clear
                    // attrs but keep colors" code.
                    let need_reset = (cur_bold && !bold)
                        || (cur_dim && !dim)
                        || (cur_italic && !italic)
                        || (cur_underline && !underline)
                        || (cur_inverse && !inverse)
                        || (cur_fg != vt100::Color::Default
                            && fg == vt100::Color::Default)
                        || (cur_bg != vt100::Color::Default
                            && bg == vt100::Color::Default);
                    if need_reset {
                        line.push_str("\x1b[0m");
                        cur_fg = vt100::Color::Default;
                        cur_bg = vt100::Color::Default;
                        cur_bold = false;
                        cur_dim = false;
                        cur_italic = false;
                        cur_underline = false;
                        cur_inverse = false;
                    }
                    let mut params: Vec<String> = Vec::new();
                    if fg != cur_fg {
                        push_color_param(&mut params, fg, false);
                    }
                    if bg != cur_bg {
                        push_color_param(&mut params, bg, true);
                    }
                    if bold && !cur_bold {
                        params.push("1".to_string());
                    }
                    if dim && !cur_dim {
                        params.push("2".to_string());
                    }
                    if italic && !cur_italic {
                        params.push("3".to_string());
                    }
                    if underline && !cur_underline {
                        params.push("4".to_string());
                    }
                    if inverse && !cur_inverse {
                        params.push("7".to_string());
                    }
                    if !params.is_empty() {
                        line.push_str("\x1b[");
                        line.push_str(&params.join(";"));
                        line.push('m');
                        sgr_used = true;
                    }
                    cur_fg = fg;
                    cur_bg = bg;
                    cur_bold = bold;
                    cur_dim = dim;
                    cur_italic = italic;
                    cur_underline = underline;
                    cur_inverse = inverse;
                }
                line.push_str(chunk);
                used += w;
            }
            if sgr_used {
                line.push_str("\x1b[0m");
            }
            out.push(line);
        }
        out
    }
}

/// How a pane's visible screen is serialized for remote clients
/// (HTTP `/status` & `/panes`, MCP `get_screen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenFormat {
    Plain,
    Ansi,
}

/// A screen that can be rendered as plain or SGR-colored text. Implemented by
/// [`Pane`] so the HTTP and MCP layers select an encoding without duplicating
/// the cell-walking logic.
// §5 remote-facing screen serialization (shared by the HTTP server and MCP).
pub trait ScreenSource {
    /// Visible rows in `format` (trailing blanks padded/trimmed per format).
    fn screen_lines(&self, format: ScreenFormat) -> Vec<String>;

    /// The rows joined with `\n`.
    fn screen_text(&self, format: ScreenFormat) -> String {
        self.screen_lines(format).join("\n")
    }
}

impl ScreenSource for Pane {
    fn screen_lines(&self, format: ScreenFormat) -> Vec<String> {
        match format {
            ScreenFormat::Plain => self.grid_lines(),
            ScreenFormat::Ansi => self.grid_lines_ansi(),
        }
    }
}

/// Append one SGR color selector for `color` (`38;…` fg, `48;…` bg).
/// `Default` emits nothing: callers reset instead.
// §5 ANSI helper for the MCP `format: "ansi"` path (used by `grid_lines_ansi`).
fn push_color_param(params: &mut Vec<String>, color: vt100::Color, bg: bool) {
    match color {
        vt100::Color::Default => {}
        vt100::Color::Idx(i) => {
            if i < 8 {
                params.push(format!("{}", (if bg { 40 } else { 30 }) + i as u16));
            } else if i < 16 {
                params.push(format!(
                    "{}",
                    (if bg { 100 } else { 90 }) + (i - 8) as u16
                ));
            } else {
                let base = if bg { 48 } else { 38 };
                params.push(format!("{base};5;{i}"));
            }
        }
        vt100::Color::Rgb(r, g, b) => {
            let base = if bg { 48 } else { 38 };
            params.push(format!("{base};2;{r};{g};{b}"));
        }
    }
}

/// Serializes tests that spawn real shells: parallel ConPTY + `cmd.exe`
/// spawn storms intermittently stall for a minute or more (conhost startup
/// serialization / AV scanning), so PTY tests take this guard.
// §6 Test support (serializes live-shell tests; pure helpers in §7).
#[cfg(test)]
pub(crate) static PTY_TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Lock [`PTY_TEST_GUARD`], recovering from a poisoned predecessor so one
/// panicking PTY test cannot wedge the rest of the suite.
#[cfg(test)]
pub(crate) fn lock_pty_tests() -> std::sync::MutexGuard<'static, ()> {
    PTY_TEST_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Occurrences of `needle` in `data` that end *after* byte `skip`. `skip` is
/// the length of the tail carried over from the previous chunk: a query that
/// lies wholly inside it was already answered, so counting it again would type
/// a second reply (`ESC[1;1R`, `ESC[0n`, ...) into the shell.
fn count_from(data: &[u8], needle: &[u8], skip: usize) -> usize {
    if needle.is_empty() || data.len() < needle.len() {
        return 0;
    }
    data.windows(needle.len())
        .enumerate()
        .filter(|(start, w)| start + needle.len() > skip && *w == needle)
        .count()
}

/// Count terminal queries in `data`: `(cursor DSR, status DSR, cell-size)`,
/// ignoring any that end within the first `skip` bytes (already-seen tail).
/// Pure helper so the scanning is unit-testable without a live PTY.
// §7 Pure helpers (no pane state): query scanning, paste, prompt heuristics.
fn count_queries(data: &[u8], skip: usize) -> (usize, usize, usize) {
    (
        count_from(data, DSR, skip),
        count_from(data, DSR_STATUS, skip),
        count_from(data, CELL_SIZE, skip),
    )
}

/// Capability queries handled on top of the cursor/status/cell trio, with the
/// last `DECSET 2031` state seen (`None` when the toggle never appears).
#[derive(Default, Clone, Copy)]
struct Reports {
    da1: usize,
    color_scheme: usize,
    bg: usize,
    scheme_updates: Option<bool>,
}

impl Reports {
    /// Whether any counted query was present (the mode toggle is state, not a
    /// one-shot reply, so it is excluded).
    fn is_empty(&self) -> bool {
        self.da1 == 0 && self.color_scheme == 0 && self.bg == 0
    }
}

/// Count the capability queries in `data` (companion to `count_queries`),
/// ignoring any that end within the first `skip` bytes.
fn count_reports(data: &[u8], skip: usize) -> Reports {
    Reports {
        da1: count_from(data, DA1, skip) + count_from(data, DA1_BARE, skip),
        color_scheme: count_from(data, COLOR_SCHEME_QUERY, skip),
        bg: count_from(data, BG_QUERY, skip),
        scheme_updates: match (rfind(data, COLOR_SCHEME_ON), rfind(data, COLOR_SCHEME_OFF)) {
            (Some(on), Some(off)) => Some(on > off),
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        },
    }
}

/// Whether an sRGB background reads as light. Relative luminance (ITU-R
/// BT.709) above `0.6` matches the usual terminal auto dark/light heuristic.
fn scheme_is_light([r, g, b]: [u8; 3]) -> bool {
    let luma = r as f32 * 0.2627 + g as f32 * 0.6780 + b as f32 * 0.0593;
    luma / 255.0 > 0.6
}

/// `CSI ? 997 ; Ps n` color-scheme report for a background (`Ps=1` dark,
/// `Ps=2` light), the reply a real terminal pushes for `CSI ? 996 n` and
/// `DECSET 2031`.
fn scheme_report(bg: [u8; 3]) -> &'static str {
    if scheme_is_light(bg) {
        "\x1b[?997;2n"
    } else {
        "\x1b[?997;1n"
    }
}

/// `OSC 11 ; rgb:RRRR/GGGG/BBBB ST` background report (each channel duplicated
/// to a 16-bit value), the reply to the `OSC 11 ; ?` query.
fn background_report([r, g, b]: [u8; 3]) -> String {
    format!("\x1b]11;rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\")
}

/// Last index of `needle` in `hay` (`None` when absent).
fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).rposition(|w| w == needle)
}

/// Mark pasted text with bracketed-paste markers when requested.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let mut buf = Vec::with_capacity(text.len() + 12);
        buf.extend_from_slice(b"\x1b[200~");
        // An embedded `ESC [ 2 0 1 ~` would end the bracket early and let the
        // rest of the clipboard run as typed input, so ESC never goes through.
        buf.extend(text.bytes().filter(|&b| b != 0x1b));
        buf.extend_from_slice(b"\x1b[201~");
        buf
    } else {
        text.as_bytes().to_vec()
    }
}

/// Largest char-boundary index `<= i` (never panics, never splits UTF-8).
fn char_floor(s: &str, mut i: usize) -> usize {
    if i > s.len() {
        i = s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Last `keep` characters of `s` (char-boundary safe), for carrying a split
/// escape sequence across PTY reads.
fn char_tail(s: &str, keep: usize) -> String {
    if s.chars().count() <= keep {
        return s.to_string();
    }
    let skip = s.chars().count() - keep;
    let idx = s
        .char_indices()
        .nth(skip)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    s[idx..].to_string()
}

/// Whether `path` names a local filesystem location.
///
/// The tracked cwd comes from *program output* (OSC 7, a prompt-looking
/// line). Checking `is_dir()` on a UNC path (`\\host\share`) makes Windows
/// open SMB to a host the output names — leaking the user's NTLM hash to an
/// attacker who can print text in the pane, and blocking the UI thread for
/// seconds. Such paths are never followed for cwd tracking.
fn is_local_path(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        match path.components().next() {
            Some(Component::Prefix(p)) => {
                !matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
            }
            _ => true,
        }
    }
    #[cfg(not(windows))]
    {
        // POSIX `//host/path` is the SMB-looking form.
        !path.to_string_lossy().starts_with("//")
    }
}

/// Directory shown by a trailing cmd/PowerShell prompt on `line`, if any.
///
/// Matches a drive (`C:\dir>`, also glued like `outputC:\dir>`) or UNC
/// (`\\srv\share>`) path ending the trimmed line at `>`, plus Unix paths
/// behind a PowerShell `PS ` prefix (`PS /home/u>`). Also matches a bracketed
/// absolute path (`┖[F:\dir]`, Clink/oh-my-posh style). Pure function: callers
/// check `is_dir` so prompt-like output never moves the tracked cwd.
fn cwd_from_prompt_line(line: &str) -> Option<std::path::PathBuf> {
    let t = line.trim_end();
    if t.len() < 3 || t.len() > 512 {
        return None;
    }
    // Bracketed prompt: `[<absolute path>]` with at most a short prompt glyph
    // before it (`┖[F:\dir]`, `❯[/home/u]`). Requiring the decoration keeps
    // ordinary output like `See [C:\path]` from moving the tracked cwd.
    if let Some(body) = t.strip_suffix(']')
        && let Some(open) = body.find('[')
    {
        let prefix = &body[..open];
        let decorated = prefix.chars().count() <= 2
            && !prefix
                .chars()
                .any(|c| c.is_ascii_alphanumeric() || matches!(c, '\\' | '/' | ':' | ' '));
        if decorated {
            let inner = body[open + 1..].trim();
            if looks_like_dir(inner) {
                return Some(std::path::PathBuf::from(inner));
            }
        }
    }
    // Shortest real prompt is `C:\>`; cap length so hostile output stays cheap.
    if !t.ends_with('>') || t.len() < 4 {
        return None;
    }
    let body = &t[..t.len() - 1];
    let b = body.as_bytes();
    // Last `X:\` / `X:/` opener anywhere (handles prompts glued to output).
    let mut drive: Option<usize> = None;
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i].is_ascii_alphabetic() && b[i + 1] == b':' && (b[i + 2] == b'\\' || b[i + 2] == b'/')
        {
            drive = Some(i);
        }
        i += 1;
    }
    // Last UNC opener.
    let unc = body.rfind("\\\\");
    let start = match (drive, unc) {
        (Some(d), Some(u)) => Some(d.max(u)),
        (Some(d), None) => Some(d),
        (None, Some(u)) => Some(u),
        (None, None) => unix_prompt_path(body),
    }?;
    let candidate = body[start..].trim();
    if !looks_like_dir(candidate) {
        return None;
    }
    Some(std::path::PathBuf::from(candidate))
}

/// Start index of a Unix prompt path: `PS /home/u` (PowerShell prefix) or a
/// whole-line absolute path (`/home/u`). Glued output is not handled -- the
/// drive/UNC arms above own the general case.
fn unix_prompt_path(body: &str) -> Option<usize> {
    if let Some(rest) = body
        .strip_prefix("PS ")
        .or_else(|| body.strip_prefix("PS\t"))
    {
        if rest.starts_with('/') {
            return Some(body.len() - rest.len());
        }
        return None;
    }
    if body.starts_with('/') {
        return Some(0);
    }
    None
}

/// Shape check before the `is_dir` syscall: absolute-looking, bounded, and
/// free of characters Windows paths can never contain.
fn looks_like_dir(candidate: &str) -> bool {
    if candidate.is_empty() || candidate.len() > 32767 {
        return false;
    }
    let b = candidate.as_bytes();
    let absolute = (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || candidate.starts_with("\\\\")
        || candidate.starts_with('/');
    if !absolute {
        return false;
    }
    if candidate.contains(['<', '>', '|', '?', '*', '"']) {
        return false;
    }
    if candidate.chars().any(|c| c.is_control()) {
        return false;
    }
    if candidate.starts_with("\\\\") {
        // `\\server\share` at minimum: ["", "", server, share].
        let parts: Vec<&str> = candidate.split('\\').collect();
        if parts.len() < 4 || parts[2].is_empty() || parts[3].is_empty() {
            return false;
        }
    }
    true
}

/// Guess the shell flavour from the program name, to pick cwd-query syntax.
fn detect_shell(prog: &str) -> ShellKind {
    let name = std::path::Path::new(prog)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(prog)
        .to_ascii_lowercase();
    if name.contains("cmd") {
        ShellKind::Cmd
    } else if name.contains("pwsh") || name.contains("powershell") {
        ShellKind::PowerShell
    } else {
        ShellKind::Posix
    }
}

/// Everything after the first newline (the prompt/echo line).
fn drop_first_line(s: &str) -> &str {
    match s.find('\n') {
        Some(i) => &s[i + 1..],
        None => "",
    }
}

/// Heuristic: does this look like a shell prompt line?
/// Matches cmd (`F:\x>`), bash/zsh (`$`/`%`/`#`), and PowerShell (`PS C:\>`).
fn promptish(line: &str) -> bool {
    let t = line.trim_end();
    if t.is_empty() {
        return false;
    }
    matches!(t.chars().last(), Some('>') | Some('$') | Some('%') | Some('#'))
}

// §8 Inline unit tests (live-PTy tests live in `test/pty_tests.rs`).

#[cfg(test)]
mod win32_mode_tests {
    use super::*;

    /// The mode toggle is found wherever it appears (last wins), including a
    /// sequence glued to other output.
    #[test]
    fn detects_win32_input_mode_toggle() {
        assert_eq!(rfind(b"ab\x1b[?9001hcd", WIN32_INPUT_ON), Some(2));
        assert_eq!(rfind(b"ab\x1b[?9001hcd", WIN32_INPUT_OFF), None);
        assert_eq!(rfind(b"\x1b[?9001l", WIN32_INPUT_OFF), Some(0));
        // Both present: the later one decides.
        let mut both = b"\x1b[?9001h".to_vec();
        both.extend_from_slice(b"\x1b[?9001l");
        assert!(rfind(&both, WIN32_INPUT_OFF) > rfind(&both, WIN32_INPUT_ON));
    }
}

#[cfg(test)]
mod query_tests {
    use super::{CELL_SIZE, DSR, DSR_STATUS, QUERY_TAIL_KEEP, background_report, count_queries, count_reports, scheme_is_light, scheme_report};

    #[test]
    fn counts_each_query_kind() {
        // Cursor DSR, status DSR and cell-size side by side.
        let mut burst = Vec::new();
        burst.extend_from_slice(b"hello");
        burst.extend_from_slice(DSR);
        burst.extend_from_slice(DSR_STATUS);
        burst.extend_from_slice(CELL_SIZE);
        burst.extend_from_slice(DSR);
        assert_eq!(count_queries(&burst, 0), (2, 1, 1));
    }

    #[test]
    fn ignores_lookalikes_and_own_replies() {
        // Our own replies must not re-trigger: CPR `ESC[5;1R` is not
        // `ESC[5n`, and the cell reply `ESC[6;16;8t` is not `ESC[6n`.
        assert_eq!(count_queries(b"\x1b[5;1R", 0), (0, 0, 0));
        assert_eq!(count_queries(b"\x1b[6;16;8t", 0), (0, 0, 0));
        assert_eq!(count_queries(b"\x1b[0n", 0), (0, 0, 0));
        assert_eq!(count_queries(b"plain output", 0), (0, 0, 0));
        assert_eq!(count_queries(b"\x1b[", 0), (0, 0, 0));
    }

    #[test]
    fn split_query_survives_chunk_boundary() {
        // `ESC[16t` split as `ESC[1` + `6t`: trailing tail + head rescan.
        let (head, tail) = CELL_SIZE.split_at(3);
        // First chunk alone: nothing complete yet.
        assert_eq!(count_queries(head, 0), (0, 0, 0));
        // Tail kept from the first chunk + second chunk completes it.
        let keep = QUERY_TAIL_KEEP.min(head.len());
        let mut joined = Vec::from(&head[head.len() - keep..]);
        joined.extend_from_slice(tail);
        assert_eq!(count_queries(&joined, keep), (0, 0, 1));
    }

    #[test]
    fn query_inside_carried_tail_is_not_answered_twice() {
        // A complete `ESC[6n` at the end of chunk 1 stays in the carried tail;
        // scanning `tail + chunk 2` must not count it a second time.
        let mut chunk1 = b"hello".to_vec();
        chunk1.extend_from_slice(DSR);
        let keep = QUERY_TAIL_KEEP.min(chunk1.len());
        let tail = &chunk1[chunk1.len() - keep..];
        assert_eq!(count_queries(&chunk1, 0), (1, 0, 0));
        let mut scan = tail.to_vec();
        scan.extend_from_slice(b"world");
        assert_eq!(count_queries(&scan, tail.len()), (0, 0, 0));
        // ...but a new query in chunk 2 still counts, even next to the old one.
        scan.extend_from_slice(DSR);
        assert_eq!(count_queries(&scan, tail.len()), (1, 0, 0));
        // Capability reports follow the same rule.
        let mut c = b"x\x1b[c".to_vec();
        assert_eq!(count_reports(&c, 0).da1, 1);
        c.extend_from_slice(b"y");
        assert_eq!(count_reports(&c, 4).da1, 0);
    }

    #[test]
    fn cell_reply_format_matches_xtwinops() {
        // `CSI 16 t` answers `CSI 6 ; height ; width t`.
        let (w, h) = (8u32, 16u32);
        let report = format!("\x1b[6;{h};{w}t");
        assert_eq!(report, "\x1b[6;16;8t");
    }

    #[test]
    fn counts_capability_reports() {
        // yazi's startup burst: DA1, color-scheme query, background query,
        // then it enables scheme updates.
        let mut burst = Vec::new();
        burst.extend_from_slice(b"\x1b[0c");
        burst.extend_from_slice(b"\x1b[?996n");
        burst.extend_from_slice(b"\x1b]11;?\x07");
        burst.extend_from_slice(b"\x1b[?2031h");
        let r = count_reports(&burst, 0);
        assert_eq!((r.da1, r.color_scheme, r.bg), (1, 1, 1));
        assert_eq!(r.scheme_updates, Some(true));
        assert!(!r.is_empty());
    }

    #[test]
    fn bare_da1_and_toggle_off() {
        let r = count_reports(b"\x1b[c\x1b[?2031l", 0);
        assert_eq!(r.da1, 1);
        assert_eq!(r.scheme_updates, Some(false));
        assert!(!r.is_empty());
        // The mode toggle alone is state, not a counted one-shot query.
        assert!(count_reports(b"\x1b[?2031l", 0).is_empty());
    }

    #[test]
    fn background_reports_are_capped_by_query_count() {
        // Two `OSC 11` queries -> two answers; unrelated output counts none.
        assert_eq!(count_reports(b"\x1b]11;?\x07\x1b]11;?\x1b\\", 0).bg, 2);
        assert!(count_reports(b"just plain text", 0).is_empty());
    }

    #[test]
    fn scheme_is_light_tracks_luminance() {
        assert!(!scheme_is_light([0x10, 0x10, 0x14])); // default dark theme bg
        assert!(scheme_is_light([0xff, 0xff, 0xff]));
        assert!(scheme_is_light([0xfa, 0xfa, 0xfa]));
        assert!(!scheme_is_light([0x28, 0x28, 0x28]));
    }

    #[test]
    fn report_bytes_match_expected_protocol() {
        // Dark background -> `CSI ? 997 ; 1 n`; light -> `; 2 n`.
        assert_eq!(scheme_report([0x10, 0x10, 0x14]), "\x1b[?997;1n");
        assert_eq!(scheme_report([0xff, 0xff, 0xff]), "\x1b[?997;2n");
        // `OSC 11` duplicates each byte into a 16-bit channel, ST-terminated.
        assert_eq!(
            background_report([0x10, 0x10, 0x14]),
            "\x1b]11;rgb:1010/1010/1414\x1b\\"
        );
        assert_eq!(background_report([0, 0, 0]), "\x1b]11;rgb:0000/0000/0000\x1b\\");
    }
}

#[cfg(test)]
mod yank_tests {
    use super::drop_first_line;

    #[test]
    fn drops_prompt_and_echo_line() {
        // Segment between two OSC markers: prompt line, then output.
        assert_eq!(drop_first_line("PS> echo hi\nhi\n"), "hi\n");
        assert_eq!(drop_first_line("no newline"), "");
        assert_eq!(drop_first_line("a\nb"), "b");
    }

    #[test]
    fn char_floor_never_splits_utf8() {
        let s = "aé"; // 'é' is 2 bytes: boundaries 0,1,3
        assert_eq!(super::char_floor(s, 2), 1);
        assert_eq!(super::char_floor(s, 3), 3);
        assert_eq!(super::char_floor(s, 99), 3);
        assert_eq!(super::char_floor(s, 0), 0);
    }

    /// Prompt output naming a network share must not be probed with `is_dir`
    /// (that opens SMB to the named host and leaks the user's credentials).
    #[test]
    fn network_paths_are_not_probed() {
        use super::is_local_path;
        assert!(is_local_path(std::path::Path::new("/home/u")));
        if cfg!(windows) {
            assert!(is_local_path(std::path::Path::new(r"F:\work")));
            assert!(is_local_path(std::path::Path::new(r"C:\work")));
            assert!(!is_local_path(std::path::Path::new(r"\\srv\share")));
            assert!(!is_local_path(std::path::Path::new(r"\\?\UNC\srv\share")));
        } else {
            assert!(is_local_path(std::path::Path::new("/tmp")));
            assert!(!is_local_path(std::path::Path::new("//srv/share")));
        }
    }

    #[test]
    fn detects_shell_flavour() {        use super::{ShellKind, detect_shell};
        assert_eq!(detect_shell("C:\\Windows\\System32\\cmd.exe"), ShellKind::Cmd);
        assert_eq!(detect_shell("pwsh"), ShellKind::PowerShell);
        assert_eq!(detect_shell("/bin/bash"), ShellKind::Posix);
    }

    #[test]
    fn prompt_line_parsing() {
        use super::cwd_from_prompt_line;
        let p = |s: &str| cwd_from_prompt_line(s).map(|p| p.to_string_lossy().into_owned());
        // cmd, PowerShell, glued output, UNC.
        assert_eq!(p("F:\\work>"), Some("F:\\work".into()));
        assert_eq!(p("PS C:\\work>"), Some("C:\\work".into()));
        assert_eq!(p("downloaded 100%C:\\work>"), Some("C:\\work".into()));
        assert_eq!(p("\\\\srv\\share>"), Some("\\\\srv\\share".into()));
        assert_eq!(p("PS /home/u>"), Some("/home/u".into()));
        assert_eq!(p("C:/work>"), Some("C:/work".into()));
        // Bracketed prompts (Clink/oh-my-posh): `┖[F:\dir]`.
        assert_eq!(p("┖[F:\\work]"), Some("F:\\work".into()));
        assert_eq!(p("[C:/work]"), Some("C:/work".into()));
        assert_eq!(p("[\\\\srv\\share]"), Some("\\\\srv\\share".into()));
        assert_eq!(p("┏[a][b][master ≢ ~5]"), None);
        assert_eq!(p("[work]"), None);
        assert_eq!(p("See [C:\\work]"), None);
        // Not prompts: wrong terminator, relative, junk, bare markers.
        assert_eq!(p("F:\\work$"), None);
        assert_eq!(p("work>"), None);
        assert_eq!(p(">"), None);
        assert_eq!(p(""), None);
        assert_eq!(p("\\\\srv>"), None);
        assert_eq!(p("see /tmp>"), None);
        assert_eq!(p("C:\\a|b>"), None);
    }
}

/// Split `"prog arg1 arg2"`; empty -> platform default shell.
fn split_shell(shell: &str) -> (String, Vec<String>) {
    let shell = shell.trim();
    if shell.is_empty() {
        return (default_shell(), Vec::new());
    }
    let mut parts = shell.split_whitespace();
    let prog = parts.next().unwrap_or("sh").to_string();
    let args = parts.map(|s| s.to_string()).collect();
    (prog, args)
}

/// Platform default shell.
fn default_shell() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into())
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "sh".into())
    }
}

#[cfg(test)]
#[path = "../test/pty_tests.rs"]
mod tests;
