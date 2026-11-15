//! Resolution of an `--in` source into the list of values to iterate over.

use std::fs;
use std::path::Path;

use crate::cli::Source;

/// Largest range expanded into values. A range is collected eagerly, so
/// `lp --for x --in 9223372036854775807` used to abort the process on OOM.
const MAX_RANGE: i64 = 1_000_000;

/// Resolve a source description into concrete iteration values.
///
/// Literal sources: integer literals become ranges, files become their lines,
/// and directories become the full paths of the files they directly contain.
/// Command sources run a shell command and yield its stdout lines.
pub fn values(source: &Source) -> Result<Vec<String>, String> {
    match source {
        Source::Value(value) => literal_values(value),
        Source::Command(command) => command_values(command),
    }
}

/// Resolve a literal `--in` value.
fn literal_values(source: &str) -> Result<Vec<String>, String> {
    if let Some((start, end, inclusive)) = parse_range(source) {
        return range_values(start, end, inclusive);
    }

    if let Ok(n) = source.parse::<i64>() {
        return range_values(0, n, true);
    }

    let path = Path::new(source);
    if path.is_dir() {
        return directory_values(path);
    }
    if path.is_file() {
        return file_values(path);
    }

    Err(format!("'{source}' is not an integer, file or directory"))
}

/// Parse `A..B` (exclusive) or `A..=B` (inclusive) into bounds.
fn parse_range(source: &str) -> Option<(i64, i64, bool)> {
    if let Some((a, b)) = source.split_once("..=") {
        let start = a.trim().parse().ok()?;
        let end = b.trim().parse().ok()?;
        return Some((start, end, true));
    }
    let (a, b) = source.split_once("..")?;
    let start = a.trim().parse().ok()?;
    let end = b.trim().parse().ok()?;
    Some((start, end, false))
}

/// Build the values for a numeric range.
fn range_values(start: i64, end: i64, inclusive: bool) -> Result<Vec<String>, String> {
    // Saturating math: `end - start` overflows for opposite extremes.
    let count = if inclusive {
        end.saturating_sub(start).saturating_add(1)
    } else {
        end.saturating_sub(start)
    };
    if count > MAX_RANGE {
        return Err(format!(
            "range {start}..{end} has {count} values (limit {MAX_RANGE}); iterate a command instead"
        ));
    }
    if count <= 0 {
        return Ok(Vec::new());
    }
    let values: Vec<String> = if inclusive {
        (start..=end).map(|n| n.to_string()).collect()
    } else {
        (start..end).map(|n| n.to_string()).collect()
    };
    Ok(values)
}

/// Read a file and return its lines without trailing line endings.
fn file_values(path: &Path) -> Result<Vec<String>, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("cannot read '{}': {e}", path.display()))?;

    Ok(content
        .lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect())
}

/// List the files directly inside a directory as full paths.
fn directory_values(path: &Path) -> Result<Vec<String>, String> {
    let entries =
        fs::read_dir(path).map_err(|e| format!("cannot read '{}': {e}", path.display()))?;

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
        if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            files.push(entry.path().to_string_lossy().into_owned());
        }
    }

    files.sort();
    Ok(files)
}

/// Run a shell command and return its stdout lines.
fn command_values(command: &str) -> Result<Vec<String>, String> {
    let output = crate::exec::shell_command(command)
        .output()
        .map_err(|e| format!("failed to run '{command}': {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .map(|line| line.trim_end_matches('\r').trim().to_string())
        .filter(|line| !line.is_empty())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_ranges_expand() {
        assert_eq!(literal_values("3").unwrap(), vec!["0", "1", "2", "3"]);
        assert_eq!(literal_values("1..=3").unwrap(), vec!["1", "2", "3"]);
        assert_eq!(literal_values("1..3").unwrap(), vec!["1", "2"]);
        assert!(literal_values("5..2").unwrap().is_empty());
        assert!(literal_values("2..2").unwrap().is_empty());
        assert!(literal_values("-2").unwrap().is_empty());
    }

    /// An enormous range must be refused, not collected (it used to OOM).
    #[test]
    fn huge_ranges_are_refused() {
        assert!(literal_values("9223372036854775807").is_err());
        assert!(literal_values("0..=2000000").is_err());
        assert!(literal_values("-9223372036854775808..=9223372036854775807").is_err());
        // Exactly at the limit still works.
        assert_eq!(literal_values("0..1000000").unwrap().len(), MAX_RANGE as usize);
    }

    /// Command sources use the platform shell (`cmd` on Windows, `sh` on
    /// Unix) instead of spawning `cmd` everywhere.
    #[test]
    fn command_sources_run_on_this_platform() {
        let values = values(&Source::Command("echo lp-probe".into())).expect("command runs");
        assert!(values.iter().any(|v| v == "lp-probe"), "values: {values:?}");
    }
}


