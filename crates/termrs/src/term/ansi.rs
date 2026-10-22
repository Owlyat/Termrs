//! Plain-text extraction from terminal byte streams.
//!
//! Used for yanking: strips ECMA-48 escape sequences (CSI/OSC/charset/single)
//! and normalizes line endings, so copied text contains no control garbage.
//! It also records OSC 133 prompt markers, which shell integration emits,
//! so callers can find where a command's output starts and ends.

// File order (§7-module-map §3): §4 `strip_ansi_markers`/`extract_osc7_dirs`
// entries → §7 escape-scanner helpers.

/// Strip escape sequences from terminal output; `\r\n` and lone `\r`
/// become `\n`, other control characters are dropped.
pub fn strip_ansi_markers(input: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(input.len());
    let mut markers = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if skip_escape(&mut chars) {
                    markers.push(out.len());
                }
            }
            '\r' => {
                // Fold CRLF (and lone CR) into a single newline.
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    (out, markers)
}

/// All `file://` directory URIs reported via OSC 7 in `input`
/// (`ESC ] 7 ; file://host/path ST`, BEL- or `ESC \` terminated).
/// Percent-decoding is applied and a leading `/` is stripped from
/// Windows paths (`/C:/foo` -> `C:/foo`). Malformed entries are skipped;
/// callers decide whether the path must exist.
pub fn extract_osc7_dirs(input: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        // Look for `ESC ] 7 ;`.
        if bytes[i] == 0x1b && bytes[i + 1] == b']' && bytes[i + 2] == b'7' && bytes[i + 3] == b';'
        {
            let start = i + 4;
            // Payload ends at BEL or `ESC \` (ST).
            let mut end = None;
            let mut j = start;
            while j < bytes.len() {
                if bytes[j] == 0x07 {
                    end = Some((j, j + 1));
                    break;
                }
                if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                    end = Some((j, j + 2));
                    break;
                }
                j += 1;
            }
            match end {
                Some((stop, next)) => {
                    if let Ok(payload) = std::str::from_utf8(&bytes[start..stop])
                        && let Some(p) = osc7_uri_to_path(payload.trim()) {
                            out.push(p);
                        }
                    i = next;
                }
                // Unterminated (split across reads): stop, the caller
                // retries with a tail prepended on the next chunk.
                None => break,
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Turn an OSC 7 payload (`file://host/path`, percent-encoded) into a path.
/// Remote hosts are kept as-is (callers filter with `is_dir`); a lone path
/// without the `file://` scheme is accepted too for lenient emitters.
fn osc7_uri_to_path(payload: &str) -> Option<std::path::PathBuf> {
    let rest = payload.strip_prefix("file://").unwrap_or(payload);
    // Split `host/path`: the first `/` ends the host part.
    let path = {
        let i = rest.find('/')?;
        &rest[i..]
    };
    let decoded = percent_decode(path);
    if decoded.is_empty() {
        return None;
    }
    // Windows drive URIs arrive as `/C:/...`; drop that leading slash.
    let bytes = decoded.as_bytes();
    let fixed = if decoded.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        decoded[1..].to_string()
    } else {
        decoded
    };
    Some(std::path::PathBuf::from(fixed))
}

/// Decode `%XX` sequences; lone/invalid `%` is kept literally.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Consume one escape sequence starting after `ESC`. Returns true when the
/// sequence was a prompt-start marker (OSC `133;A`).
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars>) -> bool {
    match chars.peek() {
        // CSI: ESC [ params intermediates final.
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if matches!(c, '@'..='~') {
                    break;
                }
            }
            false
        }
        // OSC: ESC ] payload terminated by BEL or ESC \.
        Some(']') => {
            chars.next();
            // Only the prompt marker (OSC 133;A) is classified, so cap the
            // captured payload: image OSCs (iTerm2 `1337;File=`) can carry a
            // megabyte of base64 that must not be copied into a String here.
            const KEEP: usize = 16;
            let mut payload = String::new();
            loop {
                match chars.next() {
                    None => break,
                    Some('\x07') => break,
                    Some('\x1b') => {
                        // ST is ESC \; swallow the trailing backslash.
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                    Some(c) if payload.len() < KEEP => payload.push(c),
                    Some(_) => {}
                }
            }
            payload == "133;A"
        }
        // String controls: APC (ESC _), DCS (ESC P), SOS (ESC X), PM (ESC ^).
        // Their payloads (e.g. kitty graphics image data) run until BEL or ST
        // and must be swallowed whole, or the raw payload would leak into the
        // yank buffer as text.
        Some('_') | Some('P') | Some('X') | Some('^') => {
            chars.next();
            loop {
                match chars.next() {
                    None => break,
                    Some('\x07') => break,
                    Some('\x1b') => {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                    Some(_) => {}
                }
            }
            false
        }
        // Charset / misc 3-byte sequences: ESC ( X, ESC ) X, ESC # X.
        Some('(') | Some(')') | Some('#') => {
            chars.next();
            chars.next();
            false
        }
        // Any other single character after ESC.
        Some(_) => {
            chars.next();
            false
        }
        None => false,
    }
}

#[cfg(test)]
#[path = "../test/ansi_tests.rs"]
mod tests;
