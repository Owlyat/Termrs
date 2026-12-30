//! Sixel image decoder (`DCS ESC P [P1;P2;P3] q <data> ST`).
//!
//! Decodes into tightly packed RGBA for the existing GPU image pipeline
//! (`KittyStore` placements / `image_gpu`). The decoder is pure and bounded:
//! hostile dimensions, repeats and data are rejected against the same
//! `MAX_DIM`/`MAX_PIXELS` caps as the kitty/iTerm2 decoders.

use std::collections::HashMap;

use crate::kitty::{MAX_DIM, pixel_count};

/// Sixel colour registers are bounded; extra `#n` references are ignored.
const MAX_REGS: u32 = 1024;

/// Total painted sixel columns per image (bounds hostile repaint loops).
const MAX_COLUMN_WORK: u64 = 4_000_000;

/// A decoded sixel image ready for `KittyStore`.
// The store takes its size from `dimensions`; only tests read these two.
#[cfg_attr(not(test), allow(dead_code))]
pub struct SixelImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Whether bytes following `ESC P` can be a sixel DCS (`digits/;` then `q`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prefix {
    Yes,
    Maybe,
    No,
}

/// Classify the DCS parameter prefix right after `ESC P`.
pub fn classify_rest(rest: &[u8]) -> Prefix {
    let mut saw = 0usize;
    for &b in rest {
        if b == b'q' {
            return Prefix::Yes;
        }
        if b.is_ascii_digit() || b == b';' {
            saw = saw.saturating_add(1);
            if saw > 32 {
                return Prefix::No;
            }
            continue;
        }
        return Prefix::No;
    }
    if saw <= 32 { Prefix::Maybe } else { Prefix::No }
}

/// The size [`decode`] will produce, without painting: the declared raster
/// size, else the extent of the painted columns and bands.
pub fn dimensions(body: &[u8]) -> Option<(u32, u32)> {
    let q = body.iter().position(|&b| b == b'q')?;
    let data = &body[q.saturating_add(1)..];
    let mut declared = None;
    let (mut x, mut line, mut width, mut height) = (0u32, 0u32, 0u32, 0u32);
    let mut i = 0usize;
    while let Some(&b) = data.get(i) {
        i += 1;
        let run = match b {
            b'"' => {
                let mut vals = [0u32; 4];
                for (n, slot) in vals.iter_mut().enumerate() {
                    if n > 0 {
                        if data.get(i) != Some(&b';') {
                            break;
                        }
                        i += 1;
                    }
                    *slot = parse_number(data, &mut i);
                }
                if vals[2] > 0 && vals[3] > 0 {
                    declared = Some((vals[2], vals[3]));
                }
                0
            }
            b'!' => {
                let repeat = parse_number(data, &mut i).max(1);
                i += 1;
                repeat
            }
            b'$' => {
                x = 0;
                0
            }
            b'-' => {
                x = 0;
                line = line.saturating_add(6);
                0
            }
            b'?'..=b'~' => 1,
            _ => 0,
        };
        if run > 0 {
            x = x.saturating_add(run);
            width = width.max(x);
            height = height.max(line.saturating_add(6));
        }
    }
    let (width, height) = declared.unwrap_or((width, height));
    pixel_count(width, height)?;
    Some((width, height))
}

/// Decode a complete sixel DCS body (everything between `ESC P` and `ST`).
pub fn decode(body: &[u8]) -> Option<SixelImage> {
    let q = body.iter().position(|&b| b == b'q')?;
    let params = &body[..q];
    if !params.iter().all(|b| b.is_ascii_digit() || *b == b';') {
        return None;
    }
    let mut it = params.split(|&b| b == b';');
    let _p1 = parse_slice_param(it.next());
    let p2 = parse_slice_param(it.next());
    let _p3 = parse_slice_param(it.next());
    // Ps2 = 1 is transparent background (legacy sixel default opaque).
    let transparent = p2 == 1;

    let mut canvas = Canvas::new();
    let mut colors: HashMap<u32, [u8; 3]> = HashMap::new();
    let mut current = [0u8, 0, 0];
    let mut declared: Option<(u32, u32)> = None;
    let mut work: u64 = 0;
    let mut x = 0u32;
    let mut line = 0u32;
    let data = &body[q.saturating_add(1)..];
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        match b {
            b'#' => {
                i = i.saturating_add(1);
                let n = parse_number(data, &mut i);
                let valid_reg = n < MAX_REGS;
                if data.get(i) == Some(&b';') {
                    i = i.saturating_add(1);
                    let mut vals = [0u32; 4];
                    let mut count = 0usize;
                    while i < data.len() && count < vals.len() {
                        if !data[i].is_ascii_digit() {
                            break;
                        }
                        let v = parse_number(data, &mut i);
                        if let Some(slot) = vals.get_mut(count) {
                            *slot = v;
                        }
                        count = count.saturating_add(1);
                        if data.get(i) == Some(&b';') {
                            i = i.saturating_add(1);
                        } else {
                            break;
                        }
                    }
                    // RGB (`#n;2;r;g;b`); HLS (`#n;1;h;l;s`) is consumed but
                    // ignored (legacy encoders; RGB is the common path).
                    if count >= 4 && valid_reg {
                        let rgb = match vals[0] {
                            2 => [
                                percent_u8(vals[1]),
                                percent_u8(vals[2]),
                                percent_u8(vals[3]),
                            ],
                            1 => hls_to_rgb(vals[1], vals[2], vals[3]),
                            _ => [0, 0, 0],
                        };
                        colors.insert(n, rgb);
                    }
                }
                if valid_reg {
                    current = colors.get(&n).copied().unwrap_or([0, 0, 0]);
                }
            }
            b'"' => {
                i = i.saturating_add(1);
                // Pan;Pad;Ph;Pv — only Ph/Pv matter (canvas size hint).
                let mut vals = [0u32; 4];
                let mut count = 0usize;
                while i < data.len() && count < vals.len() {
                    if !data[i].is_ascii_digit() {
                        break;
                    }
                    let v = parse_number(data, &mut i);
                    if let Some(slot) = vals.get_mut(count) {
                        *slot = v;
                    }
                    count = count.saturating_add(1);
                    if data.get(i) == Some(&b';') {
                        i = i.saturating_add(1);
                    } else {
                        break;
                    }
                }
                if count >= 4 {
                    let w = vals[2];
                    let h = vals[3];
                    if w > 0 && h > 0 {
                        if w > MAX_DIM || h > MAX_DIM {
                            return None;
                        }
                        // Validate declared raster size against the pixel cap
                        // without allocating from untrusted headers.
                        pixel_count(w, h)?;
                        declared = Some((w, h));
                    }
                }
            }
            b'!' => {
                i = i.saturating_add(1);
                let repeat = parse_number(data, &mut i).max(1);
                let ch = *data.get(i)?;
                i = i.saturating_add(1);
                if !(b'?'..=b'~').contains(&ch) {
                    return None;
                }
                add_work(&mut work, repeat)?;
                x = paint_run(
                    &mut canvas, ch, repeat, x, line, current, &colors, transparent,
                )?;
            }
            b'$' => {
                x = 0;
                i = i.saturating_add(1);
            }
            b'-' => {
                line = line.checked_add(6)?;
                if line >= MAX_DIM {
                    return None;
                }
                x = 0;
                i = i.saturating_add(1);
            }
            b'?'..=b'~' => {
                add_work(&mut work, 1)?;
                x = paint_run(
                    &mut canvas, b, 1, x, line, current, &colors, transparent,
                )?;
                i = i.saturating_add(1);
            }
            _ => {
                i = i.saturating_add(1);
            }
        }
    }
    let bg = if transparent {
        [0, 0, 0, 0]
    } else {
        let rgb = colors.get(&0).copied().unwrap_or([0, 0, 0]);
        [rgb[0], rgb[1], rgb[2], 255]
    };
    canvas.into_image(declared, bg)
}

fn add_work(work: &mut u64, columns: u32) -> Option<()> {
    let next = work.saturating_add(u64::from(columns));
    if next > MAX_COLUMN_WORK {
        return None;
    }
    *work = next;
    Some(())
}

/// A sparse, row-vector RGBA canvas bounded by MAX_DIM/MAX_PIXELS.
struct Canvas {
    rows: Vec<Vec<[u8; 4]>>,
    width: u32,
}

const EMPTY_PX: [u8; 4] = [0, 0, 0, 0];

impl Canvas {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            width: 0,
        }
    }

    fn ensure(&mut self, w: u32, h: u32) -> Option<()> {
        if w > MAX_DIM || h > MAX_DIM {
            return None;
        }
        let h_usize = usize::try_from(h).ok()?;
        let old_h = self.rows.len();
        let actual_h = old_h.max(h_usize);
        let actual_w = self.width.max(w);
        let actual_h_u32 = u32::try_from(actual_h).ok()?;
        if actual_w > 0 && actual_h_u32 > 0 {
            pixel_count(actual_w, actual_h_u32)?;
        }
        if actual_w > self.width {
            let target_w = usize::try_from(actual_w).ok()?;
            for row in &mut self.rows {
                if row.len() < target_w {
                    row.resize(target_w, EMPTY_PX);
                }
            }
            self.width = actual_w;
        }
        let target_w = usize::try_from(self.width).ok()?;
        while self.rows.len() < h_usize {
            self.rows.push(vec![EMPTY_PX; target_w]);
        }
        Some(())
    }

    fn set(&mut self, x: u32, y: u32, px: [u8; 4]) -> Option<()> {
        let xi = usize::try_from(x).ok()?;
        let yi = usize::try_from(y).ok()?;
        let row = self.rows.get_mut(yi)?;
        let slot = row.get_mut(xi)?;
        *slot = px;
        Some(())
    }

    fn into_image(self, declared: Option<(u32, u32)>, bg: [u8; 4]) -> Option<SixelImage> {
        let (width, height) = match declared {
            Some((w, h)) => (w, h),
            None => (
                self.width,
                u32::try_from(self.rows.len()).ok()?,
            ),
        };
        if width == 0 || height == 0 {
            return None;
        }
        let pixels = pixel_count(width, height)?;
        let bytes = pixels.checked_mul(4)?;
        let row_w = usize::try_from(width).ok()?;
        let img_h = usize::try_from(height).ok()?;
        let mut rgba = Vec::with_capacity(bytes);
        for y in 0..img_h {
            let row = self.rows.get(y);
            for x in 0..row_w {
                let px = row
                    .and_then(|r| r.get(x))
                    .copied()
                    .unwrap_or(EMPTY_PX);
                let out = if px[3] == 0 { bg } else { px };
                rgba.extend_from_slice(&out);
            }
        }
        if rgba.len() != bytes {
            return None;
        }
        Some(SixelImage {
            width,
            height,
            rgba,
        })
    }
}

/// Paint one sixel data character `repeat` times at `(x, line)`.
#[allow(clippy::too_many_arguments)]
fn paint_run(
    canvas: &mut Canvas,
    ch: u8,
    repeat: u32,
    x: u32,
    line: u32,
    fg: [u8; 3],
    colors: &HashMap<u32, [u8; 3]>,
    transparent: bool,
) -> Option<u32> {
    let bits = ch.checked_sub(b'?')?;
    if bits > 63 {
        return None;
    }
    if repeat == 0 {
        return Some(x);
    }
    let remaining = MAX_DIM.saturating_sub(x);
    if repeat > remaining {
        return None;
    }
    let end_x = x.checked_add(repeat)?;
    let end_y = line.checked_add(6)?;
    canvas.ensure(end_x, end_y)?;
    let bg_rgb = colors.get(&0).copied().unwrap_or([0, 0, 0]);
    let fg_px = [fg[0], fg[1], fg[2], 255];
    let bg_px = [bg_rgb[0], bg_rgb[1], bg_rgb[2], 255];
    for dx in 0..repeat {
        let px_x = x.checked_add(dx)?;
        for bit in 0..6u8 {
            let on = (bits & (1u8 << bit)) != 0;
            if !on && transparent {
                continue;
            }
            let px = if on { fg_px } else { bg_px };
            let px_y = line.checked_add(u32::from(bit))?;
            canvas.set(px_x, px_y, px)?;
        }
    }
    Some(end_x)
}

fn parse_slice_param(raw: Option<&[u8]>) -> u32 {
    let Some(bytes) = raw else {
        return 0;
    };
    let mut v = 0u32;
    for &b in bytes {
        if let Some(d) = digit(b) {
            v = v.saturating_mul(10).saturating_add(d);
        } else {
            break;
        }
    }
    v
}

fn parse_number(data: &[u8], i: &mut usize) -> u32 {
    let mut v = 0u32;
    while let Some(&b) = data.get(*i) {
        let Some(d) = digit(b) else {
            break;
        };
        v = v.saturating_mul(10).saturating_add(d);
        *i = (*i).saturating_add(1);
    }
    v
}

fn digit(b: u8) -> Option<u32> {
    if b.is_ascii_digit() {
        Some(u32::from(b.checked_sub(b'0')?))
    } else {
        None
    }
}

fn percent_u8(v: u32) -> u8 {
    let pct = v.min(100).saturating_mul(255) / 100;
    u8::try_from(pct).unwrap_or(0)
}

/// Legacy sixel HLS (`h` degrees 0..=360, `l`/`s` percent) to RGB.
fn hls_to_rgb(h: u32, l: u32, s: u32) -> [u8; 3] {
    let l = l.min(100).saturating_mul(255) / 100;
    let s = s.min(100).saturating_mul(255) / 100;
    if s == 0 {
        let v = u8::try_from(l).unwrap_or(0);
        return [v, v, v];
    }
    let q = if l < 128 {
        l.saturating_mul(255 + s) / 255
    } else {
        l.saturating_add(s).saturating_sub(l.saturating_mul(s) / 255)
    };
    let p = 2u32.saturating_mul(l).saturating_sub(q);
    let hue = |offset: u32| -> u32 {
        let t = (h.min(360).saturating_mul(255) / 360 + offset) % 255;
        let v = if t < 42 {
            p.saturating_add((q.saturating_sub(p)).saturating_mul(t) / 42)
        } else if t < 128 {
            q
        } else if t < 170 {
            p.saturating_add((q.saturating_sub(p)).saturating_mul(170 - t) / 42)
        } else {
            p
        };
        u32::from(u8::try_from(v.min(255)).unwrap_or(0))
    };
    let r = u8::try_from(hue(85)).unwrap_or(0);
    let g = u8::try_from(hue(0)).unwrap_or(0);
    let b = u8::try_from(hue(170)).unwrap_or(0);
    [r, g, b]
}
