//! Overlay/editor state: prompts, command palette, pickers, and forms.
//!
//! Extracted from `core/app.rs`; re-exported there as `crate::app::*` so
//! existing call sites and tests keep working.

use std::path::PathBuf;

use ratatui::style::{Modifier, Style};
use ratatui_textarea::TextArea;

use crate::app::Command;
use crate::commands_db::{self, SavedCommand};
use crate::font::FontEntry;

/// Prompt kinds for the two text-input overlays (textarea editors).
/// `kalk`, `lp` and `piper` are ordinary commands typed into a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    RenameWorkspace,
    RenamePane,
    ViewImage,
    AskAi,
    CheatSheet,
    SaveProfile,
}

impl PromptKind {
    pub fn label(self) -> &'static str {
        match self {
            PromptKind::RenameWorkspace => "rename workspace>",
            PromptKind::ViewImage => "image path>",
            PromptKind::AskAi => "ask AI>",
            PromptKind::CheatSheet => "cheat.sh topic>",
            PromptKind::RenamePane => "rename pane>",
            PromptKind::SaveProfile => "profile name>",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            PromptKind::RenameWorkspace => "e.g. build",
            PromptKind::ViewImage => "e.g. screenshot.png",
            PromptKind::AskAi => "e.g. list the largest files here",
            PromptKind::CheatSheet => "e.g. tar",
            PromptKind::RenamePane => "e.g coding pane",
            PromptKind::SaveProfile => "e.g. work",
        }
    }
}

/// Text input shown above the status bar.
/// Backed by `ratatui-textarea`: multi-line editing, history, Emacs keys.
pub struct Prompt {
    pub kind: PromptKind,
    pub editor: TextArea<'static>,
    /// Inline completion shown as dim "ghost" text; Tab accepts it.
    pub ghost: String,
}

impl Prompt {
    /// Fresh prompt with placeholder hint and reversed block cursor.
    pub fn open(kind: PromptKind) -> Self {
        let mut editor = TextArea::default();
        editor.set_placeholder_text(kind.hint());
        editor.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        Self {
            kind,
            editor,
            ghost: String::new(),
        }
    }

    /// Submitted text (multi-line joined).
    pub fn text(&self) -> String {
        self.editor.lines().join("\n")
    }
}

/// Shared query editing and wrapped selection movement for the pickers.
pub(crate) trait PickerQuery {
    fn query_mut(&mut self) -> &mut String;
    fn selected_mut(&mut self) -> &mut usize;
    fn result_len(&self) -> usize;
    fn rebuild(&mut self);

    /// Move the selection by `delta`, wrapping.
    fn move_sel(&mut self, delta: i32) {
        let len = self.result_len();
        if len == 0 {
            return;
        }
        let current = *self.selected_mut();
        let Ok(n) = i64::try_from(len) else {
            return;
        };
        let Ok(cur) = i64::try_from(current) else {
            return;
        };
        let next = (cur + i64::from(delta)).rem_euclid(n);
        if let Ok(next) = usize::try_from(next) {
            *self.selected_mut() = next;
        }
    }

    /// Add a typed character to the query.
    fn push_char(&mut self, c: char) {
        self.query_mut().push(c);
        *self.selected_mut() = 0;
        self.rebuild();
    }

    /// Delete the last query character.
    fn backspace(&mut self) {
        if self.query_mut().pop().is_some() {
            *self.selected_mut() = 0;
            self.rebuild();
        }
    }
}

/// One command-palette entry after fuzzy filtering.
pub struct PaletteItem {
    pub cmd: Command,
    pub label: &'static str,
    /// Indices in `label` matched by the query (for highlighting).
    pub indices: Vec<usize>,
}

/// Command palette state: a fuzzy query plus its ranked results.
pub struct Palette {
    pub query: String,
    pub results: Vec<PaletteItem>,
    pub selected: usize,
}

impl Palette {
    /// Fresh palette: empty query, every command, first selected.
    pub(crate) fn new() -> Self {
        let mut p = Self {
            query: String::new(),
            results: Vec::new(),
            selected: 0,
        };
        p.refilter();
        p
    }

    /// Recompute results from the query (fuzzy match + score order).
    fn refilter(&mut self) {
        use fuzzy_matcher::FuzzyMatcher;
        use fuzzy_matcher::skim::SkimMatcherV2;
        let matcher = SkimMatcherV2::default();
        let mut results: Vec<(i64, PaletteItem)> = if self.query.trim().is_empty() {
            Command::ALL
                .iter()
                .map(|(cmd, label)| {
                    (
                        0,
                        PaletteItem {
                            cmd: *cmd,
                            label,
                            indices: Vec::new(),
                        },
                    )
                })
                .collect()
        } else {
            Command::ALL
                .iter()
                .filter_map(|(cmd, label)| {
                    matcher
                        .fuzzy_indices(label, &self.query)
                        .map(|(score, indices)| {
                            (
                                score,
                                PaletteItem {
                                    cmd: *cmd,
                                    label,
                                    indices,
                                },
                            )
                        })
                })
                .collect()
        };
        // Best score first; stable for equal scores (keeps ALL order).
        results.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        self.results = results.into_iter().map(|(_, item)| item).collect();
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
    }
}

impl PickerQuery for Palette {
    fn query_mut(&mut self) -> &mut String {
        &mut self.query
    }

    fn selected_mut(&mut self) -> &mut usize {
        &mut self.selected
    }

    fn result_len(&self) -> usize {
        self.results.len()
    }

    fn rebuild(&mut self) {
        self.refilter();
    }
}

/// One saved-command row after filtering, with highlight indices.
pub struct CommandHit {
    pub item: SavedCommand,
    /// Indices in `item.command` matched by the query.
    pub indices: Vec<usize>,
}

/// Saved-command picker overlay (ctrl+r): a fuzzy query over the database.
pub struct CommandPicker {
    pub query: String,
    all: Vec<SavedCommand>,
    pub results: Vec<CommandHit>,
    pub selected: usize,
}

impl CommandPicker {
    pub(crate) fn new(all: Vec<SavedCommand>) -> Self {
        let mut p = Self {
            query: String::new(),
            all,
            results: Vec::new(),
            selected: 0,
        };
        p.refilter();
        p
    }

    fn refilter(&mut self) {
        use fuzzy_matcher::FuzzyMatcher;
        use fuzzy_matcher::skim::SkimMatcherV2;
        let matcher = SkimMatcherV2::default();
        let q = self.query.trim();
        let mut hits: Vec<(i64, CommandHit)> = if q.is_empty() {
            self.all
                .iter()
                .map(|c| {
                    (
                        0,
                        CommandHit {
                            item: c.clone(),
                            indices: Vec::new(),
                        },
                    )
                })
                .collect()
        } else {
            self.all
                .iter()
                .filter_map(|c| {
                    let hay = format!("{} {}", c.command, c.comment);
                    matcher.fuzzy_indices(&hay, q).map(|(score, _)| {
                        let indices = matcher
                            .fuzzy_indices(&c.command, q)
                            .map(|(_, i)| i)
                            .unwrap_or_default();
                        (
                            score,
                            CommandHit {
                                item: c.clone(),
                                indices,
                            },
                        )
                    })
                })
                .collect()
        };
        hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        self.results = hits.into_iter().map(|(_, h)| h).collect();
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
    }

    pub(crate) fn remove_id(&mut self, id: i64) {
        self.all.retain(|c| c.id != id);
        self.selected = 0;
        self.refilter();
    }
}

impl PickerQuery for CommandPicker {
    fn query_mut(&mut self) -> &mut String {
        &mut self.query
    }

    fn selected_mut(&mut self) -> &mut usize {
        &mut self.selected
    }

    fn result_len(&self) -> usize {
        self.results.len()
    }

    fn rebuild(&mut self) {
        self.refilter();
    }
}

/// One fetched cheat.sh row plus its tick box.
pub struct CheatPickItem {
    pub entry: crate::cheatsheet::CheatEntry,
    pub checked: bool,
}

/// One import-picker row after filtering: index into the items plus
/// highlight indices in the command.
pub struct CheatHit {
    pub index: usize,
    /// Indices in the command matched by the query (for highlighting).
    pub indices: Vec<usize>,
}

/// Import review overlay: fetched rows start unticked; space ticks the
/// highlighted row, ctrl+a ticks all shown rows, ctrl+u clears them, Enter
/// adds the ticked rows, ctrl+e edits the highlighted row, Esc cancels.
pub struct CheatPicker {
    pub topic: String,
    pub query: String,
    pub items: Vec<CheatPickItem>,
    pub results: Vec<CheatHit>,
    pub selected: usize,
}

impl CheatPicker {
    pub(crate) fn new(topic: String, entries: Vec<crate::cheatsheet::CheatEntry>) -> Self {
        let mut p = Self {
            topic,
            query: String::new(),
            items: entries
                .into_iter()
                .map(|entry| CheatPickItem {
                    entry,
                    checked: false,
                })
                .collect(),
            results: Vec::new(),
            selected: 0,
        };
        p.refilter();
        p
    }

    /// Borrow the item behind a filtered hit.
    pub fn item(&self, hit: &CheatHit) -> Option<&CheatPickItem> {
        self.items.get(hit.index)
    }

    fn refilter(&mut self) {
        use fuzzy_matcher::FuzzyMatcher;
        use fuzzy_matcher::skim::SkimMatcherV2;
        let matcher = SkimMatcherV2::default();
        let q = self.query.trim();
        let mut hits: Vec<(i64, CheatHit)> = if q.is_empty() {
            self.items
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    (
                        0,
                        CheatHit {
                            index,
                            indices: Vec::new(),
                        },
                    )
                })
                .collect()
        } else {
            self.items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let hay = format!("{} {}", item.entry.command, item.entry.comment);
                    matcher.fuzzy_indices(&hay, q).map(|(score, _)| {
                        let indices = matcher
                            .fuzzy_indices(&item.entry.command, q)
                            .map(|(_, i)| i)
                            .unwrap_or_default();
                        (score, CheatHit { index, indices })
                    })
                })
                .collect()
        };
        hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        self.results = hits.into_iter().map(|(_, h)| h).collect();
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
    }

    /// Tick/untick the highlighted row.
    pub(crate) fn toggle_selected(&mut self) {
        if let Some(hit) = self.results.get(self.selected)
            && let Some(item) = self.items.get_mut(hit.index)
        {
            item.checked = !item.checked;
        }
    }

    /// Tick (`on`) or clear (`!on`) every currently shown row.
    pub(crate) fn select_visible(&mut self, on: bool) {
        for hit in &self.results {
            if let Some(item) = self.items.get_mut(hit.index) {
                item.checked = on;
            }
        }
    }

    /// Number of ticked rows (shown in the title).
    pub fn checked_count(&self) -> usize {
        self.items.iter().filter(|i| i.checked).count()
    }

    /// Cloned ticked entries, in sheet order.
    pub(crate) fn checked_entries(&self) -> Vec<crate::cheatsheet::CheatEntry> {
        self.items
            .iter()
            .filter(|i| i.checked)
            .map(|i| i.entry.clone())
            .collect()
    }
}

impl PickerQuery for CheatPicker {
    fn query_mut(&mut self) -> &mut String {
        &mut self.query
    }

    fn selected_mut(&mut self) -> &mut usize {
        &mut self.selected
    }

    fn result_len(&self) -> usize {
        self.results.len()
    }

    fn rebuild(&mut self) {
        self.refilter();
    }
}

/// A finished cheat.sh import: the topic plus its parsed rows, delivered
/// from the background fetch thread.
pub(crate) struct CheatImport {
    pub(crate) topic: String,
    pub(crate) entries: Vec<crate::cheatsheet::CheatEntry>,
}

/// One installed font after filtering, with highlight indices.
pub struct FontHit {
    pub item: FontEntry,
    /// Indices in `item.name` matched by the query.
    pub indices: Vec<usize>,
    /// Monospace probe result (`None` = unknown); `Some(false)` rows get a
    /// warning tag since proportional fonts misalign the terminal grid.
    pub mono: Option<bool>,
}

/// Font picker overlay: a fuzzy query over installed fonts. The first entry
/// is always "System default (auto-detect)" (empty path).
pub struct FontPicker {
    pub query: String,
    all: Vec<FontEntry>,
    pub results: Vec<FontHit>,
    pub selected: usize,
    /// Currently active font path, to mark it in the list.
    pub active: String,
    /// Which field owns the keyboard: the font list or the size box.
    pub focus: PickerFocus,
    /// Preview glyph height, live-applied to the terminal while browsing.
    pub size: u32,
    /// Digit buffer while typing a size (cleared on focus/adjust).
    pub(crate) size_buf: Option<String>,
    /// Live state at open, restored when the picker is cancelled.
    pub(crate) orig_font: String,
    pub(crate) orig_size: u32,
}

/// One font-preview render job for the background worker. Only the latest
/// generation's result is ever shown; older ones are dropped on arrival.
pub(crate) struct PreviewRequest {
    pub(crate) generation: u64,
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) title_px: f32,
    pub(crate) fg: [u8; 3],
    pub(crate) bg: [u8; 3],
}

/// A finished preview render: generation + the key it was rendered for.
pub(crate) struct PreviewOutcome {
    pub(crate) generation: u64,
    pub(crate) path: String,
    pub(crate) size: u32,
    pub(crate) result: Result<crate::font::PreviewPixels, String>,
}

/// Sample line under the font name in picker previews.
pub(crate) const PREVIEW_BODY: &str = "The quick brown fox 0123456789 !@#$%";

/// Keyboard focus inside the font picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerFocus {
    List,
    Size,
}

/// CPU-rasterized preview of the highlighted font (shown through the image
/// overlay while the picker is open).
pub struct FontPreview {
    /// Cache key: (font path, title px).
    pub key: (String, u32),
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl FontPicker {
    pub(crate) fn new(mut all: Vec<FontEntry>, active: &str, size: u32) -> Self {
        all.insert(
            0,
            FontEntry {
                name: "System default (auto-detect)".to_string(),
                path: PathBuf::new(),
                mono: None,
            },
        );
        let mut p = Self {
            query: String::new(),
            all,
            results: Vec::new(),
            selected: 0,
            active: active.to_string(),
            focus: PickerFocus::List,
            size: size.clamp(6, 48),
            size_buf: None,
            orig_font: active.to_string(),
            orig_size: size.clamp(6, 48),
        };
        p.refilter();
        // Preselect the active font (when it is a real file) so its preview
        // shows immediately; auto-detect keeps the "system default" row.
        if !p.active.trim().is_empty()
            && let Some(i) = p.results.iter().position(|h| {
                !h.item.path.as_os_str().is_empty() && h.item.path.to_string_lossy() == p.active
            })
        {
            p.selected = i;
        }
        p
    }

    pub(crate) fn refilter(&mut self) {
        use fuzzy_matcher::FuzzyMatcher;
        use fuzzy_matcher::skim::SkimMatcherV2;
        let matcher = SkimMatcherV2::default();
        let q = self.query.trim();
        let mut hits: Vec<(i64, FontHit)> = if q.is_empty() {
            self.all
                .iter()
                .map(|f| {
                    (
                        0,
                        FontHit {
                            item: f.clone(),
                            indices: Vec::new(),
                            mono: f.mono,
                        },
                    )
                })
                .collect()
        } else {
            self.all
                .iter()
                .filter_map(|f| {
                    matcher.fuzzy_indices(&f.name, q).map(|(score, indices)| {
                        (
                            score,
                            FontHit {
                                item: f.clone(),
                                indices,
                                mono: f.mono,
                            },
                        )
                    })
                })
                .collect()
        };
        hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        self.results = hits.into_iter().map(|(_, h)| h).collect();
        self.selected = self.selected.min(self.results.len().saturating_sub(1));
    }

    /// Step the preview size (live-applied by the caller).
    pub(crate) fn nudge_size(&mut self, delta: i32) {
        let next = (self.size as i32 + delta).clamp(6, 48) as u32;
        if next != self.size {
            self.size = next;
            self.size_buf = None;
        }
    }

    /// Text for the size box: the live digits with a caret while focused,
    /// else the committed value.
    pub fn size_display(&self, focused: bool) -> String {
        match (&self.size_buf, focused) {
            (Some(buf), true) => format!("{buf}_"),
            _ => format!("{}", self.size),
        }
    }

    /// Type a size digit: first digit after focus/adjust replaces, the rest
    /// append (max two digits); out-of-range extras are ignored.
    pub(crate) fn push_digit(&mut self, d: char) {
        debug_assert!(d.is_ascii_digit());
        let mut buf = self.size_buf.take().unwrap_or_default();
        if buf.len() >= 2 {
            buf.clear();
        }
        buf.push(d);
        if let Ok(v) = buf.parse::<u32>() {
            let next = v.clamp(6, 48);
            self.size_buf = Some(buf);
            if next != self.size {
                self.size = next;
            }
        } else {
            self.size_buf = Some(buf);
        }
    }

    /// Backspace in the size box: drop a digit, or reset to the entry size
    /// when the buffer runs out.
    pub(crate) fn size_backspace(&mut self) {
        let mut buf = self.size_buf.take().unwrap_or_default();
        buf.pop();
        if buf.is_empty() {
            self.size_buf = None;
            if self.size != self.orig_size {
                self.size = self.orig_size;
            }
        } else if let Ok(v) = buf.parse::<u32>() {
            self.size_buf = Some(buf);
            let next = v.clamp(6, 48);
            if next != self.size {
                self.size = next;
            }
        } else {
            self.size_buf = Some(buf);
        }
    }

    /// Cache a monospace probe result on the matching entry. Entries (and
    /// their flags) survive refilters, so each font is probed at most once.
    fn cache_mono(&mut self, path: &std::path::Path, mono: bool) {
        if let Some(e) = self.all.iter_mut().find(|e| e.path == path) {
            e.mono = Some(mono);
        }
    }

    /// Probe monospace flags for results `[start, start+count)`. Called by
    /// the renderer before drawing rows: visible rows only, one parse per
    /// font ever (cached on the entry).
    pub(crate) fn probe_visible(&mut self, start: usize, count: usize) {
        let paths: Vec<std::path::PathBuf> = self
            .results
            .iter()
            .skip(start)
            .take(count)
            .filter(|h| h.mono.is_none() && !h.item.path.as_os_str().is_empty())
            .map(|h| h.item.path.clone())
            .collect();
        for path in paths {
            if let Ok(mono) = crate::font::is_monospaced(&path) {
                self.cache_mono(&path, mono);
            }
        }
        for hit in self.results.iter_mut().skip(start).take(count) {
            if hit.mono.is_none() {
                hit.mono = self
                    .all
                    .iter()
                    .find(|e| e.path == hit.item.path)
                    .and_then(|e| e.mono);
            }
        }
    }
}

impl PickerQuery for FontPicker {
    fn query_mut(&mut self) -> &mut String {
        &mut self.query
    }

    fn selected_mut(&mut self) -> &mut usize {
        &mut self.selected
    }

    fn result_len(&self) -> usize {
        self.results.len()
    }

    fn rebuild(&mut self) {
        self.refilter();
    }
}

/// Where the command form was opened from (controls what Enter writes and
/// where Esc returns).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormOrigin {
    /// Fresh save (ctrl+shift+r): Enter inserts into the database.
    New,
    /// Opened from the saved-command picker with ctrl+e:
    /// Enter updates the DB row, Esc returns to the picker.
    CommandPicker,
    /// Opened from the cheat.sh import picker with ctrl+e:
    /// Enter rewrites the pending row, Esc returns to the import picker.
    CheatPicker,
}

/// Two-field edit table for saving or editing a command (command text +
/// comment). Rendered as two labelled rows (Tab switches field, Enter
/// validates, Esc goes back).
pub struct CommandForm {
    pub command: TextArea<'static>,
    pub comment: TextArea<'static>,
    /// 0 = command, 1 = comment.
    pub field: usize,
    /// `Some(id)` when editing a saved DB row (Enter updates it in place).
    pub edit_id: Option<i64>,
    /// `Some(index)` when editing a pending cheat.sh row (Enter rewrites it
    /// in the import picker).
    pub edit_cheat: Option<usize>,
    /// Where this form came from.
    pub origin: FormOrigin,
}

impl CommandForm {
    pub(crate) fn new() -> Self {
        let mut command = TextArea::default();
        command.set_placeholder_text("e.g. git log --oneline -n {count}");
        command.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut comment = TextArea::default();
        comment.set_placeholder_text("what does it do?");
        comment.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        Self {
            command,
            comment,
            field: 0,
            edit_id: None,
            edit_cheat: None,
            origin: FormOrigin::New,
        }
    }

    /// Edit table prefilled from a saved row (tags and use counter are kept
    /// by the update path). Esc returns to the command picker.
    pub(crate) fn edit_command(item: &SavedCommand) -> Self {
        let mut form = Self::new();
        if !item.command.is_empty() {
            form.command.insert_str(&item.command);
        }
        if !item.comment.is_empty() {
            form.comment.insert_str(&item.comment);
        }
        form.edit_id = Some(item.id);
        form.origin = FormOrigin::CommandPicker;
        form
    }

    /// Edit table prefilled from a pending cheat.sh row at `index`. Enter
    /// rewrites that row in place; Esc returns to the import picker.
    pub(crate) fn edit_cheat(index: usize, entry: &crate::cheatsheet::CheatEntry) -> Self {
        let mut form = Self::new();
        if !entry.command.is_empty() {
            form.command.insert_str(&entry.command);
        }
        if !entry.comment.is_empty() {
            form.comment.insert_str(&entry.comment);
        }
        form.edit_cheat = Some(index);
        form.origin = FormOrigin::CheatPicker;
        form
    }

    pub fn command_text(&self) -> String {
        self.command.lines().join(" ").trim().to_string()
    }

    pub fn comment_text(&self) -> String {
        self.comment.lines().join(" ").trim().to_string()
    }

    pub(crate) fn active_mut(&mut self) -> &mut TextArea<'static> {
        if self.field == 0 {
            &mut self.command
        } else {
            &mut self.comment
        }
    }
}

/// One input per `{name}` placeholder before a saved command runs.
pub struct CommandArgs {
    pub id: i64,
    pub template: String,
    pub names: Vec<String>,
    pub fields: Vec<TextArea<'static>>,
    pub index: usize,
}

impl CommandArgs {
    pub(crate) fn new(id: i64, template: String) -> Self {
        let names = commands_db::placeholders(&template);
        let fields = names
            .iter()
            .map(|_| {
                let mut t = TextArea::default();
                t.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
                t
            })
            .collect();
        Self {
            id,
            template,
            names,
            fields,
            index: 0,
        }
    }

    pub(crate) fn values(&self) -> Vec<(String, String)> {
        self.names
            .iter()
            .cloned()
            .zip(
                self.fields
                    .iter()
                    .map(|f| f.lines().join(" ").trim().to_string()),
            )
            .collect()
    }
}

