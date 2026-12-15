//! Placeholder substitution for template args.
//!
//! Batch style: `%1%`..`%N%`, `%*%` / `%!%` (all words), `%lineN%` / `%line_N%`
//! (case-insensitive), `%%` = literal `%`.
//!
//! Unix style: `$1`..`$N`, `${N}`, `$@` / `$*` / `$!` / `${@}` / `${*}` / `${!}`
//! (all words), `$lineN` / `${lineN}` (+ `_` + upper variants,
//! case-insensitive), `$$` = literal `$`.
//!
//! Unknown `%NAME%` / `$NAME` are rewritten to the host shell's syntax so
//! the same template works on both platforms:
//!
//! * Windows: `$HOME` / `${HOME}` -> `%USERPROFILE%`, `$PATH` -> `%PATH%`
//! * Unix: `%USERPROFILE%` -> `$HOME`, `%PATH%` -> `$PATH`
//!
//! Common cross-platform names are aliased (HOME/USERPROFILE,
//! USER/USERNAME, TMPDIR/TEMP, PWD/CD, ...). Names already written in the
//! host syntax stay untouched for the child shell to expand.

use crate::parse::Parsed;

/// Substitute placeholders in one template arg (no transform stdin).
#[allow(dead_code)]
pub fn substitute_arg(template: &str, data: &Parsed) -> String {
    substitute_arg_with_stdin(template, data, &[])
}

/// Substitute placeholders in one template arg, running per-occurrence
/// `$N=(cmd)` / `%N%=(cmd)` transforms with `stdin` as their stdin.
///
/// Only the occurrence carrying `=(...)` is replaced by the command
/// output; other occurrences of the same placeholder resolve normally.
/// Inside `cmd`, bare or double-quoted piper placeholders are expanded
/// from the same piped input (so `$1=(kalk $1*5)` computes from word 1),
/// while single-quoted spans stay verbatim for the child shell
/// (so `awk '{print $2}'` keeps its `$2`). One level only: the expanded
/// command is passed to the shell as-is, never re-scanned for transforms.
pub fn substitute_arg_with_stdin(template: &str, data: &Parsed, stdin: &[u8]) -> String {
    let all = data.words.join(" ");
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c == '%' {
            if let Some(repl) = eat_batch(template, i, data, &all) {
                let next = repl.1;
                // `%%` escape never carries a transform.
                if template[i..next] != *"%%"
                    && let Some((cmd, after)) = try_transform_suffix(template, next)
                {
                    let cmd = expand_inner(&cmd, data);
                    out.push_str(&crate::run::run_transform(&cmd, stdin));
                    i = after;
                    continue;
                }
                out.push_str(&repl.0);
                i = next;
                continue;
            }
            if let Some((repl, next)) = translate_batch(template, i) {
                out.push_str(&repl);
                i = next;
                continue;
            }
            out.push('%');
            i += 1;
        } else if c == '$' {
            if let Some(repl) = eat_unix(template, i, data, &all) {
                let next = repl.1;
                // `$$` escape never carries a transform.
                if template[i..next] != *"$$"
                    && let Some((cmd, after)) = try_transform_suffix(template, next)
                {
                    let cmd = expand_inner(&cmd, data);
                    out.push_str(&crate::run::run_transform(&cmd, stdin));
                    i = after;
                    continue;
                }
                out.push_str(&repl.0);
                i = next;
                continue;
            }
            if let Some((repl, next)) = translate_unix(template, i) {
                out.push_str(&repl);
                i = next;
                continue;
            }
            // eat_unix returns None only for lone/unknown `$`:
            // emit `$` + (unknown name kept by caller push below).
            // Re-scan: copy `$` literally and advance 1; name chars
            // get copied on following iterations.
            out.push('$');
            i += 1;
        } else {
            // Copy full UTF-8 char.
            let ch_len = template[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            out.push_str(&template[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

/// Substitute placeholders in every template arg.
#[allow(dead_code)]
pub fn substitute_args(template: &[String], data: &Parsed) -> Vec<String> {
    substitute_args_with_stdin(template, data, &[])
}

/// Same as [`substitute_args`] but per-occurrence `=(...)` transforms
/// receive `stdin` as their stdin.
pub fn substitute_args_with_stdin(
    template: &[String],
    data: &Parsed,
    stdin: &[u8],
) -> Vec<String> {
    template
        .iter()
        .map(|a| substitute_arg_with_stdin(a, data, stdin))
        .collect()
}

/// If `s[next..]` starts with `=(`, find the matching `)` (quote- and
/// depth-aware) and return (inner command, offset after `)`).
pub(crate) fn try_transform_suffix(s: &str, next: usize) -> Option<(String, usize)> {
    // Compare bytes: `s[next..next + 2]` panics when `next + 2` lands inside a
    // multi-byte character (`'$1日本'`).
    if !s.as_bytes().get(next..)?.starts_with(b"=(") {
        return None;
    }
    extract_paren(s, next + 1)
}

/// Extract `( ... )` starting at byte offset `open` (which must be `(`).
/// Parens inside single/double quotes are ignored, `(` increments depth.
/// Returns (inner text without outer parens, offset just after `)`).
pub(crate) fn extract_paren(s: &str, open: usize) -> Option<(String, usize)> {
    debug_assert_eq!(&s[open..open + 1], "(");
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut j = open;
    while j < b.len() {
        let ch = b[j];
        if escaped {
            escaped = false;
            j += 1;
            continue;
        }
        if in_single {
            if ch == b'\'' {
                in_single = false;
            }
            j += 1;
            continue;
        }
        if in_double {
            if ch == b'"' {
                in_double = false;
            } else if ch == b'\\' {
                escaped = true;
            }
            j += 1;
            continue;
        }
        match ch {
            b'\\' => {
                escaped = true;
                j += 1;
            }
            b'\'' => {
                in_single = true;
                j += 1;
            }
            b'"' => {
                in_double = true;
                j += 1;
            }
            b'(' => {
                depth += 1;
                j += 1;
            }
            b')' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return Some((s[open + 1..j - 1].to_string(), j));
                }
            }
            _ => j += 1,
        }
    }
    None
}

/// Expand piper placeholders inside a transform's inner command.
///
/// Single-quoted spans stay verbatim (so `awk '{print $2}'` keeps its
/// `$2` for the child shell); bare or double-quoted `$n` / `%n%` /
/// `$*` / ... resolve from `data` like in the outer template. Unknown
/// `%NAME%` / `$NAME` pass through for the child shell. One level only:
/// the result is never re-scanned for further `=(...)` transforms.
pub(crate) fn expand_inner(cmd: &str, data: &Parsed) -> String {
    let all = data.words.join(" ");
    let b = cmd.as_bytes();
    let mut out = String::with_capacity(cmd.len());
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < b.len() {
        let c = b[i];
        // Non-ASCII bytes are never special: copy the whole UTF-8 char.
        if c >= 0x80 {
            let ch_len = cmd[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            out.push_str(&cmd[i..i + ch_len]);
            i += ch_len;
            continue;
        }
        if in_single {
            out.push(c as char);
            if c == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' => {
                // A `'` inside double quotes is literal, otherwise it
                // opens a verbatim span.
                if !in_double {
                    in_single = true;
                }
                out.push('\'');
                i += 1;
            }
            b'"' => {
                in_double = !in_double;
                out.push('"');
                i += 1;
            }
            b'\\' => {
                // Escape: keep backslash + next char literally (mirrors
                // `extract_paren`), so `\$1` survives for the child shell.
                out.push('\\');
                if i + 1 < b.len() {
                    let n = b[i + 1];
                    if n >= 0x80 {
                        let ch_len =
                            cmd[i + 1..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                        out.push_str(&cmd[i + 1..i + 1 + ch_len]);
                        i += 1 + ch_len;
                    } else {
                        out.push(n as char);
                        i += 2;
                    }
                } else {
                    i += 1;
                }
            }
            b'$' => {
                if let Some((repl, next)) = eat_unix(cmd, i, data, &all) {
                    out.push_str(&repl);
                    i = next;
                } else if let Some((repl, next)) = translate_unix(cmd, i) {
                    out.push_str(&repl);
                    i = next;
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            b'%' => {
                if let Some((repl, next)) = eat_batch(cmd, i, data, &all) {
                    out.push_str(&repl);
                    i = next;
                } else if let Some((repl, next)) = translate_batch(cmd, i) {
                    out.push_str(&repl);
                    i = next;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            _ => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

/// Try parse `%...%` at byte offset `i`. Returns (replacement, next offset).
fn eat_batch(s: &str, i: usize, data: &Parsed, all: &str) -> Option<(String, usize)> {
    let rest = &s[i..];
    let b = rest.as_bytes();
    if b.len() < 2 {
        return None; // lone `%`
    }
    if b[1] == b'%' {
        return Some(("%".to_string(), i + 2));
    }
    // Find closing `%`.
    let end = rest[1..].find('%')?;
    let inner = &rest[1..1 + end];
    if inner.is_empty() {
        return None;
    }
    if inner == "*" || inner == "!" {
        return Some((all.to_string(), i + 1 + end + 1));
    }
    if inner.chars().all(|c| c.is_ascii_digit()) {
        let n: usize = inner.parse().unwrap_or(0);
        let v = (n >= 1).then(|| data.words.get(n - 1).cloned().unwrap_or_default());
        return v.map(|v| (v, i + 1 + end + 1));
    }
    if let Some(n) = parse_line_key(inner) {
        let v = data.lines.get(n - 1).cloned().unwrap_or_default();
        return Some((v, i + 1 + end + 1));
    }
    None // unknown %NAME%: leave untouched
}

/// Try parse `$...` at byte offset `i`. Returns (replacement, next offset).
/// Unknown `$NAME` returns None so caller copies through literally.
fn eat_unix(s: &str, i: usize, data: &Parsed, all: &str) -> Option<(String, usize)> {
    let rest = &s[i..];
    let b = rest.as_bytes();
    if b.len() < 2 {
        return None;
    }
    match b[1] {
        b'$' => Some(("$".to_string(), i + 2)),
        b'*' | b'@' | b'!' => Some((all.to_string(), i + 2)),
        b'0'..=b'9' => {
            let mut j = 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let n: usize = rest[1..j].parse().unwrap_or(0);
            let v = if n >= 1 {
                data.words.get(n - 1).cloned().unwrap_or_default()
            } else {
                String::new()
            };
            Some((v, i + j))
        }
        b'{' => {
            let close = rest[2..].find('}')?;
            let inner = &rest[2..2 + close];
            if inner == "*" || inner == "@" || inner == "!" {
                return Some((all.to_string(), i + 2 + close + 1));
            }
            if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
                let n: usize = inner.parse().unwrap_or(0);
                let v = if n >= 1 {
                    data.words.get(n - 1).cloned().unwrap_or_default()
                } else {
                    String::new()
                };
                return Some((v, i + 2 + close + 1));
            }
            if let Some(n) = parse_line_key(inner) {
                let v = data.lines.get(n - 1).cloned().unwrap_or_default();
                return Some((v, i + 2 + close + 1));
            }
            None// unknown ${NAME}: pass through
        }
        c if (c as char).is_ascii_alphabetic() || c == b'_' => {
            let mut j = 1;
            while j < b.len() && ((b[j] as char).is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = &rest[1..j];
            if let Some(n) = parse_line_key(name) {
                let v = data.lines.get(n - 1).cloned().unwrap_or_default();
                return Some((v, i + j));
            }
            None// e.g. $HOME, $PATH: pass through for shell
        }
        _ => None,
    }
}

/// POSIX name paired with its usual Windows counterpart.
///
/// Only used when the template writes a name in the *other* platform's
/// syntax (`$HOME` on Windows, `%USERPROFILE%` on Unix), so the child
/// shell gets a name it can actually expand.
const ENV_ALIASES: &[(&str, &str)] = &[
    ("HOME", "USERPROFILE"),
    ("USER", "USERNAME"),
    ("LOGNAME", "USERNAME"),
    ("SHELL", "COMSPEC"),
    ("TMPDIR", "TEMP"),
    ("HOSTNAME", "COMPUTERNAME"),
    ("PWD", "CD"),
    ("XDG_CONFIG_HOME", "APPDATA"),
    ("XDG_DATA_HOME", "LOCALAPPDATA"),
    ("XDG_CACHE_HOME", "LOCALAPPDATA"),
    ("XDG_RUNTIME_DIR", "TEMP"),
];

/// Look up a cross-platform alias for `name` (case-insensitive).
fn env_alias(name: &str) -> Option<(&'static str, &'static str)> {
    ENV_ALIASES
        .iter()
        .copied()
        .find(|&(posix, windows)| {
            name.eq_ignore_ascii_case(posix) || name.eq_ignore_ascii_case(windows)
        })
}

/// The name the host shell understands for `name`.
#[cfg(target_os = "windows")]
fn host_env_name(name: &str) -> &str {
    env_alias(name).map_or(name, |(_, windows)| windows)
}

/// The name the host shell understands for `name`.
#[cfg(not(target_os = "windows"))]
fn host_env_name(name: &str) -> &str {
    env_alias(name).map_or(name, |(posix, _)| posix)
}

/// True when `name` is a plain env-var name (`[A-Za-z_][A-Za-z0-9_]*`).
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `line0`, `LINE_0`, ... look like piper's line placeholders even though
/// [`parse_line_key`] rejects them; don't turn them into env vars.
fn is_line_like(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    let Some(rest) = low.strip_prefix("line") else {
        return false;
    };
    let digits = rest.strip_prefix('_').unwrap_or(rest);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// Render an env reference in the host shell's syntax, or `None` when it
/// already is host syntax (leave it for the child shell).
fn env_ref(name: &str, style: EnvStyle) -> Option<String> {
    // Only rewrite foreign syntax, and only when the name is known to the
    // child's environment (or is a documented cross-platform alias). This
    // leaves literal `%` text and never-set names untouched.
    if env_alias(name).is_none() && std::env::var_os(name).is_none() {
        return None;
    }
    let host = host_env_name(name);
    #[cfg(target_os = "windows")]
    {
        if style == EnvStyle::Batch {
            return None;
        }
        Some(format!("%{host}%"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        if style != EnvStyle::Batch {
            return None;
        }
        Some(format!("${host}"))
    }
}

/// How an env reference was written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvStyle {
    /// `$NAME`
    Unix,
    /// `${NAME}`
    UnixBraced,
    /// `%NAME%`
    Batch,
}

/// Rewrite a foreign `%NAME%` reference (Unix host) to `$NAME`.
fn translate_batch(s: &str, i: usize) -> Option<(String, usize)> {
    let rest = &s[i..];
    let b = rest.as_bytes();
    if b.len() < 2 || b[1] == b'%' {
        return None; // lone `%` or `%%` escape
    }
    let end = rest[1..].find('%')?;
    let name = &rest[1..1 + end];
    if !is_env_name(name) || is_line_like(name) {
        return None;
    }
    env_ref(name, EnvStyle::Batch).map(|r| (r, i + 1 + end + 1))
}

/// Rewrite a foreign `$NAME` / `${NAME}` reference (Windows host) to `%NAME%`.
fn translate_unix(s: &str, i: usize) -> Option<(String, usize)> {
    let rest = &s[i..];
    let b = rest.as_bytes();
    if b.len() < 2 {
        return None;
    }
    match b[1] {
        b'{' => {
            let close = rest[2..].find('}')?;
            let name = &rest[2..2 + close];
            if !is_env_name(name) || is_line_like(name) {
                return None;
            }
            env_ref(name, EnvStyle::UnixBraced).map(|r| (r, i + 2 + close + 1))
        }
        c if (c as char).is_ascii_alphabetic() || c == b'_' => {
            let mut j = 1;
            while j < b.len() && ((b[j] as char).is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = &rest[1..j];
            if is_line_like(name) {
                return None;
            }
            env_ref(name, EnvStyle::Unix).map(|r| (r, i + j))
        }
        _ => None,
    }
}

/// Parse `lineN` / `line_N` (case-insensitive) -> 1-based N. `line0` is not a
/// line (callers compute `N - 1`, which underflows for 0), so it passes through.
fn parse_line_key(inner: &str) -> Option<usize> {
    let low = inner.to_ascii_lowercase();
    let digits = low.strip_prefix("line")?.strip_prefix('_').unwrap_or_else(|| &low[4..]);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&n| n >= 1)
}


