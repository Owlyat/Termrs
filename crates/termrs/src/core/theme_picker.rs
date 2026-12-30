//! Theme color editor state: one RGB slider picker per `[theme]` color.

use tui_rgb_picker::ColorPicker;

use crate::config::{Theme, ThemeColors};
use crate::keys::{Key, KeyPress, Mods};

/// Edited `[theme]` keys, in the order shown.
pub const FIELDS: [&str; 4] = ["foreground", "background", "cursor", "accent"];

/// Fields from this index on may be left empty (automatic color).
const FIRST_OPTIONAL: usize = 2;

/// What a key press asked of the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeAction {
    None,
    Save,
    Cancel,
}

pub struct ThemePicker {
    pub field: usize,
    pub pickers: [ColorPicker; 4],
    /// False for an optional color left on automatic.
    pub set: [bool; 4],
    /// Only changed keys are written, so untouched ones keep their spelling.
    changed: [bool; 4],
}

impl ThemePicker {
    pub fn new(theme: ThemeColors) -> Self {
        let cursor = theme.cursor.unwrap_or(theme.fg);
        let accent = theme.accent.unwrap_or([255, 255, 0]);
        Self {
            field: 0,
            pickers: [theme.fg, theme.bg, cursor, accent].map(ColorPicker::new),
            set: [true, true, theme.cursor.is_some(), theme.accent.is_some()],
            changed: [false; 4],
        }
    }

    pub fn rgb(&self, field: usize) -> [u8; 3] {
        self.pickers[field].rgb()
    }

    /// Write the changed colors into `theme`.
    pub fn apply(&self, theme: &mut Theme) {
        let slots = [
            &mut theme.foreground,
            &mut theme.background,
            &mut theme.cursor,
            &mut theme.accent,
        ];
        for (i, slot) in slots.into_iter().enumerate() {
            if self.changed[i] {
                *slot = if self.set[i] {
                    self.pickers[i].hex().to_ascii_lowercase()
                } else {
                    String::new()
                };
            }
        }
    }

    pub fn handle_key(&mut self, ev: &KeyPress) -> ThemeAction {
        let big = ev.mods.contains(Mods::CONTROL) || ev.mods.contains(Mods::SHIFT);
        let step = if big { 16 } else { 1 };
        let i = self.field;
        match ev.key {
            Key::Esc => return ThemeAction::Cancel,
            Key::Enter => return ThemeAction::Save,
            Key::Tab if !ev.mods.contains(Mods::SHIFT) => self.field = (i + 1) % FIELDS.len(),
            Key::Tab | Key::BackTab => self.field = (i + FIELDS.len() - 1) % FIELDS.len(),
            Key::Up | Key::Char('k') => self.pickers[i].focus_prev_channel(),
            Key::Down | Key::Char('j') => self.pickers[i].focus_next_channel(),
            Key::Left | Key::Char('h') => self.edit(|p| p.adjust(-step)),
            Key::Right | Key::Char('l') => self.edit(|p| p.adjust(step)),
            Key::PageDown => self.edit(|p| p.adjust(-16)),
            Key::PageUp => self.edit(|p| p.adjust(16)),
            Key::Char(c) if c.is_ascii_digit() => self.edit(|p| p.type_digit(c)),
            Key::Backspace => self.edit(ColorPicker::backspace),
            Key::Delete if i >= FIRST_OPTIONAL => {
                self.set[i] = false;
                self.changed[i] = true;
            }
            _ => {}
        }
        ThemeAction::None
    }

    fn edit(&mut self, change: impl FnOnce(&mut ColorPicker)) {
        change(&mut self.pickers[self.field]);
        self.set[self.field] = true;
        self.changed[self.field] = true;
    }
}
