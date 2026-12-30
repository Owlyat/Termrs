//! Named profiles: a full layout (every workspace) plus its startup commands.
//!
//! One `<name>.toml` per profile in `profiles/` next to the config. The files
//! are hand-editable: `[[workspaces]]` as in `layout.toml`, `[[startup]]` as
//! in `config.toml`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Startup;
use crate::layout::WsLayout;

/// Longest accepted profile name, in characters (the menu shows it whole).
const MAX_NAME: usize = 40;

/// Contents of one profile file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub workspaces: Vec<WsLayout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup: Vec<Startup>,
}

/// File of profile `name` in `dir`. The name becomes a file name, so anything
/// that could leave `dir` or is invalid on Windows is refused.
pub fn path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let bad = |c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c);
    if name.is_empty()
        || name.starts_with('.')
        || name.chars().count() > MAX_NAME
        || name.chars().any(bad)
    {
        return Err(format!(
            "bad profile name {name:?}: up to {MAX_NAME} characters, no leading dot or / \\ : * ? \" < > |"
        ));
    }
    Ok(dir.join(format!("{name}.toml")))
}

/// Saved profile names, sorted. A missing directory means no profiles.
pub fn list(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .filter_map(|p| p.file_stem()?.to_str().map(str::to_string))
        .filter(|n| path(dir, n).is_ok())
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

pub fn load(file: &Path) -> Result<Profile, String> {
    let text =
        std::fs::read_to_string(file).map_err(|e| format!("read {}: {e}", file.display()))?;
    toml::from_str(&text).map_err(|e| format!("parse {}: {e}", file.display()))
}

pub fn save(file: &Path, profile: &Profile) -> Result<(), String> {
    let text = toml::to_string_pretty(profile).map_err(|e| format!("serialize: {e}"))?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    crate::config::write_atomic(file, &text).map_err(|e| format!("write {}: {e}", file.display()))
}
