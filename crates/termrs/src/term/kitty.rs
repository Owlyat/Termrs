//! Terminal image protocols: receive images a pane's programs transmit.
//!
//! Termrs **is** the terminal, so a hosted TUI (e.g. one using
//! `ratatui-image`) can hand it images and have them drawn crisply through the
//! GPU post-process pass (`image_gpu.rs`) instead of falling back to coarse
//! half-block art. Two protocols are understood:
//!
//! * **Kitty graphics** (APC `ESC _ G … ESC \`):
//!   - *Unicode placeholders* (`ratatui-image`'s kitty path): the image is
//!     transmitted once as a *virtual* placement (`U=1`) and drawn by writing
//!     the placeholder character `U+10EEEE` into the text grid, with the image
//!     id in the foreground colour. [`KittyStore::graphics`] scans the
//!     `vt100::Screen` for those cells and maps their bounding box onto the
//!     image.
//!   - *Direct placement* (`a=T`/`a=p`): the image is placed at the cursor for
//!     `c` columns by `r` rows.
//! * **iTerm2 inline images** (OSC `ESC ] 1337 ; File=…:<base64> BEL`): the PNG
//!   is placed at the cursor. This is what `ratatui-image` uses in WezTerm-
//!   style terminals, and the reason a program may never take the kitty path.
//!
//! [`KittyStore::feed`] is fed the raw PTY bytes on the reader side of
//! `Pane::poll`. It forwards plain bytes to the `vt100` parser and intercepts
//! the image sequences between them, so an iTerm2 image is anchored to the
//! cursor *at the moment it is written*. Incomplete sequences split across
//! reads are buffered, and any reply a program waits for (the kitty capability
//! query) is returned for the caller to write back.

use std::sync::{Weak, mpsc};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;

// File order (§7-module-map §3): §1 tunables → §2 types → §4 `feed` entry →
// §5 protocol handlers → §7 screen/bbox helpers.

// §1 Tunables.

/// Placeholder character kitty reserves for virtual image placement.
pub(crate) const PLACEHOLDER: char = '\u{10EEEE}';

/// Images retained per pane. Album art retransmits on every track change, so
/// this must be bounded or a long session leaks memory (and GPU textures).
const MAX_IMAGES: usize = 24;

/// Cap on a single in-progress control string, so a broken or hostile stream
/// cannot grow the reassembly buffer without bound.
const MAX_APC: usize = 8 * 1024 * 1024;

/// Cap on the base64 text accumulated across `m=1` chunks of one transmission.
/// `MAX_APC` bounds each control string, not their sum, so without this a
/// hostile stream of endless chunks grows `PendingTx::data` until OOM.
pub(crate) const MAX_PENDING: usize = 64 * 1024 * 1024;

/// Largest accepted image side, in pixels. Stays under the 8192 texture-size
/// limit every wgpu backend guarantees; an upload past the device limit is a
/// validation error that aborts the whole process.
pub(crate) const MAX_DIM: u32 = 8192;

/// Largest accepted image area (64 MiB of RGBA), whatever the side lengths.
const MAX_PIXELS: u64 = 16 * 1024 * 1024;

/// Decoded bytes retained per pane across all stored images. The image-count
/// cap alone allows `MAX_IMAGES` images of `MAX_PIXELS` each (1.5 GiB).
pub(crate) const MAX_STORE_BYTES: usize = 256 * 1024 * 1024;

// §2 Types.

/// One decoded image, keyed by its protocol id.
pub(crate) struct Image {
    width: u32,
    height: u32,
    pub(crate) rgba: Arc<Vec<u8>>,
    /// Bumped on every (re)transmission, so the GPU cache re-uploads on change.
    pub(crate) generation: u64,
}

/// A direct (`a=p`/`a=T`) placement at an absolute grid cell.
struct Placement {
    image_id: u32,
    /// Kitty placement id (`p`); `0` is the default placement. Placements of
    /// one image are identified by `(image_id, placement_id)`.
    placement_id: u32,
    col: u16,
    row: u16,
    /// Cell span. `0` means "derive from the image pixel size and the cell
    /// size" (kitty placements with no explicit `c`/`r`); iTerm2 placements
    /// store their resolved span here so drawing uses the same cells that were
    /// stamped when the image arrived.
    cols: u16,
    rows: u16,
    /// Source crop `(x, y, w, h)` in image pixels (`0` w/h means full).
    crop: [u32; 4],
    /// Kitty z-index (higher draws on top).
    z: i32,
    /// Drawn on the alternate screen (full-screen app) rather than the main
    /// one, so it is only shown while that screen is active.
    alt: bool,
    /// iTerm2 images are attached to cells (like WezTerm): the cells under the
    /// image are stamped with this foreground marker, and the image is dropped
    /// as soon as any of them is overwritten or erased. `None` for kitty
    /// placements, which have explicit delete commands.
    marker: Option<[u8; 3]>,
}

/// One image ready to draw: pixel data plus the cell rectangle it covers.
pub struct PaneGraphic {
    /// Stable identity for the GPU texture cache (`pane`, image, generation).
    pub key: u64,
    /// Placement index within this image, so one texture can back several
    /// visible runs when text overwrites part of a placeholder grid.
    pub placement: u32,
    /// Kitty image id this placement belongs to (diagnostics/status).
    pub image_id: u32,
    /// Absolute cell rectangle `(x, y, width, height)` on the screen.
    pub cells: (u16, u16, u16, u16),
    /// Source sub-rectangle in the image, as normalised `(u0, v0, u1, v1)`.
    pub uv: [f32; 4],
    pub image: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

/// Inclusive cell bounds `(minx, miny, maxx, maxy)`.
type Bounds = (u16, u16, u16, u16);

/// Last full placeholder bounds per `(image id, generation)`.
type FullCellMap = HashMap<(u32, u64), Bounds>;

/// A partially parsed graphics command (chunked transmissions).
#[derive(Default, Clone)]
pub(crate) struct Control {
    pub(crate) action: Option<char>,
    pub(crate) format: Option<u32>,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    pub(crate) id: Option<u32>,
    cols: Option<u16>,
    rows: Option<u16>,
    pub(crate) more: bool,
    more_set: bool,
    pub(crate) virtual_placement: bool,
    virtual_placement_set: bool,
    compression: bool,
    compression_set: bool,
    delete: Option<char>,
    crop_x: Option<u32>,
    crop_y: Option<u32>,
    crop_w: Option<u32>,
    crop_h: Option<u32>,
    placement_id: Option<u32>,
    z_index: Option<i32>,
    cursor_policy: Option<char>,
    quiet: Option<u8>,
}

impl Control {
    /// Merge fields carried by a continuation chunk into this control without
    /// clearing fields that were only present on the first chunk.
    fn merge_from(&mut self, other: &Control) {
        if self.action.is_none() {
            self.action = other.action;
        }
        if self.format.is_none() {
            self.format = other.format;
        }
        if self.width.is_none() {
            self.width = other.width;
        }
        if self.height.is_none() {
            self.height = other.height;
        }
        if self.id.is_none() {
            self.id = other.id;
        }
        if self.cols.is_none() {
            self.cols = other.cols;
        }
        if self.rows.is_none() {
            self.rows = other.rows;
        }
        if self.delete.is_none() {
            self.delete = other.delete;
        }
        if self.crop_x.is_none() {
            self.crop_x = other.crop_x;
        }
        if self.crop_y.is_none() {
            self.crop_y = other.crop_y;
        }
        if self.crop_w.is_none() {
            self.crop_w = other.crop_w;
        }
        if self.crop_h.is_none() {
            self.crop_h = other.crop_h;
        }
        if self.placement_id.is_none() {
            self.placement_id = other.placement_id;
        }
        if self.z_index.is_none() {
            self.z_index = other.z_index;
        }
        if self.cursor_policy.is_none() {
            self.cursor_policy = other.cursor_policy;
        }
        if self.quiet.is_none() {
            self.quiet = other.quiet;
        }
        if !self.virtual_placement_set && other.virtual_placement_set {
            self.virtual_placement = other.virtual_placement;
            self.virtual_placement_set = true;
        }
        if !self.compression_set && other.compression_set {
            self.compression = other.compression;
            self.compression_set = true;
        }
        if other.more_set {
            self.more = other.more;
            self.more_set = true;
        }
    }
}

/// A transmission whose payload is still arriving (`m=1` chunks).
pub(crate) struct PendingTx {
    control: Control,
    pub(crate) data: String,
}

/// Per-pane image store + control-string parser.
#[derive(Default)]
pub struct KittyStore {
    pub(crate) images: HashMap<u32, Image>,
    /// Low 24 bits of an id (its foreground colour) -> full id, so placeholder
    /// cells can resolve the image they name.
    color: HashMap<u32, u32>,
    /// Insertion order of ids, for eviction.
    order: Vec<u32>,
    placements: Vec<Placement>,
    /// Incomplete control string kept across `feed` calls.
    buffer: Vec<u8>,
    /// Payload bytes of the unterminated sequence in `buffer` already searched
    /// for its terminator, so each read only scans what is new.
    scanned: usize,
    pub(crate) pending: Option<PendingTx>,
    /// Monotonic generation, bumped whenever any image changes.
    generation: u64,
    /// Counter for synthetic ids of protocol-less images (iTerm2), whose
    /// sequence carries no id.
    next_direct: u32,
    /// Whether the pane is on the alternate screen, tracked across `feed` so
    /// screen switches can drop that screen's placements.
    alt_screen: bool,
    /// GPU cell size, needed to size (and stamp) iTerm2 images at the moment
    /// they arrive.
    cell_px: (u32, u32),
    /// Last fully visible placeholder rectangle per image, so an occluded
    /// frame still maps its visible runs to the right part of the image.
    full_cells: RefCell<FullCellMap>,
    /// Source crop of each image's virtual placement, applied to placeholder UV.
    virtual_crop: HashMap<u32, [u32; 4]>,
    /// Oversized/incomplete DCS: drop bytes until the next ST terminator.
    discard_dcs: bool,
    /// Previous discard chunk ended on ESC (ST `ESC \` split across reads).
    discard_esc: bool,
    /// Background decoder, started on first use. Without a waker (nothing to
    /// redraw, as in tests) images are decoded inline instead.
    decoder: Option<Decoder>,
    waker: Option<crossbeam_channel::Sender<()>>,
    /// Liveness handle per image still being decoded: dropping it (the image
    /// was replaced or deleted) makes the worker skip the job.
    decoding: HashMap<u32, Arc<()>>,
}

/// Turns an encoded payload into RGBA; `None` if it is corrupt.
type DecodeFn = Box<dyn FnOnce() -> Option<Vec<u8>> + Send>;

struct Job {
    id: u32,
    generation: u64,
    live: Weak<()>,
    decode: DecodeFn,
}

struct Decoder {
    jobs: mpsc::Sender<Job>,
    done: mpsc::Receiver<(u32, u64, Option<Vec<u8>>)>,
}

impl Decoder {
    /// Start a worker; it exits once the store (the job sender) is dropped.
    fn spawn(wake: crossbeam_channel::Sender<()>) -> Option<Self> {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done) = mpsc::channel();
        std::thread::Builder::new()
            .name("image-decode".into())
            .spawn(move || {
                for job in job_rx {
                    if job.live.upgrade().is_none() {
                        continue;
                    }
                    let rgba = (job.decode)();
                    if done_tx.send((job.id, job.generation, rgba)).is_err()
                        || wake.send(()).is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| log::warn!("image decoder thread failed to start: {e}"))
            .ok()?;
        Some(Self { jobs, done })
    }
}

impl KittyStore {
    /// Fresh, empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode encoded images on a background thread, pinging `wake` as each
    /// one becomes drawable (see [`KittyStore::collect_decoded`]).
    pub fn set_waker(&mut self, wake: crossbeam_channel::Sender<()>) {
        self.waker = Some(wake);
    }

    /// Adopt finished background decodes, returning how many arrived.
    pub fn collect_decoded(&mut self) -> usize {
        let Some(decoder) = &self.decoder else {
            return 0;
        };
        let done: Vec<_> = decoder.done.try_iter().collect();
        let count = done.len();
        for (id, generation, rgba) in done {
            // The image may have been replaced or deleted meanwhile.
            let Some(img) = self.images.get_mut(&id) else {
                continue;
            };
            if img.generation != generation {
                continue;
            }
            self.decoding.remove(&id);
            match rgba {
                Some(rgba) => img.rgba = Arc::new(rgba),
                None => {
                    self.remove_image(id);
                    self.placements.retain(|p| p.image_id != id);
                }
            }
        }
        if count > 0 {
            self.evict_to_budget();
        }
        count
    }

    // §4 `feed` entry — the reader calls this once per PTY chunk.

    /// Consume raw PTY output: forward plain bytes to `parser` and intercept
    /// image sequences between them, returning any reply the app is waiting
    /// for (kitty capability queries). Interleaving matters — an iTerm2 image
    /// is anchored to the cursor at the exact point its sequence is written,
    /// so the parser must have processed everything before it first.
    pub fn feed(&mut self, bytes: &[u8], parser: &mut vt100::Parser) -> Vec<u8> {
        let mut bytes = bytes;
        if self.discard_dcs {
            if self.discard_esc {
                self.discard_esc = false;
                if let Some(rest) = bytes.strip_prefix(b"\\") {
                    self.discard_dcs = false;
                    bytes = rest;
                } else if bytes.first() == Some(&0x18) || bytes.first() == Some(&0x1a) {
                    self.discard_dcs = false;
                    bytes = bytes.get(1..).unwrap_or(&[]);
                }
            }
            if self.discard_dcs {
                match find_dcs_end(bytes) {
                    Some(DcsEnd::St(end, term)) | Some(DcsEnd::Abort(end, term)) => {
                        self.discard_dcs = false;
                        bytes = bytes.get(end.saturating_add(term)..).unwrap_or(&[]);
                    }
                    None => {
                        if bytes.last() == Some(&0x1b) {
                            self.discard_esc = true;
                        }
                        return Vec::new();
                    }
                }
            }
        }
        let mut data = std::mem::take(&mut self.buffer);
        // Belongs to the sequence at the head of `data`, if any.
        let mut scanned = std::mem::take(&mut self.scanned);
        data.extend_from_slice(bytes);
        let mut replies = Vec::new();
        let mut fed = 0usize; // data[..fed] already handed to the parser
        let mut i = 0usize;
        let mut complete = true;
        while i + 1 < data.len() {
            // Only the carried-over sequence (at offset 0) can skip bytes.
            let skip = if i == 0 { std::mem::take(&mut scanned) } else { 0 };
            let kind = graphics_start(&data[i..]);
            match kind {
                Start::No => i += 1,
                // A possible OSC-1337 head split mid-prefix: wait for more.
                Start::OscMaybe | Start::DcsMaybe => {
                    complete = false;
                    break;
                }
                Start::Apc | Start::Osc | Start::Dcs => {
                    parser.process(&data[fed..i]);
                    // Images are placed on the screen that is active when they
                    // arrive, so settle the screen state before handling them.
                    self.sync_screen(parser.screen());
                    fed = i;
                    let rest = &data[i + 2 + skip..];
                    let found = if matches!(kind, Start::Dcs) {
                        find_dcs_end(rest).map(|e| match e {
                            DcsEnd::St(end, term) => (skip + end, term, false),
                            DcsEnd::Abort(end, term) => (skip + end, term, true),
                        })
                    } else {
                        find_string_end(rest).map(|(end, term)| (skip + end, term, false))
                    };
                    match found {
                        Some((end, term, cancelled)) => {
                            let body = &data[i + 2..i + 2 + end];
                            let cursor = parser.screen().cursor_position();
                            if !cancelled {
                                match kind {
                                    Start::Apc => {
                                        self.handle_apc(body, cursor, parser, &mut replies)
                                    }
                                    Start::Osc => self.handle_osc(body, cursor, parser),
                                    Start::Dcs => self.handle_dcs(body, cursor, parser),
                                    _ => {}
                                }
                            }
                            i += 2 + end + term;
                            fed = i;
                        }
                        // Unterminated (split across reads): keep it.
                        None => {
                            // Rescan the last byte: it may be the `ESC` of a
                            // split `ESC \`.
                            self.scanned = (data.len() - i - 2).saturating_sub(1);
                            complete = false;
                            break;
                        }
                    }
                }
            }
        }
        // A lone trailing `ESC` may head a sequence split across reads; hold it
        // back instead of feeding it and then missing the sequence.
        let tail = if !complete {
            fed
        } else if data.last() == Some(&0x1b) {
            data.len() - 1
        } else {
            data.len()
        };
        parser.process(&data[fed..tail]);
        self.sync_screen(parser.screen());
        // Reuse the allocation: copying the tail on every read is as quadratic
        // as rescanning it.
        data.drain(..tail);
        if !data.is_empty() {
            self.buffer = data;
        }
        if self.buffer.len() > MAX_APC {
            if self.buffer.get(..2) == Some(&[0x1b, b'P'][..]) {
                self.discard_dcs = true;
                self.discard_esc = false;
            }
            self.buffer.clear();
            self.scanned = 0;
        }
        replies
    }

    // §5 Protocol handlers.

    /// Track alternate-screen switches. Full-screen apps (yazi, vim) draw their
    /// previews on the alternate screen and often never send a kitty delete on
    /// exit; the terminal discards that screen, so its placements must go too.
    /// Placements made on the main screen are kept and hidden while alternate.
    fn sync_screen(&mut self, screen: &vt100::Screen) {
        let alt = screen.alternate_screen();
        if alt == self.alt_screen {
            return;
        }
        self.alt_screen = alt;
        self.placements.retain(|p| !p.alt);
    }

    /// Dispatch one complete APC body (bytes between `ESC _` and the
    /// terminator). Only graphics commands (`G…`) are handled.
    fn handle_apc(
        &mut self,
        body: &[u8],
        cursor: (u16, u16),
        parser: &mut vt100::Parser,
        replies: &mut Vec<u8>,
    ) {
        log::debug!(
            "kitty: apc {} bytes head={:?}",
            body.len(),
            String::from_utf8_lossy(&body[..body.len().min(48)])
        );
        if body.first() != Some(&b'G') {
            return;
        }
        let Ok(text) = std::str::from_utf8(&body[1..]) else {
            return;
        };
        let (control_str, payload) = match text.split_once(';') {
            Some((c, p)) => (c, p),
            None => (text, ""),
        };
        let control = parse_control(control_str);
        match control.action {
            Some('q') => self.answer_query(&control, replies),
            Some('t') | Some('T') | Some('f') => {
                self.transmit(&control, payload, cursor, parser)
            }
            Some('p') => self.put(&control, cursor, parser),
            Some('d') => self.delete(&control, cursor, parser.screen()),
            // A continuation chunk (`m=…` only) carries no action; it belongs
            // to the in-flight transmission, if there is one.
            None if self.pending.is_some() => {
                self.transmit(&control, payload, cursor, parser)
            }
            _ => {}
        }
    }

    /// Capability query: answer `OK` for a plain probe, `EINVAL` for the
    /// `o=z` compression probe (termrs does not inflate, so it must never
    /// claim to).
    fn answer_query(&self, control: &Control, replies: &mut Vec<u8>) {
        let id = control.id.unwrap_or(31);
        let fail = control.compression || id == 32;
        // Kitty quiet modes: q=1 suppresses OK replies (errors still reported),
        // q=2 suppresses every reply.
        let quiet = control.quiet.unwrap_or(0);
        if quiet >= 2 || (quiet == 1 && !fail) {
            return;
        }
        let body = if fail {
            format!("\x1b_Gi={id};EINVAL\x1b\\")
        } else {
            format!("\x1b_Gi={id};OK\x1b\\")
        };
        replies.extend_from_slice(body.as_bytes());
    }

    /// Reassemble a (possibly chunked) image transmission and store it.
    fn transmit(
        &mut self,
        control: &Control,
        payload: &str,
        cursor: (u16, u16),
        parser: &mut vt100::Parser,
    ) {
        if control.more {
            let p = self.pending.get_or_insert_with(|| PendingTx {
                control: Control::default(),
                data: String::new(),
            });
            p.control.merge_from(control);
            p.control.more = true;
            if p.data.len().saturating_add(payload.len()) > MAX_PENDING {
                log::warn!("kitty: chunked transmission exceeds {MAX_PENDING} bytes, dropped");
                self.pending = None;
                return;
            }
            p.data.push_str(payload);
            return;
        }
        let (ctrl, data) = match self.pending.take() {
            Some(mut p) => {
                if p.data.len().saturating_add(payload.len()) > MAX_PENDING {
                    log::warn!("kitty: chunked transmission exceeds {MAX_PENDING} bytes, dropped");
                    return;
                }
                p.control.merge_from(control);
                p.control.more = false;
                p.data.push_str(payload);
                (p.control, p.data)
            }
            None => (control.clone(), payload.to_string()),
        };
        if self.store(&ctrl, &data) {
            if ctrl.action == Some('T') && ctrl.virtual_placement {
                self.virtual_crop.insert(
                    ctrl.id.unwrap_or(0),
                    crop_tuple(&ctrl),
                );
            } else if ctrl.action == Some('T')
                && !ctrl.virtual_placement
                && let Some((_, rows)) = self.add_placement(&ctrl, cursor)
            {
                self.apply_cursor_policy(&ctrl, cursor, rows, parser);
            }
        }
    }

    /// Move the cursor below a direct placement unless `C=1` asks to keep it.
    fn apply_cursor_policy(
        &self,
        control: &Control,
        cursor: (u16, u16),
        rows: u16,
        parser: &mut vt100::Parser,
    ) {
        if control.cursor_policy == Some('1') {
            return;
        }
        let (screen_rows, screen_cols) = parser.screen().size();
        if screen_rows == 0 || screen_cols == 0 {
            return;
        }
        let (row, col) = cursor;
        let target_row = row
            .saturating_add(rows)
            .min(screen_rows.saturating_sub(1));
        let target_col = col.min(screen_cols.saturating_sub(1));
        let seq = format!(
            "\x1b[{};{}H",
            target_row.saturating_add(1),
            target_col.saturating_add(1)
        );
        parser.process(seq.as_bytes());
    }

    /// Place an already-transmitted image (`a=p`) at the cursor.
    fn put(&mut self, control: &Control, cursor: (u16, u16), parser: &mut vt100::Parser) {
        if let Some((_, rows)) = self.add_placement(control, cursor) {
            self.apply_cursor_policy(control, cursor, rows, parser);
        }
    }

    /// Delete images (`a=d`), honouring the common kitty delete selectors.
    fn delete(&mut self, control: &Control, cursor: (u16, u16), screen: &vt100::Screen) {
        match control.delete {
            Some('a') | Some('A') => {
                self.images.clear();
                self.color.clear();
                self.order.clear();
                self.placements.clear();
                self.full_cells.borrow_mut().clear();
                self.virtual_crop.clear();
                self.decoding.clear();
            }
            Some('p') | Some('P') => {
                // Placement-id delete: optionally restricted to one image id.
                if let Some(pid) = control.placement_id {
                    match control.id {
                        Some(id) => self
                            .placements
                            .retain(|p| !(p.image_id == id && p.placement_id == pid)),
                        None => self.placements.retain(|p| p.placement_id != pid),
                    }
                }
            }
            Some('c') => {
                // Delete every placement covering the cursor cell, plus a
                // placeholder image drawn at that cell.
                let (row, col) = cursor;
                let images = &self.images;
                let cell_px = self.cell_px();
                self.placements.retain(|p| {
                    let Some((pc, pr, cols, rows)) = Self::placement_rect(p, images, cell_px)
                    else {
                        return false;
                    };
                    !(row >= pr
                        && row < pr.saturating_add(rows)
                        && col >= pc
                        && col < pc.saturating_add(cols))
                });
                let mut ids = Vec::new();
                if let Some(id) = self.placeholder_id_at(screen, row, col) {
                    ids.push(id);
                }
                self.remove_ids(&ids);
            }
            Some('x') => {
                // Delete every placement covering the cursor column, plus
                // placeholder images drawn in that column.
                let (_, col) = cursor;
                let images = &self.images;
                let cell_px = self.cell_px();
                self.placements.retain(|p| {
                    let Some((pc, _, cols, _)) = Self::placement_rect(p, images, cell_px)
                    else {
                        return false;
                    };
                    !(col >= pc && col < pc.saturating_add(cols))
                });
                let (rows, _) = screen.size();
                let mut ids = Vec::new();
                for row in 0..rows {
                    if let Some(id) = self.placeholder_id_at(screen, row, col)
                        && !ids.contains(&id)
                    {
                        ids.push(id);
                    }
                }
                self.remove_ids(&ids);
            }
            _ => {
                // d=i / d=I (and the historical default): remove the image id
                // together with all of its placements.
                if let Some(id) = control.id {
                    self.remove_image(id);
                    self.placements.retain(|p| p.image_id != id);
                }
            }
        }
    }

    /// Resolve a placeholder cell's foreground colour to its image id.
    fn placeholder_id_at(&self, screen: &vt100::Screen, row: u16, col: u16) -> Option<u32> {
        let cell = screen.cell(row, col)?;
        if !cell.contents().starts_with(PLACEHOLDER) {
            return None;
        }
        let vt100::Color::Rgb(r, g, b) = cell.fgcolor() else {
            return None;
        };
        let key = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
        self.color.get(&key).copied()
    }

    /// Forget a list of image ids together with their placements.
    fn remove_ids(&mut self, ids: &[u32]) {
        for &id in ids {
            self.remove_image(id);
            self.placements.retain(|p| p.image_id != id);
        }
    }

    /// Cell rectangle `(col, row, cols, rows)` of a placement.
    fn placement_rect(
        p: &Placement,
        images: &HashMap<u32, Image>,
        cell_px: (u32, u32),
    ) -> Option<(u16, u16, u16, u16)> {
        let img = images.get(&p.image_id)?;
        let (cols, rows) = placement_cells(p.cols, p.rows, img.width, img.height, cell_px);
        Some((p.col, p.row, cols, rows))
    }

    /// Handle a complete DCS sixel body (`[P1;P2;P3]q<data>`).
    fn handle_dcs(&mut self, body: &[u8], cursor: (u16, u16), parser: &mut vt100::Parser) {
        let Some((width, height)) = crate::sixel::dimensions(body) else {
            log::debug!(
                "sixel: decode rejected {} bytes head={:?}",
                body.len(),
                String::from_utf8_lossy(&body[..body.len().min(32)])
            );
            return;
        };
        let id = self.fresh_direct_id();
        let body = body.to_vec();
        let decode = move || crate::sixel::decode(&body).map(|img| img.rgba);
        if !self.insert_encoded(id, width, height, Box::new(decode)) {
            return;
        }
        let (row, col) = cursor;
        let (screen_rows, screen_cols) = parser.screen().size();
        if screen_rows == 0 || screen_cols == 0 {
            return;
        }
        let (cols, rows) = resolve_iterm_cells(
            DimSpec::Auto,
            DimSpec::Auto,
            width,
            height,
            self.cell_px(),
            (screen_rows, screen_cols),
        );
        // One image per cell position: a redraw replaces the previous one.
        self.placements.retain(|p| !(p.col == col && p.row == row));
        let marker = marker_color(id);
        self.placements.push(Placement {
            image_id: id,
            placement_id: 0,
            col,
            row,
            cols,
            rows,
            crop: [0, 0, 0, 0],
            z: 0,
            alt: self.alt_screen,
            marker: Some(marker),
        });
        Self::stamp(parser, col, row, cols, rows, marker);
        let placed_rows = rows.min(screen_rows.saturating_sub(row)).max(1);
        let target_row = row
            .saturating_add(placed_rows)
            .min(screen_rows.saturating_sub(1));
        let seq = format!("\x1b[{};1H", target_row.saturating_add(1));
        parser.process(seq.as_bytes());
        if self.placements.len() > MAX_IMAGES {
            self.placements.remove(0);
        }
        log::debug!("sixel: image {id} {width}x{height} at ({col},{row})");
    }

    /// Handle one iTerm2 inline-image sequence (`1337;File=<args>:<base64>`).
    /// Only `inline=1` images are drawn; the placement is anchored at the
    /// cursor. `width`/`height` accept bare cell counts, `NNNpx` pixels,
    /// `NNN%` of the current screen size, or `auto` (the image's inherent
    /// size). When only one side is explicit the other follows the image's
    /// aspect ratio. `doNotMoveCursor=1` leaves the cursor on the first cell;
    /// otherwise the cursor moves to column 0 of the line after the image
    /// (clamped to the last row, never scrolling or wrapping the grid).
    fn handle_osc(&mut self, body: &[u8], cursor: (u16, u16), parser: &mut vt100::Parser) {
        let Ok(text) = std::str::from_utf8(body) else {
            return;
        };
        let Some(rest) = text.strip_prefix("1337;File=") else {
            return;
        };
        let Some((args, b64)) = rest.split_once(':') else {
            return;
        };
        let mut inline = false;
        let mut no_move = false;
        let mut width_spec = DimSpec::Auto;
        let mut height_spec = DimSpec::Auto;
        for kv in args.split(';') {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            match k {
                "inline" => inline = v.trim() == "1",
                "width" => width_spec = parse_dim(v),
                "height" => height_spec = parse_dim(v),
                "doNotMoveCursor" => no_move = v.trim() == "1",
                _ => {}
            }
        }
        if !inline {
            return;
        }
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            return;
        };
        let Some((width, height)) = probe_dimensions(&raw) else {
            return;
        };
        let id = self.fresh_direct_id();
        let decode = move || decode_bounded(&raw).map(image::RgbaImage::into_raw);
        if !self.insert_encoded(id, width, height, Box::new(decode)) {
            return;
        }
        let (row, col) = cursor;
        let (screen_rows, screen_cols) = parser.screen().size();
        if screen_rows == 0 || screen_cols == 0 {
            return;
        }
        let (cols, rows) = resolve_iterm_cells(
            width_spec,
            height_spec,
            width,
            height,
            self.cell_px(),
            (screen_rows, screen_cols),
        );
        // One image per cell position: a redraw replaces the previous one.
        self.placements.retain(|p| !(p.col == col && p.row == row));
        let marker = marker_color(id);
        self.placements.push(Placement {
            image_id: id,
            placement_id: 0,
            col,
            row,
            cols,
            rows,
            crop: [0, 0, 0, 0],
            z: 0,
            alt: self.alt_screen,
            marker: Some(marker),
        });
        // WezTerm attaches iTerm2 images to their cells, so overwriting a cell
        // removes the image. Stamp the covered cells with a unique foreground
        // colour (invisible on spaces) so `graphics` can tell when that happens:
        // any later write or erase replaces the marker and drops the image.
        Self::stamp(parser, col, row, cols, rows, marker);
        if !no_move {
            // iTerm2 lands the cursor below the image. Use absolute cursor
            // positioning instead of newlines so the stamp/image area never
            // wraps or scrolls the grid; clamp when the image reaches the
            // last row instead of scrolling the screen.
            let placed_rows = rows
                .min(screen_rows.saturating_sub(row))
                .max(1);
            let target_row = row
                .saturating_add(placed_rows)
                .min(screen_rows.saturating_sub(1));
            let seq = format!("\x1b[{};1H", target_row.saturating_add(1));
            parser.process(seq.as_bytes());
        }
        if self.placements.len() > MAX_IMAGES {
            self.placements.remove(0);
        }
        log::debug!("iterm2: image {id} {width}x{height} at ({col},{row})");
    }

    /// Paint the image's cell rectangle with marker-coloured spaces, restoring
    /// the cursor and SGR state afterwards so the hosted program never notices.
    /// The rectangle is clamped to the screen; each row is addressed
    /// absolutely (no newlines) so writing the right/bottom edge cannot scroll.
    fn stamp(
        parser: &mut vt100::Parser,
        col: u16,
        row: u16,
        cols: u16,
        rows: u16,
        marker: [u8; 3],
    ) {
        let (screen_rows, screen_cols) = parser.screen().size();
        if col >= screen_cols || row >= screen_rows {
            return;
        }
        let cols = cols.min(screen_cols.saturating_sub(col)).max(1);
        let rows = rows.min(screen_rows.saturating_sub(row)).max(1);
        let end_col = col.saturating_add(cols);
        let mut seq = Vec::new();
        // ESC 7 / ESC 8 save and restore the cursor *and* SGR state. Reset
        // inherited attributes first (reverse video, underline, ...) so the
        // marker reliably lands in the foreground colour.
        seq.extend_from_slice(b"\x1b7\x1b[0m");
        seq.extend_from_slice(
            format!("\x1b[38;2;{};{};{}m", marker[0], marker[1], marker[2]).as_bytes(),
        );
        for y in 0..rows {
            let screen_row = row.saturating_add(y);
            let mut x = col;
            while x < end_col {
                // Keep each cell's background (coalescing equal runs) so
                // dropping the image reveals the program's own colours rather
                // than the marker stamp.
                let bg = parser
                    .screen()
                    .cell(screen_row, x)
                    .map(|c| c.bgcolor())
                    .unwrap_or(vt100::Color::Default);
                let run_start = x;
                while x < end_col
                    && parser
                        .screen()
                        .cell(screen_row, x)
                        .map(|c| c.bgcolor())
                        .unwrap_or(vt100::Color::Default)
                        == bg
                {
                    x = x.saturating_add(1);
                }
                let run_len = usize::from(x.saturating_sub(run_start));
                let spaces = " ".repeat(run_len);
                seq.extend_from_slice(
                    format!(
                        "\x1b[{};{}H",
                        screen_row.saturating_add(1),
                        run_start.saturating_add(1)
                    )
                    .as_bytes(),
                );
                push_bg(&mut seq, bg);
                seq.extend_from_slice(spaces.as_bytes());
            }
        }
        seq.extend_from_slice(b"\x1b8");
        parser.process(&seq);
    }

    /// Next synthetic id for a protocol-less image (iTerm2). The high bit keeps
    /// it clear of kitty's random ids in practice.
    fn fresh_direct_id(&mut self) -> u32 {
        self.next_direct = self.next_direct.wrapping_add(1);
        0x8000_0000 | (self.next_direct & 0x7fff_ffff)
    }

    /// Store an image whose pixels still have to be decoded. It can be placed
    /// at once (the size is known) and is drawn when the pixels arrive. Returns
    /// `false` if decoding inline failed, leaving nothing stored.
    fn insert_encoded(&mut self, id: u32, width: u32, height: u32, decode: DecodeFn) -> bool {
        if self.decoder.is_none() {
            self.decoder = self.waker.clone().and_then(Decoder::spawn);
        }
        let Some(decoder) = &self.decoder else {
            let Some(rgba) = decode() else {
                return false;
            };
            self.insert_image(id, width, height, rgba);
            return true;
        };
        let jobs = decoder.jobs.clone();
        self.insert_image(id, width, height, Vec::new());
        let live = Arc::new(());
        let job = Job {
            id,
            generation: self.generation,
            live: Arc::downgrade(&live),
            decode,
        };
        self.decoding.insert(id, live);
        if jobs.send(job).is_err() {
            log::warn!("image decoder is gone, image {id} dropped");
            self.remove_image(id);
            return false;
        }
        true
    }

    /// Insert or replace an image, evicting the oldest beyond the limits.
    fn insert_image(&mut self, id: u32, width: u32, height: u32, rgba: Vec<u8>) {
        self.generation = self.generation.wrapping_add(1);
        self.remove_image(id);
        self.order.push(id);
        self.images.insert(
            id,
            Image {
                width,
                height,
                rgba: Arc::new(rgba),
                generation: self.generation,
            },
        );
        while self.order.len() > MAX_IMAGES {
            let old = self.order.remove(0);
            self.remove_image(old);
        }
        self.evict_to_budget();
    }

    /// Drop the oldest images until the store fits its byte budget. The newest
    /// image always survives, so one large image is still displayable.
    fn evict_to_budget(&mut self) {
        let mut total: usize = self.images.values().map(|i| i.rgba.len()).sum();
        while total > MAX_STORE_BYTES && self.order.len() > 1 {
            let old = self.order.remove(0);
            total = total.saturating_sub(self.images.get(&old).map_or(0, |i| i.rgba.len()));
            self.remove_image(old);
        }
    }

    /// Decode and store the payload described by `control`. Returns whether an
    /// image was stored (so `a=T` only places what exists).
    fn store(&mut self, control: &Control, data: &str) -> bool {
        let Some(id) = control.id else { return false };
        // `o=z` is never accepted (the query replies EINVAL), but if a client
        // sends it anyway there is no inflater here: skip rather than store
        // garbage.
        if control.compression {
            return false;
        }
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return false;
        };
        // Raw pixel formats are a plain copy; only PNG is worth a thread.
        if control.format == Some(100) {
            let Some((width, height)) = probe_dimensions(&raw) else {
                return false;
            };
            let decode = move || decode_bounded(&raw).map(image::RgbaImage::into_raw);
            if !self.insert_encoded(id, width, height, Box::new(decode)) {
                return false;
            }
        } else {
            let Some((width, height, rgba)) = decode(&raw, control) else {
                return false;
            };
            self.insert_image(id, width, height, rgba);
        }
        self.color.insert(low24(id), id);
        let Some(&Image { width, height, .. }) = self.images.get(&id) else {
            return false;
        };
        log::info!(
            "kitty: image {id} {width}x{height} (f{}) stored ({} retained)",
            control.format.unwrap_or(32),
            self.images.len()
        );
        true
    }

    /// Forget one image and its colour alias.
    fn remove_image(&mut self, id: u32) {
        self.images.remove(&id);
        self.color.remove(&low24(id));
        self.order.retain(|&x| x != id);
        self.full_cells.borrow_mut().retain(|(image, _), _| *image != id);
        self.virtual_crop.remove(&id);
        self.decoding.remove(&id);
    }

    /// Record a direct placement at `cursor`, returning its cell size so the
    /// cursor policy can advance past it.
    fn add_placement(&mut self, control: &Control, cursor: (u16, u16)) -> Option<(u16, u16)> {
        let id = control.id?;
        let img = self.images.get(&id)?;
        let (cols, rows) = placement_cells(
            control.cols.unwrap_or(0),
            control.rows.unwrap_or(0),
            img.width,
            img.height,
            self.cell_px(),
        );
        let placement_id = control.placement_id.unwrap_or(0);
        let (row, col) = cursor;
        let crop = crop_tuple(control);
        let z = control.z_index.unwrap_or(0);
        // Same (image, placement id) replaces its previous placement; distinct
        // placement ids let one image appear in several places at once.
        self.placements
            .retain(|p| !(p.image_id == id && p.placement_id == placement_id));
        self.placements.push(Placement {
            image_id: id,
            placement_id,
            col,
            row,
            cols: control.cols.unwrap_or(0),
            rows: control.rows.unwrap_or(0),
            crop,
            z,
            alt: self.alt_screen,
            marker: None,
        });
        // Bound placements too (a runaway app could otherwise grow this).
        if self.placements.len() > MAX_IMAGES {
            self.placements.remove(0);
        }
        Some((cols, rows))
    }

    // §7 Screen scan + geometry helpers.

    /// Images to draw for `screen`, anchored to the pane's `inner` cell
    /// rectangle. `cell_px` sizes images placed directly (no `c`/`r` given).
    pub fn graphics(
        &self,
        screen: &vt100::Screen,
        pane_id: usize,
        inner: (u16, u16, u16, u16),
        cell_px: (u32, u32),
    ) -> Vec<PaneGraphic> {
        let mut out: Vec<(i32, PaneGraphic)> = Vec::new();
        self.placeholders(screen, pane_id, inner, &mut out);
        self.direct(screen, pane_id, inner, cell_px, &mut out);
        out.sort_by_key(|(z, _)| *z);
        out.into_iter().map(|(_, g)| g).collect()
    }

    /// GPU cell size in pixels, pushed by the pane whenever it changes.
    pub fn set_cell_px(&mut self, width: u32, height: u32) {
        if width > 0 && height > 0 && self.cell_px != (width, height) {
            self.cell_px = (width, height);
            self.full_cells.get_mut().clear();
        }
    }

    fn cell_px(&self) -> (u32, u32) {
        if self.cell_px.0 > 0 && self.cell_px.1 > 0 {
            self.cell_px
        } else {
            (10, 20)
        }
    }

    /// Forget direct placements: their absolute cells no longer match after a
    /// pane resize, so keeping them would leave stale art over the new layout.
    /// The program redraws whatever it still wants.
    pub fn clear_placements(&mut self) {
        self.placements.clear();
        self.full_cells.get_mut().clear();
    }

    /// Group placeholder cells by the image id encoded in their foreground
    /// colour. Text can overwrite individual cells (a modal popup over album
    /// art), so emit one run per contiguous visible rectangle instead of one
    /// bounding box that would cover the text again.
    fn placeholders(
        &self,
        screen: &vt100::Screen,
        pane_id: usize,
        inner: (u16, u16, u16, u16),
        out: &mut Vec<(i32, PaneGraphic)>,
    ) {
        let (rows, cols) = screen.size();
        // colour -> placeholder cells, in row-major screen order.
        let mut cells: HashMap<u32, Vec<(u16, u16)>> = HashMap::new();
        for row in 0..rows {
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if !cell.contents().starts_with(PLACEHOLDER) {
                    continue;
                }
                let vt100::Color::Rgb(r, g, b) = cell.fgcolor() else {
                    continue;
                };
                let key = (r as u32) << 16 | (g as u32) << 8 | b as u32;
                cells.entry(key).or_default().push((row, col));
            }
        }
        for (color, cells) in cells {
            let Some(&id) = self.color.get(&color) else {
                continue;
            };
            let Some(img) = self.images.get(&id).filter(|i| !i.rgba.is_empty()) else {
                continue;
            };
            let Some(observed) = cell_bounds(&cells) else {
                continue;
            };
            // Text can hide part of the grid (a modal popup over album art).
            // Keep the last fully visible rectangle so the visible runs still
            // sample the right part of the image instead of stretching it.
            let cache_key = (id, img.generation);
            let full = {
                let mut cache = self.full_cells.borrow_mut();
                match cache.get(&cache_key).copied() {
                    Some(known) if contains_rect(known, observed) => known,
                    _ => {
                        cache.insert(cache_key, observed);
                        observed
                    }
                }
            };
            let (minx, miny, maxx, maxy) = full;
            let full_w = f32::from(maxx.saturating_sub(minx).saturating_add(1));
            let full_h = f32::from(maxy.saturating_sub(miny).saturating_add(1));
            let crop = self.virtual_crop.get(&id).copied().unwrap_or([0, 0, 0, 0]);
            let crop_uv = crop_uv(img.width, img.height, crop);
            let has_crop = crop[0] != 0 || crop[1] != 0 || crop[2] != 0 || crop[3] != 0;
            for (placement, (x, y, w, h)) in placeholder_rects(&cells).into_iter().enumerate() {
                let fx0 = f32::from(x.saturating_sub(minx)) / full_w;
                let fy0 = f32::from(y.saturating_sub(miny)) / full_h;
                let fx1 = f32::from(x.saturating_add(w).saturating_sub(minx)) / full_w;
                let fy1 = f32::from(y.saturating_add(h).saturating_sub(miny)) / full_h;
                let uv = if has_crop {
                    [
                        crop_uv[0] + fx0 * (crop_uv[2] - crop_uv[0]),
                        crop_uv[1] + fy0 * (crop_uv[3] - crop_uv[1]),
                        crop_uv[0] + fx1 * (crop_uv[2] - crop_uv[0]),
                        crop_uv[1] + fy1 * (crop_uv[3] - crop_uv[1]),
                    ]
                } else {
                    [fx0, fy0, fx1, fy1]
                };
                out.push((
                    0,
                    PaneGraphic {
                        key: graphic_key(pane_id, id, img.generation),
                        placement: u32::try_from(placement).unwrap_or(u32::MAX),
                        image_id: id,
                        cells: (
                            inner.0.saturating_add(x),
                            inner.1.saturating_add(y),
                            w,
                            h,
                        ),
                        uv,
                        image: img.rgba.clone(),
                        width: img.width,
                        height: img.height,
                    },
                ));
            }
        }
    }

    /// Emit direct placements anchored at their captured cursor cell, clipped
    /// to the pane so an image can never spill over a neighbouring pane.
    fn direct(
        &self,
        screen: &vt100::Screen,
        pane_id: usize,
        inner: (u16, u16, u16, u16),
        cell_px: (u32, u32),
        out: &mut Vec<(i32, PaneGraphic)>,
    ) {
        let alt = screen.alternate_screen();
        let (screen_rows, screen_cols) = screen.size();
        for p in self.placements.iter().filter(|p| p.alt == alt) {
            if p.col >= screen_cols || p.row >= screen_rows {
                continue;
            }
            let Some(img) = self.images.get(&p.image_id).filter(|i| !i.rgba.is_empty()) else {
                continue;
            };
            let (cols, rows) = placement_cells(p.cols, p.rows, img.width, img.height, cell_px);
            let cols = cols.min(screen_cols - p.col).max(1);
            let rows = rows.min(screen_rows - p.row).max(1);
            if let Some(marker) = p.marker
                && !marker_intact(screen, p.col, p.row, cols, rows, marker)
            {
                continue;
            }
            out.push((
                p.z,
                PaneGraphic {
                    key: graphic_key(pane_id, p.image_id, img.generation),
                    placement: p.placement_id,
                    image_id: p.image_id,
                    cells: (
                        inner.0.saturating_add(p.col),
                        inner.1.saturating_add(p.row),
                        cols,
                        rows,
                    ),
                    uv: crop_uv(img.width, img.height, p.crop),
                    image: img.rgba.clone(),
                    width: img.width,
                    height: img.height,
                },
            ));
        }
    }

    /// Number of images retained (tests).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.images.len()
    }
}

// §7 Pure helpers.

/// Parse a comma-separated `key=value,…` control string.
pub(crate) fn parse_control(s: &str) -> Control {
    let mut c = Control::default();
    for kv in s.split(',') {
        let Some((k, v)) = kv.split_once('=') else {
            continue;
        };
        match k {
            "a" => c.action = v.chars().next(),
            "f" => c.format = v.parse().ok(),
            "s" => c.width = v.parse().ok(),
            "v" => c.height = v.parse().ok(),
            "i" | "I" => c.id = v.parse().ok(),
            "c" => c.cols = v.parse().ok(),
            "r" => c.rows = v.parse().ok(),
            "m" => {
                c.more = v == "1";
                c.more_set = true;
            }
            "U" => {
                c.virtual_placement = v == "1";
                c.virtual_placement_set = true;
            }
            "o" => {
                c.compression = v == "z";
                c.compression_set = true;
            }
            "d" => c.delete = v.chars().next(),
            "x" => c.crop_x = v.parse().ok(),
            "y" => c.crop_y = v.parse().ok(),
            "w" => c.crop_w = v.parse().ok(),
            "h" => c.crop_h = v.parse().ok(),
            "p" => c.placement_id = v.parse().ok(),
            "z" => c.z_index = v.parse().ok(),
            "C" => c.cursor_policy = v.chars().next(),
            "q" => c.quiet = v.parse().ok(),
            _ => {}
        }
    }
    c
}

/// Decode an image payload to tightly packed RGBA. Supports the raw formats
/// kitty apps actually send (`f=24` RGB, `f=32` RGBA) plus PNG (`f=100`).
pub(crate) fn decode(raw: &[u8], control: &Control) -> Option<(u32, u32, Vec<u8>)> {
    match control.format.unwrap_or(32) {
        24 => {
            let (w, h) = dims(control)?;
            let pixels = pixel_count(w, h)?;
            let need = pixels.checked_mul(3)?;
            if raw.len() < need {
                return None;
            }
            let mut out = Vec::with_capacity(pixels.checked_mul(4)?);
            for px in raw[..need].as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            Some((w, h, out))
        }
        32 => {
            let (w, h) = dims(control)?;
            let need = pixel_count(w, h)?.checked_mul(4)?;
            if raw.len() < need {
                return None;
            }
            Some((w, h, raw[..need].to_vec()))
        }
        100 => {
            let img = decode_bounded(raw)?;
            Some((img.width(), img.height(), img.into_raw()))
        }
        _ => None,
    }
}

/// `w * h` when both sides and the area are within the accepted limits.
/// Dimensions come straight from the PTY stream, so the product must never be
/// computed unchecked (it overflows `usize` on 32-bit and aborts a build with
/// overflow checks) and must stay uploadable as a GPU texture.
pub(crate) fn pixel_count(w: u32, h: u32) -> Option<usize> {
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return None;
    }
    let pixels = u64::from(w) * u64::from(h);
    if pixels > MAX_PIXELS {
        return None;
    }
    usize::try_from(pixels).ok()
}

/// Decode an encoded image (PNG/JPEG/GIF) with the same size limits as raw
/// transmissions. The header is checked before any pixel buffer is allocated,
/// so a tiny file declaring a huge canvas is refused instead of expanded.
pub(crate) fn decode_bounded(raw: &[u8]) -> Option<image::RgbaImage> {
    let img = bounded_reader(raw)?.decode().ok()?.to_rgba8();
    pixel_count(img.width(), img.height())?;
    Some(img)
}

/// Size from the image header alone, within the same limits.
fn probe_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    let (width, height) = bounded_reader(raw)?.into_dimensions().ok()?;
    pixel_count(width, height)?;
    Some((width, height))
}

fn bounded_reader(raw: &[u8]) -> Option<image::ImageReader<std::io::Cursor<&[u8]>>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(raw))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIM);
    limits.max_image_height = Some(MAX_DIM);
    limits.max_alloc = Some(MAX_PIXELS * 4 * 2);
    reader.limits(limits);
    Some(reader)
}

/// Source dimensions from a control string, both present and non-zero.
fn dims(control: &Control) -> Option<(u32, u32)> {
    match (control.width, control.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

/// What an escape sequence at the current position is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    /// Not a graphics sequence (ordinary byte).
    No,
    /// Kitty graphics: APC (`ESC _`).
    Apc,
    /// iTerm2 inline image: OSC `1337;File=…`.
    Osc,
    /// An `ESC ]` that might become the `1337;File=` head with more bytes.
    OscMaybe,
    /// Sixel DCS (`ESC P <params> q ... ST`).
    Dcs,
    /// An `ESC P` prefix that could still become a sixel DCS.
    DcsMaybe,
}

/// Prefix that distinguishes the iTerm2 image OSC from other OSC sequences.
const OSC_IMAGE_PREFIX: &[u8] = b"1337;File=";

/// Classify the escape sequence starting at `data[0]` (which must be `ESC`).
fn graphics_start(data: &[u8]) -> Start {
    if data.len() < 2 || data[0] != 0x1b {
        return Start::No;
    }
    match data[1] {
        b'_' => Start::Apc,
        b']' => match classify_osc(&data[2..]) {
            Some(true) => Start::Osc,
            Some(false) => Start::No,
            None => Start::OscMaybe,
        },
        b'P' => match crate::sixel::classify_rest(&data[2..]) {
            crate::sixel::Prefix::Yes => Start::Dcs,
            crate::sixel::Prefix::Maybe => Start::DcsMaybe,
            crate::sixel::Prefix::No => Start::No,
        },
        _ => Start::No,
    }
}

/// Whether the OSC body is (or could still become) the iTerm2 image sequence.
/// `None` means the bytes seen so far are a prefix of `1337;File=`.
fn classify_osc(rest: &[u8]) -> Option<bool> {
    if rest.len() >= OSC_IMAGE_PREFIX.len() {
        Some(&rest[..OSC_IMAGE_PREFIX.len()] == OSC_IMAGE_PREFIX)
    } else if OSC_IMAGE_PREFIX.starts_with(rest) {
        None
    } else {
        Some(false)
    }
}

/// An iTerm2 width/height argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DimSpec {
    /// `auto` (or an absent/unsupported value): use the image's own size.
    Auto,
    /// Bare `N`: character cells.
    Cells(u32),
    /// `Npx`: pixels.
    Px(u32),
    /// `N%`: percent of the session's width/height.
    Percent(u32),
}

/// Parse an iTerm2 `width`/`height` value. Unsupported values fall back to
/// `auto` rather than rejecting the whole image.
fn parse_dim(v: &str) -> DimSpec {
    let v = v.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("auto") {
        return DimSpec::Auto;
    }
    let lower = v.to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix("px") {
        return match parse_digits_u32(num) {
            Some(px) => DimSpec::Px(px),
            None => DimSpec::Auto,
        };
    }
    if let Some(num) = lower.strip_suffix('%') {
        return match parse_digits_u32(num) {
            Some(percent) => DimSpec::Percent(percent),
            None => DimSpec::Auto,
        };
    }
    match parse_digits_u32(&lower) {
        Some(cells) => DimSpec::Cells(cells),
        None => DimSpec::Auto,
    }
}

/// Non-empty all-ASCII-digit non-negative integer.
fn parse_digits_u32(s: &str) -> Option<u32> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

/// Resolve one explicit dimension to pixels. `screen_cells` is the current
/// screen width (for `width`) or height (for `height`) in cells; `N%` is a
/// percentage of that session dimension, converted with the current cell
/// pixel size (falling back to the default cell size when unknown).
fn dim_to_px(spec: DimSpec, cell_px: u32, screen_cells: u16) -> Option<u128> {
    let cell = u128::from(cell_px.max(1));
    match spec {
        DimSpec::Auto => None,
        DimSpec::Cells(0) | DimSpec::Px(0) | DimSpec::Percent(0) => None,
        DimSpec::Cells(n) => Some(u128::from(n).saturating_mul(cell)),
        DimSpec::Px(px) => Some(u128::from(px)),
        DimSpec::Percent(percent) => {
            let total = u128::from(percent)
                .saturating_mul(u128::from(screen_cells))
                .saturating_mul(cell);
            Some(total.div_ceil(100))
        }
    }
}

/// Resolve iTerm2 `width`/`height` specs to a placement's cell rectangle.
/// Both sides explicit fill the requested cells; when only one side is
/// explicit the other is derived from the image's aspect ratio using the
/// current cell pixel size; both `auto` derive from the image's pixel size.
fn resolve_iterm_cells(
    width_spec: DimSpec,
    height_spec: DimSpec,
    img_w: u32,
    img_h: u32,
    cell_px: (u32, u32),
    screen: (u16, u16),
) -> (u16, u16) {
    let (screen_rows, screen_cols) = screen;
    let cell_w = u128::from(cell_px.0.max(1));
    let cell_h = u128::from(cell_px.1.max(1));
    let iw = u128::from(img_w.max(1));
    let ih = u128::from(img_h.max(1));
    let width_px = dim_to_px(width_spec, cell_px.0, screen_cols);
    let height_px = dim_to_px(height_spec, cell_px.1, screen_rows);
    let (cols, rows) = match (width_px, height_px) {
        (Some(w), Some(h)) => (div_ceil_u128(w, cell_w), div_ceil_u128(h, cell_h)),
        (Some(w), None) => (
            div_ceil_u128(w, cell_w),
            div_ceil_u128(w.saturating_mul(ih), iw.saturating_mul(cell_h)),
        ),
        (None, Some(h)) => (
            div_ceil_u128(h.saturating_mul(iw), ih.saturating_mul(cell_w)),
            div_ceil_u128(h, cell_h),
        ),
        (None, None) => (div_ceil_u128(iw, cell_w), div_ceil_u128(ih, cell_h)),
    };
    (clamp_u16(cols), clamp_u16(rows))
}

/// How a DCS control string ended.
enum DcsEnd {
    /// ST (`ESC \`) or C1 `0x9c`.
    St(usize, usize),
    /// CAN/SUB cancellation byte.
    Abort(usize, usize),
}

/// Locate the end of a DCS string: ST (`ESC \` / `0x9c`) or CAN/SUB abort.
fn find_dcs_end(s: &[u8]) -> Option<DcsEnd> {
    let mut j = 0usize;
    while j < s.len() {
        match s[j] {
            0x9c => return Some(DcsEnd::St(j, 1)),
            0x18 | 0x1a => return Some(DcsEnd::Abort(j, 1)),
            0x1b if s.get(j + 1) == Some(&b'\\') => return Some(DcsEnd::St(j, 2)),
            _ => j = j.saturating_add(1),
        }
    }
    None
}

/// Locate the end of an APC string, returning `(payload_len, terminator_len)`.
/// Terminators are ST (`ESC \`) or BEL.
fn find_string_end(s: &[u8]) -> Option<(usize, usize)> {
    let mut j = 0usize;
    while j < s.len() {
        match s[j] {
            0x07 => return Some((j, 1)),
            0x1b if s.get(j + 1) == Some(&b'\\') => return Some((j, 2)),
            _ => j += 1,
        }
    }
    None
}

/// Low 24 bits of an id, as carried in a placeholder's foreground colour.
fn low24(id: u32) -> u32 {
    id & 0x00ff_ffff
}

/// Stable GPU-cache key for one (pane, image, generation) triple.
fn graphic_key(pane_id: usize, image_id: u32, generation: u64) -> u64 {
    // SplitMix-style mix keeps ids from different panes from colliding.
    let mut x = (pane_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= (image_id as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= generation.wrapping_mul(0x94D0_49BB_1331_11EB);
    x
}

/// Inclusive bounding box `(minx, miny, maxx, maxy)` of placeholder cells.
fn cell_bounds(cells: &[(u16, u16)]) -> Option<Bounds> {
    let &(row, col) = cells.first()?;
    let mut bounds = (col, row, col, row);
    for &(row, col) in &cells[1..] {
        bounds.0 = bounds.0.min(col);
        bounds.1 = bounds.1.min(row);
        bounds.2 = bounds.2.max(col);
        bounds.3 = bounds.3.max(row);
    }
    Some(bounds)
}

/// Whether `inner` lies entirely inside `outer`.
fn contains_rect(outer: Bounds, inner: Bounds) -> bool {
    outer.0 <= inner.0 && outer.1 <= inner.1 && outer.2 >= inner.2 && outer.3 >= inner.3
}

/// Merge placeholder cells into the largest contiguous rectangles that are
/// still visible. Rows with the same horizontal span are merged vertically.
fn placeholder_rects(cells: &[(u16, u16)]) -> Vec<(u16, u16, u16, u16)> {
    // Group into horizontal runs per row (input is row-major).
    let mut rows: Vec<(u16, Vec<(u16, u16)>)> = Vec::new();
    for &(row, col) in cells {
        match rows.last_mut() {
            Some((last_row, runs)) if *last_row == row => match runs.last_mut() {
                Some((_, end)) if end.saturating_add(1) == col => *end = col,
                _ => runs.push((col, col)),
            },
            _ => rows.push((row, vec![(col, col)])),
        }
    }

    // span -> (start_row, end_row), carried across consecutive rows.
    let mut active: HashMap<(u16, u16), (u16, u16)> = HashMap::new();
    let mut rects = Vec::new();
    for (row, runs) in rows {
        let mut next = HashMap::new();
        for span in runs {
            let (start_row, _) = active.remove(&span).unwrap_or((row, row));
            next.insert(span, (start_row, row));
        }
        for ((start, end), (start_row, end_row)) in active.drain() {
            rects.push((
                start,
                start_row,
                end - start + 1,
                end_row - start_row + 1,
            ));
        }
        active = next;
    }
    for ((start, end), (start_row, end_row)) in active {
        rects.push((
            start,
            start_row,
            end - start + 1,
            end_row - start_row + 1,
        ));
    }
    rects.sort_by_key(|&(x, y, _, _)| (y, x));
    rects
}

/// `a / b` rounded up.
fn div_ceil_u32(a: u32, b: u32) -> u32 {
    a.div_ceil(b)
}

/// `a / b` rounded up for wide intermediates.
fn div_ceil_u128(a: u128, b: u128) -> u128 {
    if b == 0 {
        return 0;
    }
    a.div_ceil(b)
}

/// Saturating conversion of a cell count to `u16`.
fn clamp_u16(v: u128) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

/// Source crop tuple from a control string.
fn crop_tuple(control: &Control) -> [u32; 4] {
    [
        control.crop_x.unwrap_or(0),
        control.crop_y.unwrap_or(0),
        control.crop_w.unwrap_or(0),
        control.crop_h.unwrap_or(0),
    ]
}

/// Normalised source UV rectangle `[u0, v0, u1, v1]` for a pixel crop.
fn crop_uv(width: u32, height: u32, crop: [u32; 4]) -> [f32; 4] {
    if width == 0 || height == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let x = crop[0].min(width.saturating_sub(1));
    let y = crop[1].min(height.saturating_sub(1));
    let cw = if crop[2] == 0 {
        width.saturating_sub(x).max(1)
    } else {
        crop[2].min(width.saturating_sub(x)).max(1)
    };
    let ch = if crop[3] == 0 {
        height.saturating_sub(y).max(1)
    } else {
        crop[3].min(height.saturating_sub(y)).max(1)
    };
    let ratio = |v: u32, total: u32| -> f32 {
        let v16 = u16::try_from(v).unwrap_or(u16::MAX);
        let t16 = u16::try_from(total.max(1)).unwrap_or(u16::MAX);
        f32::from(v16) / f32::from(t16)
    };
    [
        ratio(x, width),
        ratio(y, height),
        ratio(x.saturating_add(cw), width).min(1.0),
        ratio(y.saturating_add(ch), height).min(1.0),
    ]
}

/// Cell rectangle of a placement: explicit `c`/`r` when both are given, one
/// derived with the image aspect ratio when only one is given, otherwise both
/// derived from the image's pixel size and the cell size.
fn placement_cells(
    cols: u16,
    rows: u16,
    width: u32,
    height: u32,
    (cell_w, cell_h): (u32, u32),
) -> (u16, u16) {
    let cw = u64::from(cell_w.max(1));
    let ch = u64::from(cell_h.max(1));
    let w = u64::from(width.max(1));
    let h = u64::from(height.max(1));
    match (cols, rows) {
        (c, r) if c > 0 && r > 0 => (c, r),
        (c, 0) if c > 0 => {
            // Preserve aspect ratio: rows = ceil(c * cell_w * h / (w * cell_h)).
            let num = u128::from(c) * u128::from(cw) * u128::from(h);
            let den = u128::from(w) * u128::from(ch);
            (c, clamp_u16(div_ceil_u128(num, den)))
        }
        (0, r) if r > 0 => {
            // Preserve aspect ratio: cols = ceil(r * cell_h * w / (h * cell_w)).
            let num = u128::from(r) * u128::from(ch) * u128::from(w);
            let den = u128::from(h) * u128::from(cw);
            (clamp_u16(div_ceil_u128(num, den)), r)
        }
        _ => (
            clamp_u16(u128::from(div_ceil_u32(width, cell_w.max(1)))),
            clamp_u16(u128::from(div_ceil_u32(height, cell_h.max(1)))),
        ),
    }
}

/// Append the SGR that selects `color` as the background.
fn push_bg(seq: &mut Vec<u8>, color: vt100::Color) {
    let sgr = match color {
        vt100::Color::Default => String::from("\x1b[49m"),
        vt100::Color::Idx(i) => format!("\x1b[48;5;{i}m"),
        vt100::Color::Rgb(r, g, b) => format!("\x1b[48;2;{r};{g};{b}m"),
    };
    seq.extend_from_slice(sgr.as_bytes());
}

/// Invisible marker colour for an iTerm2 image's cells. The leading `1` keeps
/// it clear of the truecolor values programs normally pick, and the id bytes
/// keep overlapping placements from sharing a marker.
fn marker_color(id: u32) -> [u8; 3] {
    [1, (id >> 8) as u8, id as u8]
}

/// Whether every cell the image was stamped on still carries the marker. Any
/// text, erase, or scrolling write replaces the marker, which is exactly when
/// WezTerm would drop the cell-attached image.
fn marker_intact(
    screen: &vt100::Screen,
    col: u16,
    row: u16,
    cols: u16,
    rows: u16,
    marker: [u8; 3],
) -> bool {
    let want = vt100::Color::Rgb(marker[0], marker[1], marker[2]);
    for y in row..row.saturating_add(rows) {
        for x in col..col.saturating_add(cols) {
            let Some(cell) = screen.cell(y, x) else {
                return false;
            };
            if cell.contents() != " " || cell.fgcolor() != want {
                return false;
            }
        }
    }
    true
}




