//! App/taskbar icon, rasterized from the bundled `termrs.svg`.
//!
//! The SVG is a 64x64 pixel-art grid made entirely of `<rect>` elements, so a
//! tiny parser is enough to turn it into RGBA bytes for `winit::window::Icon`
//! without pulling in an SVG renderer.

use winit::window::Icon;

const SVG: &str = include_str!("../../../../termrs.svg");

/// Build the window icon from `termrs.svg` (None if the SVG is malformed).
pub fn window_icon() -> Option<Icon> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut pixels: Vec<u8> = Vec::new();
    let mut saw_svg = false;

    for tag in SVG.split('<') {
        if tag.starts_with("svg") && !saw_svg {
            saw_svg = true;
            width = attr(tag, "width").and_then(|s| s.parse().ok()).unwrap_or(0);
            height = attr(tag, "height").and_then(|s| s.parse().ok()).unwrap_or(0);
            if width == 0 || height == 0 {
                return None;
            }
            pixels = vec![0; (width * height * 4) as usize];
        } else if tag.starts_with("rect ") {
            let x: u32 = attr(tag, "x").and_then(|s| s.parse().ok()).unwrap_or(0);
            let y: u32 = attr(tag, "y").and_then(|s| s.parse().ok()).unwrap_or(0);
            let w: u32 = attr(tag, "width").and_then(|s| s.parse().ok()).unwrap_or(0);
            let h: u32 = attr(tag, "height").and_then(|s| s.parse().ok()).unwrap_or(0);
            let Some((r, g, b)) = attr(tag, "fill").and_then(parse_hex) else {
                continue;
            };
            let opacity: f32 = attr(tag, "opacity")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1.0);
            let a = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            if width == 0 || height == 0 {
                continue;
            }
            for py in y..y.saturating_add(h).min(height) {
                for px in x..x.saturating_add(w).min(width) {
                    let i = ((py * width + px) * 4) as usize;
                    pixels[i..i + 4].copy_from_slice(&[r, g, b, a]);
                }
            }
        }
    }

    if !saw_svg {
        return None;
    }
    Icon::from_rgba(pixels, width, height).ok()
}

/// Value of a `name="value"` attribute inside an SVG tag.
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Parse `#RRGGBB` into RGB components.
fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}
