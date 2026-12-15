//! Key representation, `config.toml` spec parsing, matching, PTY encoding.
//!
//! Backend-agnostic on purpose: [`from_winit`] converts window events into a
//! [`KeyPress`], and everything else (bindings, PTY bytes) works on that type.

use std::ops::{BitOr, BitOrAssign};

use winit::event::ElementState;
use winit::event::KeyEvent as WinitKeyEvent;
use winit::keyboard::{Key as WinitKey, NamedKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

// File order (§7-module-map §3): §2 `Mods`/`Key`/`KeyPress` types → §4
// `from_winit` entry → §5 binding parse/match → §7 PTY byte encoding helpers.

/// Modifier flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods(u8);

impl Mods {
    pub const CONTROL: Mods = Mods(1);
    pub const ALT: Mods = Mods(2);
    pub const SHIFT: Mods = Mods(4);
    pub const SUPER: Mods = Mods(8);

    /// No modifiers.
    pub const fn empty() -> Self {
        Mods(0)
    }

    /// Whether every flag in `other` is set here.
    pub const fn contains(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }

    /// Set every flag in `other`.
    pub fn insert(&mut self, other: Mods) {
        self.0 |= other.0;
    }

    /// Clear every flag in `other`.
    pub fn remove(&mut self, other: Mods) {
        self.0 &= !other.0;
    }

    /// Whether no flag is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for Mods {
    type Output = Mods;
    fn bitor(self, rhs: Mods) -> Mods {
        Mods(self.0 | rhs.0)
    }
}

impl BitOrAssign for Mods {
    fn bitor_assign(&mut self, rhs: Mods) {
        self.0 |= rhs.0;
    }
}

/// A logical key, independent of any windowing backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Space,
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Insert,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

/// Whether a key event is an initial press, an auto-repeat, or a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyKind {
    #[default]
    Press,
    Repeat,
    Release,
}

/// One key press: the key, its modifiers, and any text it produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPress {
    pub key: Key,
    pub mods: Mods,
    /// Text produced by the press (respects layout/shift); `None` for
    /// control combos and pure navigation keys.
    pub text: Option<String>,
    /// Press / auto-repeat / release.
    pub kind: KeyKind,
}

/// Parsed key binding: key plus required modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub key: Key,
    pub mods: Mods,
}

/// Parse `ctrl+shift+a`, `alt+enter`, `f5`, `esc`, `up`, `space`, `tab`, `a`.
pub fn parse(spec: &str) -> Option<Binding> {
    let spec = spec.trim().to_lowercase();
    if spec.is_empty() {
        return None;
    }
    let mut mods = Mods::empty();
    let mut key: Option<Key> = None;
    for part in spec.split('+') {
        let p = part.trim();
        match p {
            "ctrl" | "control" => mods |= Mods::CONTROL,
            "alt" => mods |= Mods::ALT,
            "shift" => mods |= Mods::SHIFT,
            "super" | "win" | "meta" => mods |= Mods::SUPER,
            "" => return None,
            other => {
                if key.is_some() {
                    return None;
                }
                key = Some(parse_key(other)?);
            }
        }
    }
    Some(Binding { key: key?, mods })
}

/// Single key token -> [`Key`].
pub(crate) fn parse_key(key: &str) -> Option<Key> {
    match key {
        "enter" | "return" => Some(Key::Enter),
        "esc" | "escape" => Some(Key::Esc),
        "tab" => Some(Key::Tab),
        "backtab" => Some(Key::BackTab),
        "backspace" => Some(Key::Backspace),
        "space" | "spacebar" => Some(Key::Space),
        "plus" | "add" => Some(Key::Char('+')),
        "minus" | "subtract" => Some(Key::Char('-')),
        "equals" | "equal" => Some(Key::Char('=')),
        "up" | "up_arrow" => Some(Key::Up),
        "down" | "down_arrow" => Some(Key::Down),
        "left" | "left_arrow" => Some(Key::Left),
        "right" | "right_arrow" => Some(Key::Right),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" | "pgup" => Some(Key::PageUp),
        "pagedown" | "pgdn" => Some(Key::PageDown),
        "insert" | "ins" => Some(Key::Insert),
        "delete" | "del" => Some(Key::Delete),
        // `f1`..`f24`; a bare `f` is the letter (it used to hit this arm and
        // fail to parse, so `ctrl+f` bindings silently never worked).
        s if s.len() > 1
            && s.starts_with('f')
            && s[1..].bytes().all(|b| b.is_ascii_digit()) =>
        {
            s[1..].parse::<u8>().ok().filter(|n| (1..=24).contains(n)).map(Key::F)
        }
        s if s.chars().count() == 1 => s.chars().next().map(Key::Char),
        _ => None,
    }
}

/// Match a press against any spec in a list (one action, many bindings).
pub fn matches_any(press: &KeyPress, specs: &[String]) -> bool {
    specs.iter().any(|s| matches(press, s))
}

/// Match a press against a spec string. SHIFT is ignored for character keys,
// since the character itself already carries the shift.
pub fn matches(press: &KeyPress, spec: &str) -> bool {
    let Some(b) = parse(spec) else { return false };
    // With ctrl held the OS may report either case (`b` vs `B`); the
    // binding means the same physical key either way.
    if press.mods.contains(Mods::CONTROL) || b.mods.contains(Mods::CONTROL) {
        if let (Key::Char(a), Key::Char(c)) = (press.key, b.key) {
            if !a.eq_ignore_ascii_case(&c) {
                return false;
            }
        } else if press.key != b.key {
            return false;
        }
    } else if press.key != b.key {
        return false;
    }
    let mut pm = press.mods;
    let mut bm = b.mods;
    // SHIFT is ignored for character keys because the character already carries
    // it (`ctrl+B` == `ctrl+b`). A spec that explicitly asks for SHIFT is an
    // exception, so `ctrl+r` and `ctrl+shift+r` stay distinct.
    if matches!(press.key, Key::Char(_) | Key::Space) && !bm.contains(Mods::SHIFT) {
        pm.remove(Mods::SHIFT);
        bm.remove(Mods::SHIFT);
    }
    // On Windows, Ctrl+Alt is AltGr and the platform may report the press
    // with ALT only (CONTROL dropped). For bindings that ask for both, treat
    // CONTROL as optional so `ctrl+alt+...` still matches.
    if bm.contains(Mods::CONTROL) && bm.contains(Mods::ALT) {
        pm.remove(Mods::CONTROL);
        bm.remove(Mods::CONTROL);
    }
    pm == bm
}

/// Encode a key press as bytes for the PTY child.
///
/// Navigation keys carry their modifiers using the xterm CSI form
/// (`ESC [ 1 ; <n> <final>`), so `ctrl+left`/`ctrl+right` move by word and
/// `shift+arrow` selects, as shells/readline expect. `ctrl+backspace` sends
/// `0x17` (kill word backward) and `ctrl+delete` the forward equivalent.
pub fn to_bytes(press: &KeyPress) -> Vec<u8> {
    let ctrl = press.mods.contains(Mods::CONTROL);
    let alt = press.mods.contains(Mods::ALT);
    let mut out = Vec::new();
    match press.key {
        Key::Enter => out.push(b'\r'),
        Key::Backspace => {
            if ctrl {
                out.push(0x17); // kill word backward
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(0x7f);
            }
        }
        Key::Tab => out.push(b'\t'),
        Key::BackTab => out.extend_from_slice(b"\x1b[Z"),
        Key::Esc => out.push(0x1b),
        // CSI navigation keys, modifier-aware.
        Key::Up => csi(b'A', press.mods, &mut out),
        Key::Down => csi(b'B', press.mods, &mut out),
        Key::Right => csi(b'C', press.mods, &mut out),
        Key::Left => csi(b'D', press.mods, &mut out),
        Key::Home => csi(b'H', press.mods, &mut out),
        Key::End => csi(b'F', press.mods, &mut out),
        Key::PageUp => csi_tilde(5, press.mods, &mut out),
        Key::PageDown => csi_tilde(6, press.mods, &mut out),
        Key::Insert => csi_tilde(2, press.mods, &mut out),
        Key::Delete => csi_tilde(3, press.mods, &mut out),
        Key::F(n) => encode_function_key(n, press.mods, &mut out),
        Key::Char(c) => {
            if alt {
                out.push(0x1b);
            }
            encode_char(c, ctrl, alt, press.text.as_deref(), &mut out);
        }
        Key::Space => {
            if alt {
                out.push(0x1b);
            }
            encode_char(' ', ctrl, alt, press.text.as_deref(), &mut out);
        }
    }
    out
}

/// xterm function-key encoding. F1-F4 are `SS3 P..S` (`CSI 1 ; <mod> P..S`
/// with modifiers); F5-F20 are `CSI <code> ~` with the historic gaps in the
/// code sequence (there is no 16, 22, 27 or 30). `ESC [ <n> ~` with the raw key
/// number is *not* F<n>: it is Home/Insert/Delete/End/PageUp/PageDown.
fn encode_function_key(n: u8, mods: Mods, out: &mut Vec<u8>) {
    const TILDE_CODES: [u8; 16] = [15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34];
    match n {
        1..=4 => {
            let final_byte = b'P' + (n - 1);
            if modifier_param(mods) == 1 {
                out.extend_from_slice(&[0x1b, b'O', final_byte]);
            } else {
                csi(final_byte, mods, out);
            }
        }
        5..=20 => csi_tilde(TILDE_CODES[usize::from(n - 5)], mods, out),
        // F21-F24 have no widely agreed encoding; send nothing rather than
        // another key's sequence.
        _ => {}
    }
}

/// Encode a press for the child, honouring the screen's DECCKM state.
///
/// With application cursor keys enabled (`ESC [ ? 1 h`, what vim/less/fzf
/// send on startup) an *unmodified* cursor key is `ESC O <final>`, not
/// `ESC [ <final>`. Modifiers keep the CSI form in both modes.
pub fn to_bytes_in_mode(press: &KeyPress, application_cursor: bool) -> Vec<u8> {
    if application_cursor && modifier_param(press.mods) == 1 {
        let final_byte = match press.key {
            Key::Up => b'A',
            Key::Down => b'B',
            Key::Right => b'C',
            Key::Left => b'D',
            Key::Home => b'H',
            Key::End => b'F',
            _ => return to_bytes(press),
        };
        return vec![0x1b, b'O', final_byte];
    }
    to_bytes(press)
}

/// xterm modifier parameter: 1 + shift*1 + alt*2 + ctrl*4 + super*8.
fn modifier_param(m: Mods) -> u8 {
    let mut n = 1u8;
    if m.contains(Mods::SHIFT) {
        n += 1;
    }
    if m.contains(Mods::ALT) {
        n += 2;
    }
    if m.contains(Mods::CONTROL) {
        n += 4;
    }
    if m.contains(Mods::SUPER) {
        n += 8;
    }
    n
}

/// `ESC [ <final>` or `ESC [ 1 ; <mod> <final>` when modifiers are held.
fn csi(final_byte: u8, mods: Mods, out: &mut Vec<u8>) {
    let p = modifier_param(mods);
    if p == 1 {
        out.extend_from_slice(&[0x1b, b'[', final_byte]);
    } else {
        out.extend_from_slice(format!("\x1b[1;{p}").as_bytes());
        out.push(final_byte);
    }
}

/// `ESC [ <n> ~` or `ESC [ <n> ; <mod> ~` when modifiers are held.
fn csi_tilde(n: u8, mods: Mods, out: &mut Vec<u8>) {
    let p = modifier_param(mods);
    if p == 1 {
        out.extend_from_slice(format!("\x1b[{n}~").as_bytes());
    } else {
        out.extend_from_slice(format!("\x1b[{n};{p}~").as_bytes());
    }
}

/// Encode a printable key, honouring control bytes and produced text.
fn encode_char(c: char, ctrl: bool, alt: bool, text: Option<&str>, out: &mut Vec<u8>) {
    if ctrl && !alt {
        // Already a C0 control byte (e.g. reported verbatim): pass through.
        if (c as u32) < 0x20 {
            out.push(c as u8);
            return;
        }
        if let Some(b) = ctrl_byte(c) {
            out.push(b);
            return;
        }
    }
    match text {
        Some(t) if !t.is_empty() => out.extend_from_slice(t.as_bytes()),
        _ => {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
}

/// `ctrl+a` -> 0x01 ... `ctrl+z` -> 0x1a; `ctrl+space` -> 0x00.
pub(crate) fn ctrl_byte(c: char) -> Option<u8> {
    match c {
        ' ' => Some(0x00),
        'a'..='z' => Some((c as u8) - b'a' + 1),
        'A'..='Z' => Some((c as u8) - b'A' + 1),
        '[' | '{' => Some(0x1b),
        '\\' | '|' => Some(0x1c),
        ']' | '}' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '-' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

/// Encode one key event in ConPTY's `win32-input-mode`
/// (`CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`).
///
/// ConPTY always asks the terminal to switch into this mode at startup
/// (`CSI ? 9001 h`); honouring it is what gives the hosted console app real
/// key-down/key-up timing (a plain VT encoding only ever delivers the press,
/// so apps can never observe a held key -- which is why sliders in `osutty`
/// misbehave). Virtual key codes come from the OS keyboard layout; scan codes
/// are derived from them.
#[cfg(windows)]
pub fn to_win32_bytes(press: &KeyPress) -> Vec<u8> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW};
    let vk = virtual_key(press);
    if vk == 0 {
        return Vec::new();
    }
    let sc = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 };
    let uc = unicode_char(press);
    // Navigation/editing keys sit on the "enhanced" keyboard half; the bit
    // lets ConPTY tell them apart from their numeric-keypad twins.
    let enhanced = matches!(
        press.key,
        Key::Up | Key::Down | Key::Left | Key::Right | Key::Home | Key::End
            | Key::PageUp | Key::PageDown | Key::Insert | Key::Delete
    );
    let cs = control_key_state(press.mods) | if enhanced { 0x0100 } else { 0 };
    let kd = u8::from(press.kind != KeyKind::Release);
    format!("\x1b[{vk};{sc};{uc};{kd};{cs};1_").into_bytes()
}

/// Windows virtual key code for a press (0 when unknown).
#[cfg(windows)]
fn virtual_key(press: &KeyPress) -> u16 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW;
    if let Key::Char(c) = press.key {
        let u = c as u32;
        if u > 0xFFFF {
            return 0;
        }
        let r = unsafe { VkKeyScanW(u as u16) };
        return if r == -1 { 0 } else { (r as u16) & 0xFF };
    }
    match press.key {
        Key::Space => 0x20,
        Key::Enter => 0x0D,
        Key::Esc => 0x1B,
        Key::Tab | Key::BackTab => 0x09,
        Key::Backspace => 0x08,
        Key::Delete => 0x2E,
        Key::Insert => 0x2D,
        Key::Up => 0x26,
        Key::Down => 0x28,
        Key::Left => 0x25,
        Key::Right => 0x27,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::F(n) => 0x70 + (n as u16).saturating_sub(1),
        Key::Char(_) => 0,
    }
}

/// UTF-16 code unit carried by the event (the produced text, else the key's
/// natural character); 0 for pure navigation keys.
#[cfg(windows)]
fn unicode_char(press: &KeyPress) -> u16 {
    // A win32 KEY_EVENT_RECORD for Ctrl+<letter> carries the *control
    // character* (Ctrl+P -> 0x10), not the base letter. ConPTY translates the
    // record straight back to VT, so sending 'p' here makes a hosted TUI see a
    // plain 'p' instead of Ctrl+P.
    if press.mods.contains(Mods::CONTROL) {
        return match press.key {
            Key::Char(c) => ctrl_byte(c).map(u16::from).unwrap_or(0),
            _ => 0,
        };
    }
    if let Some(ch) = press.text.as_deref().and_then(|t| t.chars().next()) {
        let mut buf = [0u16; 2];
        return ch.encode_utf16(&mut buf)[0];
    }
    match press.key {
        Key::Space => 0x20,
        Key::Enter => 0x0D,
        Key::Esc => 0x1B,
        Key::Tab | Key::BackTab => 0x09,
        Key::Backspace => 0x08,
        Key::Char(c) if (c as u32) < 0x10000 => c as u16,
        _ => 0,
    }
}

/// `dwControlKeyState` bits (left-hand variants; the hosted app cannot tell
/// sides apart from a winit event). SHIFT / CTRL / ALT.
#[cfg(windows)]
fn control_key_state(mods: Mods) -> u32 {
    let mut cs = 0u32;
    if mods.contains(Mods::SHIFT) {
        cs |= 0x0010;
    }
    if mods.contains(Mods::CONTROL) {
        cs |= 0x0008;
    }
    if mods.contains(Mods::ALT) {
        cs |= 0x0002;
    }
    cs
}

/// Whether a named key + modifiers is an OS shortcut that must never reach
/// the shell. Alt+Tab is the window-switch combo: Windows delivers the Tab
/// press to the app before stealing focus, and the stray `\t` would land in
/// the shell's input line.
pub(crate) fn is_os_shortcut(key: &WinitKey, mods: Mods) -> bool {
    matches!(key, WinitKey::Named(NamedKey::Tab)) && mods.contains(Mods::ALT)
}

/// Whether a key event is a lone dead key (a combining accent such as
/// `` ` `` on a US-International layout). Such a press produces no text and
/// winit reports it as `Unidentified`; re-emitting the accent's *base*
/// character would make a double press (dead key + its combining key) send
/// two characters instead of the one the OS composed. AltGr combos carry
/// ALT/CONTROL and keep their modifier-free fallback, so this only fires for
/// a bare accent key.
pub(crate) fn is_dead_key(logical: &WinitKey, text: Option<&str>, mods: Mods) -> bool {
    text.is_none()
        && !mods.contains(Mods::CONTROL)
        && !mods.contains(Mods::ALT)
        && matches!(logical, WinitKey::Unidentified(_))
}

/// Choose the key to classify. Windows reports Alt/AltGr+letter combos as
/// `Unidentified` on layouts with no mapping for that Alt level (e.g.
/// Ctrl+Alt+Shift+S on an AltGr layout). The modifier-free layout character is
/// still available in `without_modifiers`, so use it as a fallback instead of
/// dropping the press; a resolvable logical key (including a real AltGr
/// character) always wins.
pub(crate) fn resolve_logical(logical: &WinitKey, without_modifiers: &WinitKey) -> WinitKey {
    match logical {
        WinitKey::Unidentified(_) => without_modifiers.clone(),
        other => other.clone(),
    }
}

/// Convert a winit key event into a [`KeyPress`], using `mods` tracked from
/// `WindowEvent::ModifiersChanged`.
pub fn from_winit(ev: &WinitKeyEvent, mods: Mods) -> Option<KeyPress> {
    if is_os_shortcut(&ev.logical_key, mods) {
        return None;
    }
    if is_dead_key(&ev.logical_key, ev.text.as_deref(), mods) {
        return None;
    }
    let mut mods = mods;
    let logical = resolve_logical(&ev.logical_key, &ev.key_without_modifiers());
    let key = match &logical {
        WinitKey::Named(named) => match named {
            NamedKey::Enter => Key::Enter,
            NamedKey::Escape => Key::Esc,
            NamedKey::Tab if mods.contains(Mods::ALT) => return None,
            NamedKey::Tab if mods.contains(Mods::SHIFT) => Key::BackTab,
            NamedKey::Tab => Key::Tab,
            NamedKey::Backspace => Key::Backspace,
            NamedKey::Delete => Key::Delete,
            NamedKey::Insert => Key::Insert,
            NamedKey::ArrowUp => Key::Up,
            NamedKey::ArrowDown => Key::Down,
            NamedKey::ArrowLeft => Key::Left,
            NamedKey::ArrowRight => Key::Right,
            NamedKey::Home => Key::Home,
            NamedKey::End => Key::End,
            NamedKey::PageUp => Key::PageUp,
            NamedKey::PageDown => Key::PageDown,
            NamedKey::Space => Key::Space,
            NamedKey::F1 => Key::F(1),
            NamedKey::F2 => Key::F(2),
            NamedKey::F3 => Key::F(3),
            NamedKey::F4 => Key::F(4),
            NamedKey::F5 => Key::F(5),
            NamedKey::F6 => Key::F(6),
            NamedKey::F7 => Key::F(7),
            NamedKey::F8 => Key::F(8),
            NamedKey::F9 => Key::F(9),
            NamedKey::F10 => Key::F(10),
            NamedKey::F11 => Key::F(11),
            NamedKey::F12 => Key::F(12),
            NamedKey::F13 => Key::F(13),
            NamedKey::F14 => Key::F(14),
            NamedKey::F15 => Key::F(15),
            NamedKey::F16 => Key::F(16),
            NamedKey::F17 => Key::F(17),
            NamedKey::F18 => Key::F(18),
            NamedKey::F19 => Key::F(19),
            NamedKey::F20 => Key::F(20),
            NamedKey::F21 => Key::F(21),
            NamedKey::F22 => Key::F(22),
            NamedKey::F23 => Key::F(23),
            NamedKey::F24 => Key::F(24),
            _ => return None,
        },
        WinitKey::Character(s) => {
            let c = s.chars().next()?;
            let (k, m) = classify_char(c, mods)?;
            mods = m;
            k
        },
        _ => return None,
    };
    let text = ev.text.as_ref().map(|t| t.to_string());
    let kind = match ev.state {
        ElementState::Pressed if ev.repeat => KeyKind::Repeat,
        ElementState::Pressed => KeyKind::Press,
        ElementState::Released => KeyKind::Release,
    };
    Some(KeyPress {
        key,
        mods,
        text,
        kind,
    })
}

/// Map a character produced by the platform to a key + modifiers.
///
/// Handles two platform quirks: `ctrl+letter` delivered as a C0 control
/// character (with or without the CONTROL flag), and space delivered as a
/// regular character. Returns `None` for nothing usable.
pub(crate) fn classify_char(c: char, mods: Mods) -> Option<(Key, Mods)> {
    if c == ' ' {
        return Some((Key::Space, mods));
    }
    if (c as u32) < 0x20 {
        let mut cmods = mods;
        cmods.insert(Mods::CONTROL);
        let key = match c {
            '\0' => Key::Space,
            '\t' => Key::Tab,
            '\r' => Key::Enter,
            '\u{1b}' => Key::Esc,
            '\u{8}' | '\u{7f}' => Key::Backspace,
            _ => Key::Char(control_to_letter(c)),
        };
        return Some((key, cmods));
    }
    if mods.contains(Mods::CONTROL) {
        return Some((Key::Char(control_to_letter(c)), mods));
    }
    Some((Key::Char(c), mods))
}

/// Map a C0 control character to its letter (`U+000F` -> `o`), so bindings
/// match no matter which representation the platform reports. Passes other
/// characters through unchanged.
pub(crate) fn control_to_letter(c: char) -> char {
    let n = c as u32;
    if (0x01..=0x1a).contains(&n) {
        char::from_u32(n + 0x60).unwrap_or(c)
    } else {
        c
    }
}


