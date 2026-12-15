//! Split piped stdin into lines + flat words.
//!
//! Words split on ASCII whitespace, honouring double quotes
//! so `"a b"` stays one word (quotes kept, matching legacy split_args).

/// Parsed stdin: raw lines + flat word list across all lines.
pub struct Parsed {
    /// Raw lines (no line-break chars).
    pub lines: Vec<String>,
    /// Flat words, in order, across all lines.
    pub words: Vec<String>,
}

/// Parse raw stdin text into [`Parsed`].
pub fn parse_input(text: &str) -> Parsed {
    // Tools like `grep -z/--null-data` terminate output lines with NUL
    // instead of newline (e.g. `grep -Poz ...` emits `match\0`).
    // `str::lines()` does not split on NUL and `char::is_whitespace`
    // is false for NUL, so without this the NUL sticks to the last
    // word and later `Command::arg` fails with
    // "nul byte found in provided data". Treat NUL as a line break.
    let normalized = text.replace('\0', "\n");
    let mut lines = Vec::new();
    let mut words = Vec::new();
    for line in normalized.lines() {
        // Strip trailing \r (Windows pipe) but keep rest raw.
        let line = line.strip_suffix('\r').unwrap_or(line);
        lines.push(line.to_string());
        words.extend(split_args(line));
    }
    Parsed { lines, words }
}

/// Split one line on spaces, keeping `"quoted spans"` together.
pub fn split_args(input: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            c if (c.is_whitespace() || c == '\0') && !in_quotes => {
                if !current.trim().is_empty() {
                    result.push(current.trim().to_string());
                }
                current = String::new();
            }
            _ => current.push(ch),
        }
    }

    if !current.trim().is_empty() {
        result.push(current.trim().to_string());
    }

    result
}


