//! Zero-dependency hotkey specification parsing, cross-platform keycode tables (Win32 VK /
//! macOS Carbon `kVK_*` / X11 `XK_*`), X11 keymap bit operations, EWMH parsers, timezone offset
//! parsing, and Wayland environment detection.

use std::sync::OnceLock;

use clipboardx_model::OsKind;

use crate::types::{ScreenRect, WindowResizeEdge};

/// Paste key chord chosen for the active foreground application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PasteShortcut {
    /// Standard OS paste chord (`Ctrl+V` on Windows/Linux, `Cmd+V` on macOS).
    PrimaryV,
    /// Terminal emulator paste chord (`Ctrl+Shift+V` on Windows/Linux).
    CtrlShiftV,
}

const CTRL_SHIFT_V_TERMINAL_APPS: &[&str] = &[
    "alacritty",
    "kitty",
    "wezterm",
    "wezterm-gui",
    "konsole",
    "gnome-terminal",
    "gnome-terminal-server",
    "foot",
    "footclient",
    "ghostty",
    "tilix",
    "terminator",
    "xfce4-terminal",
    "urxvt",
    "rxvt",
    "rxvt-unicode",
    "xterm",
    "st",
    "mintty",
    "sakura",
    "guake",
    "tilda",
    "yakuake",
    "lxterminal",
    "mate-terminal",
    "qterminal",
    "roxterm",
    "hyper",
    "tabby",
    "rio",
    "contour",
];

fn normalize_app_identifier(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let leaf = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase();
    for suffix in [".exe", ".bin", ".appimage"] {
        if let Some(stem) = leaf.strip_suffix(suffix) {
            return stem.to_owned();
        }
    }
    leaf
}

/// Selects the native paste shortcut for `app_name` on the given operating system.
///
/// On Windows and Linux, standalone terminal emulators intercept `Ctrl+V` as a control character
/// and expect `Ctrl+Shift+V`. On macOS (where `Cmd+V` is universal) and for ordinary apps,
/// VS Code, and Windows Terminal, this returns [`PasteShortcut::PrimaryV`].
pub fn preferred_paste_shortcut_for_app(os: OsKind, app_name: &str) -> PasteShortcut {
    if os.is_macos() {
        return PasteShortcut::PrimaryV;
    }
    let normalized = normalize_app_identifier(app_name);
    if normalized.is_empty() {
        return PasteShortcut::PrimaryV;
    }
    let matches_direct = CTRL_SHIFT_V_TERMINAL_APPS.contains(&normalized.as_str());
    let matches_rdns_tail = normalized
        .rsplit('.')
        .next()
        .is_some_and(|tail| CTRL_SHIFT_V_TERMINAL_APPS.contains(&tail));
    if matches_direct || matches_rdns_tail {
        PasteShortcut::CtrlShiftV
    } else {
        PasteShortcut::PrimaryV
    }
}

/// Common macOS Carbon virtual keycode constants (`kVK_*`).
pub const MACOS_VK_ANSI_V: u16 = 0x09;
pub const MACOS_VK_RETURN: u16 = 0x24;
pub const MACOS_VK_TAB: u16 = 0x30;
pub const MACOS_VK_SPACE: u16 = 0x31;
pub const MACOS_VK_ESCAPE: u16 = 0x35;

/// Common X11 modifier KeySym constants (`XK_*`).
pub const XK_SHIFT_L: u64 = 0xFFE1;
pub const XK_SHIFT_R: u64 = 0xFFE2;
pub const XK_CONTROL_L: u64 = 0xFFE3;
pub const XK_CONTROL_R: u64 = 0xFFE4;
pub const XK_ALT_L: u64 = 0xFFE9;
pub const XK_ALT_R: u64 = 0xFFEA;
pub const XK_SUPER_L: u64 = 0xFFEB;
pub const XK_SUPER_R: u64 = 0xFFEC;

/// Modifier bit-set extracted from a human-readable hotkey specification (e.g. `"Ctrl+Shift+V"`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// `Win` on Windows, `Cmd` on macOS, `Super` / `Meta` on Linux.
    pub meta: bool,
}

impl HotkeyModifiers {
    /// Returns `true` when no modifier keys are set.
    pub const fn is_empty(self) -> bool {
        !self.ctrl && !self.alt && !self.shift && !self.meta
    }

    /// Returns `true` when at least one primary shortcut modifier (`Ctrl`, `Alt`, or `Win`/`Cmd`) is set.
    pub const fn has_primary(self) -> bool {
        self.ctrl || self.alt || self.meta
    }
}

/// Platform-neutral canonical main key codes supported by ClipboardX global hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CanonicalKey {
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Space,
    Tab,
    Enter,
    Backspace,
    Escape,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Backslash,
    Backquote,
    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Semicolon,
    Quote,
    Comma,
    Period,
    Slash,
}

impl CanonicalKey {
    /// Parses a trimmed key token (case-insensitive) into a [`CanonicalKey`].
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_uppercase().as_str() {
            "A" | "KEYA" => Some(Self::KeyA),
            "B" | "KEYB" => Some(Self::KeyB),
            "C" | "KEYC" => Some(Self::KeyC),
            "D" | "KEYD" => Some(Self::KeyD),
            "E" | "KEYE" => Some(Self::KeyE),
            "F" | "KEYF" => Some(Self::KeyF),
            "G" | "KEYG" => Some(Self::KeyG),
            "H" | "KEYH" => Some(Self::KeyH),
            "I" | "KEYI" => Some(Self::KeyI),
            "J" | "KEYJ" => Some(Self::KeyJ),
            "K" | "KEYK" => Some(Self::KeyK),
            "L" | "KEYL" => Some(Self::KeyL),
            "M" | "KEYM" => Some(Self::KeyM),
            "N" | "KEYN" => Some(Self::KeyN),
            "O" | "KEYO" => Some(Self::KeyO),
            "P" | "KEYP" => Some(Self::KeyP),
            "Q" | "KEYQ" => Some(Self::KeyQ),
            "R" | "KEYR" => Some(Self::KeyR),
            "S" | "KEYS" => Some(Self::KeyS),
            "T" | "KEYT" => Some(Self::KeyT),
            "U" | "KEYU" => Some(Self::KeyU),
            "V" | "KEYV" => Some(Self::KeyV),
            "W" | "KEYW" => Some(Self::KeyW),
            "X" | "KEYX" => Some(Self::KeyX),
            "Y" | "KEYY" => Some(Self::KeyY),
            "Z" | "KEYZ" => Some(Self::KeyZ),
            "0" | "DIGIT0" => Some(Self::Digit0),
            "1" | "DIGIT1" => Some(Self::Digit1),
            "2" | "DIGIT2" => Some(Self::Digit2),
            "3" | "DIGIT3" => Some(Self::Digit3),
            "4" | "DIGIT4" => Some(Self::Digit4),
            "5" | "DIGIT5" => Some(Self::Digit5),
            "6" | "DIGIT6" => Some(Self::Digit6),
            "7" | "DIGIT7" => Some(Self::Digit7),
            "8" | "DIGIT8" => Some(Self::Digit8),
            "9" | "DIGIT9" => Some(Self::Digit9),
            "F1" => Some(Self::F1),
            "F2" => Some(Self::F2),
            "F3" => Some(Self::F3),
            "F4" => Some(Self::F4),
            "F5" => Some(Self::F5),
            "F6" => Some(Self::F6),
            "F7" => Some(Self::F7),
            "F8" => Some(Self::F8),
            "F9" => Some(Self::F9),
            "F10" => Some(Self::F10),
            "F11" => Some(Self::F11),
            "F12" => Some(Self::F12),
            "SPACE" => Some(Self::Space),
            "TAB" => Some(Self::Tab),
            "ENTER" | "RETURN" => Some(Self::Enter),
            "BACKSPACE" => Some(Self::Backspace),
            "ESC" | "ESCAPE" => Some(Self::Escape),
            "INSERT" => Some(Self::Insert),
            "DELETE" => Some(Self::Delete),
            "HOME" => Some(Self::Home),
            "END" => Some(Self::End),
            "PAGEUP" => Some(Self::PageUp),
            "PAGEDOWN" => Some(Self::PageDown),
            "UP" | "ARROWUP" => Some(Self::ArrowUp),
            "DOWN" | "ARROWDOWN" => Some(Self::ArrowDown),
            "LEFT" | "ARROWLEFT" => Some(Self::ArrowLeft),
            "RIGHT" | "ARROWRIGHT" => Some(Self::ArrowRight),
            "\\" | "BACKSLASH" => Some(Self::Backslash),
            "`" | "BACKQUOTE" => Some(Self::Backquote),
            "-" | "MINUS" => Some(Self::Minus),
            "=" | "EQUAL" => Some(Self::Equal),
            "[" | "BRACKETLEFT" => Some(Self::BracketLeft),
            "]" | "BRACKETRIGHT" => Some(Self::BracketRight),
            ";" | "SEMICOLON" => Some(Self::Semicolon),
            "'" | "QUOTE" => Some(Self::Quote),
            "," | "COMMA" => Some(Self::Comma),
            "." | "PERIOD" => Some(Self::Period),
            "/" | "SLASH" => Some(Self::Slash),
            _ => None,
        }
    }
}

/// Parsed hotkey specification holding normalized modifiers and canonical trigger key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParsedHotkeySpec {
    pub modifiers: HotkeyModifiers,
    pub key: CanonicalKey,
}

/// Splits a hotkey specification string (e.g. `"Ctrl+Alt+V"`, `"Cmd+Shift+\\"`) into its modifier
/// flags and the last non-modifier raw key token.
pub fn split_hotkey_spec(spec: &str) -> (HotkeyModifiers, Option<&str>) {
    let mut modifiers = HotkeyModifiers::default();
    let mut main_token = None;

    for raw in spec.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        match token.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => modifiers.ctrl = true,
            "ALT" | "OPTION" => modifiers.alt = true,
            "SHIFT" => modifiers.shift = true,
            "CMD" | "COMMAND" | "META" | "SUPER" | "WIN" => modifiers.meta = true,
            _ => main_token = Some(token),
        }
    }

    (modifiers, main_token)
}

/// Parses a hotkey specification string into strongly typed modifiers and [`CanonicalKey`].
pub fn parse_hotkey_spec(spec: &str) -> Option<ParsedHotkeySpec> {
    let (modifiers, token) = split_hotkey_spec(spec);
    let key = CanonicalKey::parse(token?)?;
    Some(ParsedHotkeySpec { modifiers, key })
}

/// Maps a [`CanonicalKey`] to its standard Win32 virtual-key code (`VK_*`).
pub const fn windows_vk_for_key(key: CanonicalKey) -> u32 {
    match key {
        CanonicalKey::KeyA => 0x41,
        CanonicalKey::KeyB => 0x42,
        CanonicalKey::KeyC => 0x43,
        CanonicalKey::KeyD => 0x44,
        CanonicalKey::KeyE => 0x45,
        CanonicalKey::KeyF => 0x46,
        CanonicalKey::KeyG => 0x47,
        CanonicalKey::KeyH => 0x48,
        CanonicalKey::KeyI => 0x49,
        CanonicalKey::KeyJ => 0x4A,
        CanonicalKey::KeyK => 0x4B,
        CanonicalKey::KeyL => 0x4C,
        CanonicalKey::KeyM => 0x4D,
        CanonicalKey::KeyN => 0x4E,
        CanonicalKey::KeyO => 0x4F,
        CanonicalKey::KeyP => 0x50,
        CanonicalKey::KeyQ => 0x51,
        CanonicalKey::KeyR => 0x52,
        CanonicalKey::KeyS => 0x53,
        CanonicalKey::KeyT => 0x54,
        CanonicalKey::KeyU => 0x55,
        CanonicalKey::KeyV => 0x56,
        CanonicalKey::KeyW => 0x57,
        CanonicalKey::KeyX => 0x58,
        CanonicalKey::KeyY => 0x59,
        CanonicalKey::KeyZ => 0x5A,
        CanonicalKey::Digit0 => 0x30,
        CanonicalKey::Digit1 => 0x31,
        CanonicalKey::Digit2 => 0x32,
        CanonicalKey::Digit3 => 0x33,
        CanonicalKey::Digit4 => 0x34,
        CanonicalKey::Digit5 => 0x35,
        CanonicalKey::Digit6 => 0x36,
        CanonicalKey::Digit7 => 0x37,
        CanonicalKey::Digit8 => 0x38,
        CanonicalKey::Digit9 => 0x39,
        CanonicalKey::F1 => 0x70,
        CanonicalKey::F2 => 0x71,
        CanonicalKey::F3 => 0x72,
        CanonicalKey::F4 => 0x73,
        CanonicalKey::F5 => 0x74,
        CanonicalKey::F6 => 0x75,
        CanonicalKey::F7 => 0x76,
        CanonicalKey::F8 => 0x77,
        CanonicalKey::F9 => 0x78,
        CanonicalKey::F10 => 0x79,
        CanonicalKey::F11 => 0x7A,
        CanonicalKey::F12 => 0x7B,
        CanonicalKey::Space => 0x20,
        CanonicalKey::Tab => 0x09,
        CanonicalKey::Enter => 0x0D,
        CanonicalKey::Backspace => 0x08,
        CanonicalKey::Escape => 0x1B,
        CanonicalKey::Insert => 0x2D,
        CanonicalKey::Delete => 0x2E,
        CanonicalKey::Home => 0x24,
        CanonicalKey::End => 0x23,
        CanonicalKey::PageUp => 0x21,
        CanonicalKey::PageDown => 0x22,
        CanonicalKey::ArrowUp => 0x26,
        CanonicalKey::ArrowDown => 0x28,
        CanonicalKey::ArrowLeft => 0x25,
        CanonicalKey::ArrowRight => 0x27,
        CanonicalKey::Backslash => 0xDC,
        CanonicalKey::Backquote => 0xC0,
        CanonicalKey::Minus => 0xBD,
        CanonicalKey::Equal => 0xBB,
        CanonicalKey::BracketLeft => 0xDB,
        CanonicalKey::BracketRight => 0xDD,
        CanonicalKey::Semicolon => 0xBA,
        CanonicalKey::Quote => 0xDE,
        CanonicalKey::Comma => 0xBC,
        CanonicalKey::Period => 0xBE,
        CanonicalKey::Slash => 0xBF,
    }
}

/// Maps a [`CanonicalKey`] to its macOS Carbon virtual keycode (`kVK_*`).
pub const fn macos_virtual_keycode(key: CanonicalKey) -> Option<u16> {
    match key {
        CanonicalKey::KeyA => Some(0x00),
        CanonicalKey::KeyS => Some(0x01),
        CanonicalKey::KeyD => Some(0x02),
        CanonicalKey::KeyF => Some(0x03),
        CanonicalKey::KeyH => Some(0x04),
        CanonicalKey::KeyG => Some(0x05),
        CanonicalKey::KeyZ => Some(0x06),
        CanonicalKey::KeyX => Some(0x07),
        CanonicalKey::KeyC => Some(0x08),
        CanonicalKey::KeyV => Some(MACOS_VK_ANSI_V),
        CanonicalKey::KeyB => Some(0x0B),
        CanonicalKey::KeyQ => Some(0x0C),
        CanonicalKey::KeyW => Some(0x0D),
        CanonicalKey::KeyE => Some(0x0E),
        CanonicalKey::KeyR => Some(0x0F),
        CanonicalKey::KeyY => Some(0x10),
        CanonicalKey::KeyT => Some(0x11),
        CanonicalKey::Digit1 => Some(0x12),
        CanonicalKey::Digit2 => Some(0x13),
        CanonicalKey::Digit3 => Some(0x14),
        CanonicalKey::Digit4 => Some(0x15),
        CanonicalKey::Digit6 => Some(0x16),
        CanonicalKey::Digit5 => Some(0x17),
        CanonicalKey::Equal => Some(0x18),
        CanonicalKey::Digit9 => Some(0x19),
        CanonicalKey::Digit7 => Some(0x1A),
        CanonicalKey::Minus => Some(0x1B),
        CanonicalKey::Digit8 => Some(0x1C),
        CanonicalKey::Digit0 => Some(0x1D),
        CanonicalKey::BracketRight => Some(0x1E),
        CanonicalKey::KeyO => Some(0x1F),
        CanonicalKey::KeyU => Some(0x20),
        CanonicalKey::BracketLeft => Some(0x21),
        CanonicalKey::KeyI => Some(0x22),
        CanonicalKey::KeyP => Some(0x23),
        CanonicalKey::Enter => Some(MACOS_VK_RETURN),
        CanonicalKey::KeyL => Some(0x25),
        CanonicalKey::KeyJ => Some(0x26),
        CanonicalKey::Quote => Some(0x27),
        CanonicalKey::KeyK => Some(0x28),
        CanonicalKey::Semicolon => Some(0x29),
        CanonicalKey::Backslash => Some(0x2A),
        CanonicalKey::Comma => Some(0x2B),
        CanonicalKey::Slash => Some(0x2C),
        CanonicalKey::KeyN => Some(0x2D),
        CanonicalKey::KeyM => Some(0x2E),
        CanonicalKey::Period => Some(0x2F),
        CanonicalKey::Tab => Some(MACOS_VK_TAB),
        CanonicalKey::Space => Some(MACOS_VK_SPACE),
        CanonicalKey::Backquote => Some(0x32),
        CanonicalKey::Backspace => Some(0x33),
        CanonicalKey::Escape => Some(MACOS_VK_ESCAPE),
        CanonicalKey::F5 => Some(0x60),
        CanonicalKey::F6 => Some(0x61),
        CanonicalKey::F7 => Some(0x62),
        CanonicalKey::F3 => Some(0x63),
        CanonicalKey::F8 => Some(0x64),
        CanonicalKey::F9 => Some(0x65),
        CanonicalKey::F11 => Some(0x67),
        CanonicalKey::F10 => Some(0x6D),
        CanonicalKey::F12 => Some(0x6F),
        CanonicalKey::Home => Some(0x73),
        CanonicalKey::PageUp => Some(0x74),
        CanonicalKey::Delete => Some(0x75),
        CanonicalKey::F4 => Some(0x76),
        CanonicalKey::End => Some(0x77),
        CanonicalKey::F2 => Some(0x78),
        CanonicalKey::PageDown => Some(0x79),
        CanonicalKey::F1 => Some(0x7A),
        CanonicalKey::ArrowLeft => Some(0x7B),
        CanonicalKey::ArrowRight => Some(0x7C),
        CanonicalKey::ArrowDown => Some(0x7D),
        CanonicalKey::ArrowUp => Some(0x7E),
        CanonicalKey::Insert => None,
    }
}

/// Maps a [`CanonicalKey`] to its X11 KeySym (`XK_*`).
pub const fn x11_keysym_for_key(key: CanonicalKey) -> Option<u64> {
    match key {
        CanonicalKey::KeyA => Some(0x0061),
        CanonicalKey::KeyB => Some(0x0062),
        CanonicalKey::KeyC => Some(0x0063),
        CanonicalKey::KeyD => Some(0x0064),
        CanonicalKey::KeyE => Some(0x0065),
        CanonicalKey::KeyF => Some(0x0066),
        CanonicalKey::KeyG => Some(0x0067),
        CanonicalKey::KeyH => Some(0x0068),
        CanonicalKey::KeyI => Some(0x0069),
        CanonicalKey::KeyJ => Some(0x006A),
        CanonicalKey::KeyK => Some(0x006B),
        CanonicalKey::KeyL => Some(0x006C),
        CanonicalKey::KeyM => Some(0x006D),
        CanonicalKey::KeyN => Some(0x006E),
        CanonicalKey::KeyO => Some(0x006F),
        CanonicalKey::KeyP => Some(0x0070),
        CanonicalKey::KeyQ => Some(0x0071),
        CanonicalKey::KeyR => Some(0x0072),
        CanonicalKey::KeyS => Some(0x0073),
        CanonicalKey::KeyT => Some(0x0074),
        CanonicalKey::KeyU => Some(0x0075),
        CanonicalKey::KeyV => Some(0x0076),
        CanonicalKey::KeyW => Some(0x0077),
        CanonicalKey::KeyX => Some(0x0078),
        CanonicalKey::KeyY => Some(0x0079),
        CanonicalKey::KeyZ => Some(0x007A),
        CanonicalKey::Digit0 => Some(0x0030),
        CanonicalKey::Digit1 => Some(0x0031),
        CanonicalKey::Digit2 => Some(0x0032),
        CanonicalKey::Digit3 => Some(0x0033),
        CanonicalKey::Digit4 => Some(0x0034),
        CanonicalKey::Digit5 => Some(0x0035),
        CanonicalKey::Digit6 => Some(0x0036),
        CanonicalKey::Digit7 => Some(0x0037),
        CanonicalKey::Digit8 => Some(0x0038),
        CanonicalKey::Digit9 => Some(0x0039),
        CanonicalKey::Space => Some(0x0020),
        CanonicalKey::Minus => Some(0x002D),
        CanonicalKey::Equal => Some(0x003D),
        CanonicalKey::BracketLeft => Some(0x005B),
        CanonicalKey::BracketRight => Some(0x005D),
        CanonicalKey::Backslash => Some(0x005C),
        CanonicalKey::Semicolon => Some(0x003B),
        CanonicalKey::Quote => Some(0x0027),
        CanonicalKey::Backquote => Some(0x0060),
        CanonicalKey::Comma => Some(0x002C),
        CanonicalKey::Period => Some(0x002E),
        CanonicalKey::Slash => Some(0x002F),
        CanonicalKey::Backspace => Some(0xFF08),
        CanonicalKey::Tab => Some(0xFF09),
        CanonicalKey::Enter => Some(0xFF0D),
        CanonicalKey::Escape => Some(0xFF1B),
        CanonicalKey::Home => Some(0xFF50),
        CanonicalKey::ArrowLeft => Some(0xFF51),
        CanonicalKey::ArrowUp => Some(0xFF52),
        CanonicalKey::ArrowRight => Some(0xFF53),
        CanonicalKey::ArrowDown => Some(0xFF54),
        CanonicalKey::PageUp => Some(0xFF55),
        CanonicalKey::PageDown => Some(0xFF56),
        CanonicalKey::End => Some(0xFF57),
        CanonicalKey::Insert => Some(0xFF63),
        CanonicalKey::Delete => Some(0xFFFF),
        CanonicalKey::F1 => Some(0xFFBE),
        CanonicalKey::F2 => Some(0xFFBF),
        CanonicalKey::F3 => Some(0xFFC0),
        CanonicalKey::F4 => Some(0xFFC1),
        CanonicalKey::F5 => Some(0xFFC2),
        CanonicalKey::F6 => Some(0xFFC3),
        CanonicalKey::F7 => Some(0xFFC4),
        CanonicalKey::F8 => Some(0xFFC5),
        CanonicalKey::F9 => Some(0xFFC6),
        CanonicalKey::F10 => Some(0xFFC7),
        CanonicalKey::F11 => Some(0xFFC8),
        CanonicalKey::F12 => Some(0xFFC9),
    }
}

/// Checks whether an X11 `keycode` bit is set in the 32-byte vector returned by `XQueryKeymap`.
pub const fn x11_keymap_has_keycode(keymap: &[u8; 32], keycode: u8) -> bool {
    if keycode == 0 {
        return false;
    }
    let byte_idx = (keycode / 8) as usize;
    let bit_mask = 1u8 << (keycode % 8);
    (keymap[byte_idx] & bit_mask) != 0
}

/// Maps [`WindowResizeEdge`] to EWMH `_NET_WM_MOVERESIZE_*` direction constants.
pub const fn x11_moveresize_direction(edge: WindowResizeEdge) -> i64 {
    match edge {
        WindowResizeEdge::TopLeft => 0,
        WindowResizeEdge::Top => 1,
        WindowResizeEdge::TopRight => 2,
        WindowResizeEdge::Right => 3,
        WindowResizeEdge::BottomRight => 4,
        WindowResizeEdge::Bottom => 5,
        WindowResizeEdge::BottomLeft => 6,
        WindowResizeEdge::Left => 7,
    }
}

/// Parses X11 `WM_CLASS` property bytes (`instance\0class\0`) into `(instance, class)`.
pub fn parse_wm_class_bytes(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let mut parts = bytes
        .split(|&b| b == 0)
        .filter(|seg| !seg.is_empty())
        .map(|seg| String::from_utf8_lossy(seg).trim().to_owned())
        .filter(|s| !s.is_empty());
    let instance = parts.next();
    let class_name = parts.next();
    (instance, class_name)
}

/// Parses EWMH `_NET_WORKAREA` 4-tuples `(x, y, width, height)` into `(left, top, right, bottom)` rects.
pub fn parse_net_workarea_quads(values: &[u64]) -> Vec<ScreenRect> {
    values
        .as_chunks::<4>()
        .0
        .iter()
        .filter_map(|&[raw_x, raw_y, raw_w, raw_h]| {
            let x = i32::try_from(raw_x).ok()?;
            let y = i32::try_from(raw_y).ok()?;
            let w = i32::try_from(raw_w).ok()?;
            let h = i32::try_from(raw_h).ok()?;
            if w > 0 && h > 0 {
                Some((x, y, x.saturating_add(w), y.saturating_add(h)))
            } else {
                None
            }
        })
        .collect()
}

/// Parses a Unix `date +%z` timezone offset string (e.g. `"+0800"`, `"-0530"`) into seconds.
pub fn parse_utc_offset_z(raw: &str) -> i32 {
    let trimmed = raw.trim();
    if trimmed.len() < 5 {
        return 0;
    }
    let sign = match trimmed.as_bytes()[0] {
        b'-' => -1,
        b'+' => 1,
        _ => return 0,
    };
    let hours = trimmed[1..3].parse::<i32>().unwrap_or(0);
    let mins = trimmed[3..5].parse::<i32>().unwrap_or(0);
    sign * (hours * 3600 + mins * 60)
}

/// Queries and caches the local UTC offset in seconds via Unix `date +%z`.
pub fn query_unix_utc_offset_seconds() -> i32 {
    static OFFSET_SECS: OnceLock<i32> = OnceLock::new();
    *OFFSET_SECS.get_or_init(|| {
        let Ok(out) = std::process::Command::new("date").arg("+%z").output() else {
            return 0;
        };
        let raw = String::from_utf8_lossy(&out.stdout);
        parse_utc_offset_z(&raw)
    })
}

/// Detects whether Wayland environment variables indicate a Wayland desktop session.
pub fn is_wayland_env(has_wayland_display: bool, xdg_session_type: Option<&str>) -> bool {
    has_wayland_display
        || xdg_session_type
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

/// Reads `WAYLAND_DISPLAY` and `XDG_SESSION_TYPE` from the current process environment to detect Wayland.
pub fn is_wayland_env_from_process() -> bool {
    let has_wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
    is_wayland_env(has_wayland_display, xdg_session_type.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hotkey_specs_modifiers_and_cross_platform_keycodes() {
        let parsed = parse_hotkey_spec("Ctrl+Shift+V");
        assert_eq!(
            parsed,
            Some(ParsedHotkeySpec {
                modifiers: HotkeyModifiers {
                    ctrl: true,
                    alt: false,
                    shift: true,
                    meta: false,
                },
                key: CanonicalKey::KeyV,
            })
        );
        if let Some(p) = parsed {
            assert!(p.modifiers.has_primary());
            assert!(!p.modifiers.is_empty());
            assert_eq!(windows_vk_for_key(p.key), 0x56);
            assert_eq!(macos_virtual_keycode(p.key), Some(MACOS_VK_ANSI_V));
            assert_eq!(x11_keysym_for_key(p.key), Some(0x0076));
        }

        let cmd_slash = parse_hotkey_spec("Cmd+Option+\\");
        assert_eq!(
            cmd_slash,
            Some(ParsedHotkeySpec {
                modifiers: HotkeyModifiers {
                    ctrl: false,
                    alt: true,
                    shift: false,
                    meta: true,
                },
                key: CanonicalKey::Backslash,
            })
        );
        assert_eq!(parse_hotkey_spec("Alt+"), None);
        assert_eq!(parse_hotkey_spec("Ctrl+UnknownKey"), None);

        let (mods, tok) = split_hotkey_spec("Win+Alt+Enter");
        assert!(mods.meta && mods.alt && !mods.ctrl && !mods.shift);
        assert_eq!(tok, Some("Enter"));
        assert_eq!(macos_virtual_keycode(CanonicalKey::Insert), None);
        assert_eq!(x11_keysym_for_key(CanonicalKey::Insert), Some(0xFF63));
    }

    #[test]
    fn parses_x11_wm_class_workarea_keymap_and_moveresize_directions() {
        assert_eq!(
            parse_wm_class_bytes(b"code\0Code\0"),
            (Some("code".to_owned()), Some("Code".to_owned()))
        );
        assert_eq!(parse_wm_class_bytes(b"\0\0"), (None, None));

        let areas = parse_net_workarea_quads(&[0, 32, 1920, 1048, 0, 0, 0, 0, 10]);
        assert_eq!(areas, vec![(0, 32, 1920, 1080)]);

        let mut km = [0u8; 32];
        km[55 / 8] |= 1 << (55 % 8);
        assert!(x11_keymap_has_keycode(&km, 55));
        assert!(!x11_keymap_has_keycode(&km, 54));
        assert!(!x11_keymap_has_keycode(&km, 0));

        assert_eq!(x11_moveresize_direction(WindowResizeEdge::TopLeft), 0);
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::BottomRight), 4);
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::Left), 7);
    }

    #[test]
    fn parses_utc_offsets_and_detects_wayland_environment() {
        assert_eq!(parse_utc_offset_z("+0800\n"), 8 * 3600);
        assert_eq!(parse_utc_offset_z("-0530"), -(5 * 3600 + 30 * 60));
        assert_eq!(parse_utc_offset_z("+0000"), 0);
        assert_eq!(parse_utc_offset_z("invalid"), 0);
        assert_eq!(parse_utc_offset_z(""), 0);

        assert!(is_wayland_env(true, None));
        assert!(is_wayland_env(true, Some("x11")));
        assert!(is_wayland_env(false, Some("wayland")));
        assert!(is_wayland_env(false, Some("Wayland")));
        assert!(!is_wayland_env(false, Some("x11")));
        assert!(!is_wayland_env(false, None));
    }

    #[test]
    fn selects_ctrl_shift_v_for_non_macos_terminals_and_primary_v_otherwise() {
        for terminal in [
            "alacritty",
            "Alacritty.exe",
            r"C:\Tools\Alacritty\alacritty.exe",
            "kitty",
            "WezTerm",
            "wezterm-gui",
            "org.wezfurlong.wezterm",
            "konsole",
            "gnome-terminal",
            "gnome-terminal-server",
            "foot",
            "ghostty",
            "com.mitchellh.ghostty",
            "tilix",
            "terminator",
            "xfce4-terminal",
            "urxvt",
            "rxvt",
            "xterm",
            "st",
            "mintty.exe",
            "/usr/bin/alacritty",
        ] {
            assert_eq!(
                preferred_paste_shortcut_for_app(OsKind::Linux, terminal),
                PasteShortcut::CtrlShiftV,
                "Linux terminal `{terminal}` must use Ctrl+Shift+V"
            );
            assert_eq!(
                preferred_paste_shortcut_for_app(OsKind::Windows, terminal),
                PasteShortcut::CtrlShiftV,
                "Windows terminal `{terminal}` must use Ctrl+Shift+V"
            );
            assert_eq!(
                preferred_paste_shortcut_for_app(OsKind::MacOs, terminal),
                PasteShortcut::PrimaryV,
                "macOS terminal `{terminal}` must keep Cmd+V (PrimaryV)"
            );
        }

        for ordinary in [
            "",
            "   ",
            "Code",
            "Code.exe",
            "code-insiders",
            "WindowsTerminal",
            "WindowsTerminal.exe",
            "wt.exe",
            "chrome.exe",
            "firefox",
            "notepad.exe",
            "Weixin",
            "com.microsoft.VSCode",
        ] {
            assert_eq!(
                preferred_paste_shortcut_for_app(OsKind::Linux, ordinary),
                PasteShortcut::PrimaryV,
                "Linux app `{ordinary}` must keep PrimaryV"
            );
            assert_eq!(
                preferred_paste_shortcut_for_app(OsKind::Windows, ordinary),
                PasteShortcut::PrimaryV,
                "Windows app `{ordinary}` must keep PrimaryV"
            );
        }
    }
}
