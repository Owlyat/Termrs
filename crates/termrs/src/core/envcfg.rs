//! User-managed environment overlay for panes + the vim-style editor state.
//!
//! `env.toml` in the config state dir stores an overlay applied to every pane
//! spawned after it is committed (`unset` removes inherited variables, `[set]`
//! overrides or adds them). Nothing here mutates termrs' own process env (which
//! would require `unsafe` on Rust 2024); the overlay is passed to the PTY
//! builder instead. All logic is pure or filesystem-only so it is testable
//! without spawning a shell.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui_textarea::{CursorMove, Input, Key as TaKey, TextArea};
use serde::{Deserialize, Serialize};

use crate::keys::{Key, KeyPress, Mods};

/// Environment overlay persisted in `env.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvOverlay {
    #[serde(default)]
    pub unset: BTreeSet<String>,
    #[serde(default)]
    pub set: BTreeMap<String, String>,
}

/// Explicit errors from loading/saving/validating the overlay.
#[derive(Debug)]
pub enum EnvError {
    Io { path: PathBuf, err: String },
    Toml(String),
    InvalidKey(String),
    InvalidValue(String),
}

impl fmt::Display for EnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvError::Io { path, err } => write!(f, "{}: {err}", path.display()),
            EnvError::Toml(e) => write!(f, "toml: {e}"),
            EnvError::InvalidKey(k) => write!(f, "invalid variable name {k:?}"),
            EnvError::InvalidValue(k) => {
                write!(f, "invalid value for {k:?} (no newlines or NUL)")
            }
        }
    }
}

/// Cross-platform variable name: ASCII letter/underscore, then alnum/underscore.
pub fn valid_key(k: &str) -> bool {
    let mut chars = k.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Values are single-line: no NUL, CR or LF (UI + TOML stay safe cross-platform).
pub fn valid_value(v: &str) -> bool {
    !v.chars().any(|c| c == '\0' || c == '\n' || c == '\r')
}

impl EnvOverlay {
    /// Check every key/value before persisting or displaying.
    pub fn validate(&self) -> Result<(), EnvError> {
        for k in self.set.keys().chain(self.unset.iter()) {
            if !valid_key(k) {
                return Err(EnvError::InvalidKey(k.clone()));
            }
        }
        for (k, v) in &self.set {
            if !valid_value(v) {
                return Err(EnvError::InvalidValue(k.clone()));
            }
        }
        Ok(())
    }

    /// Record `name=value`, clearing any pending unset for that name.
    pub fn set_var(&mut self, name: &str, value: &str) {
        self.unset.remove(name);
        self.set.insert(name.to_string(), value.to_string());
    }

    /// Apply to a child builder: `None` = remove, `Some(v)` = set. Unsets run
    /// first, then sets, so set wins if a key appears in both collections.
    pub fn apply_with(&self, mut apply: impl FnMut(&str, Option<&str>)) {
        for k in &self.unset {
            apply(k, None);
        }
        for (k, v) in &self.set {
            apply(k, Some(v));
        }
    }

    /// Load from `path`; missing file = empty overlay. Malformed/invalid data
    /// is an error (caller shows it and falls back to empty without overwrite).
    pub fn load(path: &Path) -> Result<Self, EnvError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(EnvError::Io {
                    path: path.to_path_buf(),
                    err: e.to_string(),
                });
            }
        };
        let mut overlay: Self = toml::from_str(&text).map_err(|e| EnvError::Toml(e.to_string()))?;
        overlay.validate()?;
        let set = &overlay.set;
        overlay.unset.retain(|k| !set.contains_key(k));
        Ok(overlay)
    }

    /// Atomic save (parent directory created on demand).
    pub fn save(&self, path: &Path) -> Result<(), EnvError> {
        self.validate()?;
        let text = toml::to_string_pretty(self).map_err(|e| EnvError::Toml(e.to_string()))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| EnvError::Io {
                path: parent.to_path_buf(),
                err: e.to_string(),
            })?;
        }
        crate::config::write_atomic(path, &text).map_err(|e| EnvError::Io {
            path: path.to_path_buf(),
            err: e.to_string(),
        })
    }
}

/// Current process env as UTF-8 pairs; non-UTF-8 entries are left untouched.
pub fn current_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| match (k.into_string(), v.into_string()) {
            (Ok(k), Ok(v)) => Some((k, v)),
            _ => None,
        })
        .collect()
}

/// How a visible row relates to the inherited process env.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvRowKind {
    Inherited,
    Overridden,
    New,
    Unset,
}

#[derive(Clone, Debug)]
pub struct EnvRow {
    pub name: String,
    pub value: String,
    pub kind: EnvRowKind,
}

/// Merge the inherited snapshot with the overlay into sorted rows. Orphan
/// `unset` entries (absent from `base`) are ignored.
pub fn build_rows(base: &BTreeMap<String, String>, overlay: &EnvOverlay) -> Vec<EnvRow> {
    // Inherited entries we cannot store in the overlay (e.g. Windows keys with
    // parentheses, values with newlines) stay untouched and are not listed.
    let base_rows = base
        .iter()
        .filter(|(name, value)| valid_key(name) && valid_value(value))
        .map(|(name, value)| {
        let kind = if overlay.unset.contains(name) {
            EnvRowKind::Unset
        } else {
            EnvRowKind::Inherited
        };
        (
            name.as_str(),
            EnvRow {
                name: name.clone(),
                value: value.clone(),
                kind,
            },
        )
    });
    let set_rows = overlay.set.iter().map(|(name, value)| {
        let kind = if base.contains_key(name) {
            EnvRowKind::Overridden
        } else {
            EnvRowKind::New
        };
        (
            name.as_str(),
            EnvRow {
                name: name.clone(),
                value: value.clone(),
                kind,
            },
        )
    });
    // A `set` entry replaces the inherited row for the same name.
    let merged: BTreeMap<&str, EnvRow> = base_rows.chain(set_rows).collect();
    merged.into_values().collect()
}

/// Outcome of one key press in the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvEditorAction {
    None,
    Commit,
    Close,
}

/// What the insert-mode text field is editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertKind {
    /// Existing row value; `index` indexes `EnvEditor::rows`.
    Value { index: usize },
    /// Name field of the "new variable" flow.
    NewName,
    /// Value field of the "new variable" flow, after a valid name.
    NewValue { name: String },
}

pub struct InsertState {
    pub kind: InsertKind,
    pub text: TextArea<'static>,
}

/// Modal vim-style environment editor state.
pub struct EnvEditor {
    pub base: BTreeMap<String, String>,
    pub overlay: EnvOverlay,
    pub rows: Vec<EnvRow>,
    pub selected: usize,
    /// Character index of the normal-mode cursor in the selected row's value.
    pub cursor_col: usize,
    pub pending_d: bool,
    pub insert: Option<InsertState>,
    pub notice: Option<String>,
    /// Geometry cached by the renderer so a mouse click can map to a row.
    pub list_rect: Rect,
    pub scroll_start: usize,
}

impl EnvEditor {
    /// Open on the committed overlay; orphan unsets are pruned from the copy.
    pub fn open(base: BTreeMap<String, String>, mut overlay: EnvOverlay) -> Self {
        overlay
            .unset
            .retain(|k| base.contains_key(k) && valid_key(k));
        let rows = build_rows(&base, &overlay);
        Self {
            base,
            overlay,
            rows,
            selected: 0,
            cursor_col: 0,
            pending_d: false,
            insert: None,
            notice: None,
            list_rect: Rect::default(),
            scroll_start: 0,
        }
    }

    /// Vim Normal mode when there is no active insert field.
    pub fn is_insert(&self) -> bool {
        self.insert.is_some()
    }

    pub fn selected_row(&self) -> Option<&EnvRow> {
        self.rows.get(self.selected)
    }

    /// Rebuild rows and keep `select_name` selected when still present.
    fn rebuild(&mut self, select_name: Option<&str>) {
        self.rows = build_rows(&self.base, &self.overlay);
        if let Some(name) = select_name
            && let Some(pos) = self.rows.iter().position(|r| r.name == name)
        {
            self.selected = pos;
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.clamp_cursor();
    }

    /// Character length of the selected row's value (0 when there is no row).
    fn selected_value_len(&self) -> usize {
        self.selected_row()
            .map_or(0, |r| r.value.chars().count())
    }

    fn clamp_cursor(&mut self) {
        self.cursor_col = self.cursor_col.min(self.selected_value_len().saturating_sub(1));
    }

    /// Restore editor to the last committed overlay (save failure rollback).
    pub fn reset_to(&mut self, env: EnvOverlay) {
        let name = self.selected_row().map(|r| r.name.clone());
        self.overlay = env;
        self.overlay
            .unset
            .retain(|k| self.base.contains_key(k) && valid_key(k));
        self.insert = None;
        self.pending_d = false;
        self.rebuild(name.as_deref());
    }

    /// Mouse click: row under pointer becomes selected and enters Insert.
    pub fn click(&mut self, col: u16, row: u16) -> bool {
        if self.insert.is_some() || self.list_rect.width == 0 || self.list_rect.height == 0 {
            return false;
        }
        let r = &self.list_rect;
        if col < r.x || col >= r.x.saturating_add(r.width) || row < r.y || row >= r.y.saturating_add(r.height) {
            return false;
        }
        let offset = usize::from(row.saturating_sub(r.y));
        let index = self.scroll_start.saturating_add(offset);
        if index >= self.rows.len() {
            return false;
        }
        self.selected = index;
        self.begin_value_edit(self.selected_value_len());
        true
    }

    fn begin_value_edit(&mut self, caret: usize) {
        self.pending_d = false;
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if row.kind == EnvRowKind::Unset {
            self.notice = Some("row is unset: press r to restore first".into());
            return;
        }
        let value = row.value.clone();
        let index = self.selected;
        self.insert = Some(InsertState {
            kind: InsertKind::Value { index },
            text: text_area_with(&value, caret),
        });
        self.notice = None;
    }

    /// One key press; caller persists on `Commit` and closes on `Close`.
    pub fn handle_key(&mut self, ev: &KeyPress) -> EnvEditorAction {
        if self.insert.is_some() {
            self.handle_insert_key(ev)
        } else {
            self.handle_normal_key(ev)
        }
    }

    fn handle_normal_key(&mut self, ev: &KeyPress) -> EnvEditorAction {
        if ev.mods.contains(Mods::CONTROL)
            || ev.mods.contains(Mods::ALT)
            || ev.mods.contains(Mods::SUPER)
        {
            self.pending_d = false;
            return EnvEditorAction::None;
        }
        // `dd` chord: second d deletes; any other key cancels pending d.
        if ev.key == Key::Char('d') {
            if self.pending_d {
                self.pending_d = false;
                return self.delete_selected();
            }
            self.pending_d = true;
            return EnvEditorAction::None;
        }
        self.pending_d = false;
        let max_row = self.rows.len().saturating_sub(1);
        match ev.key {
            Key::Esc | Key::Char('q') => return EnvEditorAction::Close,
            Key::Char('j') | Key::Down => {
                if !self.rows.is_empty() {
                    self.selected = self.selected.saturating_add(1).min(max_row);
                }
                self.cursor_col = 0;
            }
            Key::Char('k') | Key::Up => {
                self.selected = self.selected.saturating_sub(1);
                self.cursor_col = 0;
            }
            Key::Char('g') | Key::Home => {
                self.selected = 0;
                self.cursor_col = 0;
            }
            Key::Char('G') | Key::End => {
                self.selected = max_row;
                self.cursor_col = 0;
            }
            Key::Char('h') | Key::Left => {
                self.cursor_col = self.cursor_col.saturating_sub(1);
            }
            Key::Char('l') | Key::Right => {
                let max = self.selected_value_len().saturating_sub(1);
                self.cursor_col = self.cursor_col.saturating_add(1).min(max);
            }
            Key::Char('i') | Key::Enter => self.begin_value_edit(self.cursor_col),
            Key::Char('I') => self.begin_value_edit(0),
            Key::Char('a') => self.begin_value_edit(self.cursor_col.saturating_add(1)),
            Key::Char('A') => self.begin_value_edit(self.selected_value_len()),
            Key::Char('x') | Key::Delete => return self.delete_char_at_cursor(),
            Key::Char('n') => {
                self.insert = Some(InsertState {
                    kind: InsertKind::NewName,
                    text: text_area_with("", 0),
                });
                self.notice = None;
            }
            Key::Char('r') => return self.restore_selected(),
            _ => {}
        }
        EnvEditorAction::None
    }

    fn handle_insert_key(&mut self, ev: &KeyPress) -> EnvEditorAction {
        if !matches!(ev.key, Key::Esc | Key::Enter) {
            if let Some(ins) = self.insert.as_mut() {
                ins.text.input(textarea_input(ev));
            }
            return EnvEditorAction::None;
        }
        let Some(ins) = self.insert.take() else {
            return EnvEditorAction::None;
        };
        let text = ins.text.lines().join("\n");
        match ins.kind {
            InsertKind::Value { index } => {
                // Esc/Enter both commit an edited value (vim writes on exit).
                let Some(name) = self.rows.get(index).map(|r| r.name.clone()) else {
                    self.notice = Some("row disappeared".into());
                    return EnvEditorAction::None;
                };
                if !valid_value(&text) {
                    self.notice = Some("value cannot contain newlines or NUL".into());
                    self.insert = Some(InsertState {
                        kind: InsertKind::Value { index },
                        text: ins.text,
                    });
                    return EnvEditorAction::None;
                }
                self.commit_value(&name, &text)
            }
            InsertKind::NewName => {
                if ev.key == Key::Esc {
                    self.notice = None;
                    return EnvEditorAction::None;
                }
                if !valid_key(&text) {
                    self.notice = Some("name must match [A-Za-z_][A-Za-z0-9_]*".into());
                    self.insert = Some(ins);
                    return EnvEditorAction::None;
                }
                if self.rows.iter().any(|r| r.name == text) {
                    self.notice = Some(format!("{text} already exists"));
                    self.insert = Some(ins);
                    return EnvEditorAction::None;
                }
                self.notice = None;
                self.insert = Some(InsertState {
                    kind: InsertKind::NewValue { name: text },
                    text: text_area_with("", 0),
                });
                EnvEditorAction::None
            }
            InsertKind::NewValue { name } => {
                if ev.key == Key::Esc {
                    self.notice = None;
                    return EnvEditorAction::None;
                }
                if !valid_value(&text) {
                    self.notice = Some("value cannot contain newlines or NUL".into());
                    self.insert = Some(InsertState {
                        kind: InsertKind::NewValue { name },
                        text: ins.text,
                    });
                    return EnvEditorAction::None;
                }
                self.commit_value(&name, &text)
            }
        }
    }

    fn commit_value(&mut self, name: &str, text: &str) -> EnvEditorAction {
        self.overlay.set_var(name, text);
        self.notice = None;
        self.rebuild(Some(name));
        EnvEditorAction::Commit
    }

    fn delete_char_at_cursor(&mut self) -> EnvEditorAction {
        let Some(row) = self.rows.get(self.selected).cloned() else {
            return EnvEditorAction::None;
        };
        if row.kind == EnvRowKind::Unset {
            self.notice = Some("row is unset: press r to restore first".into());
            return EnvEditorAction::None;
        }
        let len = row.value.chars().count();
        if len == 0 {
            return EnvEditorAction::None;
        }
        let idx = self.cursor_col.min(len.saturating_sub(1));
        let value: String = row
            .value
            .chars()
            .enumerate()
            .filter_map(|(i, c)| (i != idx).then_some(c))
            .collect();
        self.overlay.set_var(&row.name, &value);
        self.rebuild(Some(&row.name));
        self.notice = None;
        EnvEditorAction::Commit
    }

    fn delete_selected(&mut self) -> EnvEditorAction {
        let Some(row) = self.rows.get(self.selected).cloned() else {
            return EnvEditorAction::None;
        };
        if self.base.contains_key(&row.name) {
            if row.kind == EnvRowKind::Unset {
                return EnvEditorAction::None;
            }
            self.overlay.set.remove(&row.name);
            self.overlay.unset.insert(row.name.clone());
        } else {
            self.overlay.set.remove(&row.name);
            self.overlay.unset.remove(&row.name);
        }
        self.rebuild(Some(&row.name));
        self.notice = None;
        EnvEditorAction::Commit
    }

    fn restore_selected(&mut self) -> EnvEditorAction {
        let Some(row) = self.rows.get(self.selected).cloned() else {
            return EnvEditorAction::None;
        };
        match row.kind {
            EnvRowKind::Unset => {
                self.overlay.unset.remove(&row.name);
            }
            EnvRowKind::Overridden => {
                self.overlay.set.remove(&row.name);
                self.overlay.unset.remove(&row.name);
            }
            EnvRowKind::Inherited | EnvRowKind::New => return EnvEditorAction::None,
        }
        self.rebuild(Some(&row.name));
        self.notice = None;
        EnvEditorAction::Commit
    }
}

fn text_area_with(value: &str, caret: usize) -> TextArea<'static> {
    let mut ta = TextArea::from([value.to_string()]);
    ta.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
    ta.move_cursor(CursorMove::Head);
    for _ in 0..caret {
        ta.move_cursor(CursorMove::Forward);
    }
    ta
}

/// Translate our backend-agnostic [`KeyPress`] into a `ratatui-textarea`
/// [`Input`], so text fields keep Emacs-style editing without crossterm.
pub(crate) fn textarea_input(ev: &KeyPress) -> Input {
    Input {
        key: match ev.key {
            Key::Char(c) => TaKey::Char(c),
            Key::Space => TaKey::Char(' '),
            Key::Enter => TaKey::Enter,
            Key::Esc => TaKey::Esc,
            Key::Tab | Key::BackTab => TaKey::Tab,
            Key::Backspace => TaKey::Backspace,
            Key::Delete => TaKey::Delete,
            Key::Up => TaKey::Up,
            Key::Down => TaKey::Down,
            Key::Left => TaKey::Left,
            Key::Right => TaKey::Right,
            Key::Home => TaKey::Home,
            Key::End => TaKey::End,
            Key::PageUp => TaKey::PageUp,
            Key::PageDown => TaKey::PageDown,
            Key::F(n) => TaKey::F(n),
            Key::Insert => TaKey::Null,
        },
        ctrl: ev.mods.contains(Mods::CONTROL),
        alt: ev.mods.contains(Mods::ALT),
        shift: ev.mods.contains(Mods::SHIFT),
    }
}
