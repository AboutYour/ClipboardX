//! Cross-platform pure-Rust helpers shared by Windows, macOS, and Linux FFI backends.
//!
//! Keeping coordinate conversions, window-role registries, work-area clamping, file-based
//! single-instance locking, hotkey key-code tables, and X11/Cocoa protocol parsers in safe Rust
//! lets every OS contract be thoroughly unit-tested on any host platform.

#![forbid(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(any(not(target_os = "windows"), test))]
use global_hotkey::hotkey::Code;

use super::HoverPopupPlacement;
#[cfg(any(all(unix, not(target_os = "macos")), test))]
use super::WindowResizeEdge;

/// Explicit native window identity roles owned by ClipboardX across all platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SharedWindowRole {
    Main,
    HoverPreview,
    TrayMenu,
    PinSticker,
}

struct SharedRoleState {
    main: usize,
    hover_preview: usize,
    tray_menu: usize,
    pin_stickers: Vec<usize>,
}

impl SharedRoleState {
    const fn new() -> Self {
        Self {
            main: 0,
            hover_preview: 0,
            tray_menu: 0,
            pin_stickers: Vec::new(),
        }
    }

    fn role_of(&self, raw: usize) -> Option<SharedWindowRole> {
        if raw == 0 {
            return None;
        }
        if self.main == raw {
            Some(SharedWindowRole::Main)
        } else if self.hover_preview == raw {
            Some(SharedWindowRole::HoverPreview)
        } else if self.tray_menu == raw {
            Some(SharedWindowRole::TrayMenu)
        } else if self.pin_stickers.contains(&raw) {
            Some(SharedWindowRole::PinSticker)
        } else {
            None
        }
    }

    fn clear_from_all_roles(&mut self, raw: usize) {
        if self.main == raw {
            self.main = 0;
        }
        if self.hover_preview == raw {
            self.hover_preview = 0;
        }
        if self.tray_menu == raw {
            self.tray_menu = 0;
        }
        self.pin_stickers.retain(|&h| h != raw);
    }
}

/// Thread-safe mutually exclusive window handle registry (used by macOS `NSWindow*` and Linux X11 `Window`).
pub(super) struct SharedWindowRoleRegistry {
    state: Mutex<SharedRoleState>,
}

impl SharedWindowRoleRegistry {
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(SharedRoleState::new()),
        }
    }

    pub(super) fn register(&self, role: SharedWindowRole, raw: usize) {
        if raw == 0 {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            state.clear_from_all_roles(raw);
            match role {
                SharedWindowRole::Main => state.main = raw,
                SharedWindowRole::HoverPreview => state.hover_preview = raw,
                SharedWindowRole::TrayMenu => state.tray_menu = raw,
                SharedWindowRole::PinSticker => {
                    if !state.pin_stickers.contains(&raw) {
                        state.pin_stickers.push(raw);
                    }
                }
            }
        }
    }

    pub(super) fn unregister(&self, role: SharedWindowRole) {
        if let Ok(mut state) = self.state.lock() {
            match role {
                SharedWindowRole::Main => state.main = 0,
                SharedWindowRole::HoverPreview => state.hover_preview = 0,
                SharedWindowRole::TrayMenu => state.tray_menu = 0,
                SharedWindowRole::PinSticker => state.pin_stickers.clear(),
            }
        }
    }

    pub(super) fn get(&self, role: SharedWindowRole) -> usize {
        self.state
            .lock()
            .map(|state| match role {
                SharedWindowRole::Main => state.main,
                SharedWindowRole::HoverPreview => state.hover_preview,
                SharedWindowRole::TrayMenu => state.tray_menu,
                SharedWindowRole::PinSticker => state.pin_stickers.last().copied().unwrap_or(0),
            })
            .unwrap_or(0)
    }

    pub(super) fn is_reserved_for_other_role(&self, raw: usize, target: SharedWindowRole) -> bool {
        raw != 0
            && self
                .state
                .lock()
                .ok()
                .and_then(|s| s.role_of(raw))
                .is_some_and(|existing| existing != target)
    }
}

/// Kernel-enforced single-instance lock backed by `std::fs::File::try_lock` (OS releases automatically on exit).
pub(super) struct FileSingleInstanceLock {
    file: Option<File>,
}

impl FileSingleInstanceLock {
    pub(super) fn default_lock_path() -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let user_tag = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".to_owned());
        let safe_user: String = user_tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(32)
            .collect();
        let suffix = if safe_user.is_empty() {
            "user"
        } else {
            safe_user.as_str()
        };
        base.join(format!("clipboardx-instance-{suffix}.lock"))
    }

    pub(super) fn try_acquire_at(path: &Path) -> Option<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .ok()?;
        file.try_lock().ok()?;
        Some(Self { file: Some(file) })
    }

    pub(super) fn try_acquire_default() -> Option<Self> {
        Self::try_acquire_at(&Self::default_lock_path())
    }

    pub(super) fn release(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

impl Drop for FileSingleInstanceLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Returns `true` when `(px, py)` falls inside the half-open screen rectangle `(l, t, r, b)`.
pub(super) const fn point_in_rect(rect: (i32, i32, i32, i32), px: i32, py: i32) -> bool {
    px >= rect.0 && px < rect.2 && py >= rect.1 && py < rect.3
}

/// Picks the monitor work area containing `(px, py)`, or the nearest monitor by clamped Manhattan distance.
pub(super) fn select_work_area_for_point(
    areas: &[(i32, i32, i32, i32)],
    px: i32,
    py: i32,
) -> Option<(i32, i32, i32, i32)> {
    if let Some(&hit) = areas.iter().find(|&&r| point_in_rect(r, px, py)) {
        return Some(hit);
    }
    areas.iter().copied().min_by_key(|&(l, t, r, b)| {
        let cx = px.clamp(l, r.max(l));
        let cy = py.clamp(t, b.max(t));
        i64::from((px - cx).abs()) + i64::from((py - cy).abs())
    })
}

/// Clamps a desired `(width, height)` visual origin strictly within `work_area` with `edge_margin`.
pub(super) fn clamp_origin_in_work_area(
    work_area: (i32, i32, i32, i32),
    visual_w: i32,
    visual_h: i32,
    preferred: (i32, i32),
    edge_margin: i32,
) -> (i32, i32) {
    let (wl, wt, wr, wb) = work_area;
    let margin = edge_margin.max(0);
    let min_x = wl + margin;
    let max_x = (wr - visual_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - visual_h - margin).max(min_y);
    (
        preferred.0.clamp(min_x, max_x),
        preferred.1.clamp(min_y, max_y),
    )
}

/// Computes hover-preview popup outer visual origin `(x, y)`, `on_left` orientation, and
/// interactive card screen rectangle `(l, t, r, b)` relative to the main panel and monitor bounds.
pub(super) fn compute_hover_popup_layout(
    main_rect: (i32, i32, i32, i32),
    work_area: (i32, i32, i32, i32),
    placement: HoverPopupPlacement,
) -> ((i32, i32), bool, (i32, i32, i32, i32)) {
    let (ml, mt, mr, mb) = main_rect;
    let (wl, wt, wr, wb) = work_area;
    let gap = placement.gap_phys.max(0);
    let card_w = placement
        .phys_card_w
        .clamp(24, placement.phys_canvas_w.max(24));
    let card_h = placement
        .phys_card_h
        .clamp(24, placement.phys_canvas_h.max(24));
    let canvas_w = placement.phys_canvas_w.max(card_w);
    let canvas_h = placement.phys_canvas_h.max(card_h);

    let space_left = ml - wl - gap;
    let space_right = wr - mr - gap;
    let on_left = if space_left >= card_w {
        true
    } else if space_right >= card_w {
        false
    } else {
        space_left >= space_right
    };

    let card_l = if on_left {
        (ml - gap - card_w).max(wl + 4)
    } else {
        (mr + gap).min((wr - card_w - 4).max(wl + 4))
    };
    let anchor_y = placement.phys_row_center_y.clamp(mt, mb.max(mt));
    let min_card_t = wt + 4;
    let max_card_t = (wb - card_h - 4).max(min_card_t);
    let card_t = (anchor_y - card_h / 2).clamp(min_card_t, max_card_t);

    let canvas_x = if on_left {
        card_l + card_w - canvas_w
    } else {
        card_l
    };
    let canvas_y = card_t - (canvas_h - card_h) / 2;

    (
        (canvas_x, canvas_y),
        on_left,
        (card_l, card_t, card_l + card_w, card_t + card_h),
    )
}

/// Computes transient popup (tray menu) top-left visual origin beside `(anchor_x, anchor_y)`.
pub(super) fn compute_transient_popup_origin(
    anchor_x: i32,
    anchor_y: i32,
    visual_w: i32,
    visual_h: i32,
    work_area: (i32, i32, i32, i32),
    margin: i32,
) -> (i32, i32) {
    let (wl, wt, wr, wb) = work_area;
    let margin = margin.max(4);
    let min_x = wl + margin;
    let max_x = (wr - visual_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - visual_h - margin).max(min_y);
    let x = (anchor_x - visual_w / 2).clamp(min_x, max_x);
    let y = if anchor_y - visual_h - margin >= min_y {
        anchor_y - visual_h - margin
    } else {
        (anchor_y + margin).clamp(min_y, max_y)
    };
    (x, y)
}

/// Converts a Cocoa bottom-left-origin rect `(x, y, w, h)` into global top-left screen coordinates
/// `(left, top, right, bottom)` using the primary screen's height `primary_h`.
#[cfg(any(target_os = "macos", test))]
pub(super) fn cocoa_rect_to_top_left(
    primary_h: f64,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> (i32, i32, i32, i32) {
    let left = origin_x.round() as i32;
    let top = (primary_h - (origin_y + height)).round() as i32;
    let right = (origin_x + width).round() as i32;
    let bottom = (primary_h - origin_y).round() as i32;
    (left, top, right, bottom)
}

/// Converts a top-left screen origin `(x, y)` and `height` back into Cocoa bottom-left `(x, y)`.
#[cfg(any(target_os = "macos", test))]
pub(super) fn top_left_to_cocoa_origin(primary_h: f64, x: i32, y: i32, height: i32) -> (f64, f64) {
    (f64::from(x), primary_h - f64::from(y + height))
}

/// Recognizes macOS `NSPasteboard` privacy/concealed UTI markers emitted by password managers
/// (1Password, Bitwarden, KeePassXC, Apple Passwords, Keychain).
#[cfg(any(target_os = "macos", test))]
pub(super) fn is_macos_confidential_pasteboard_type(type_name: &str) -> bool {
    matches!(
        type_name,
        "org.nspasteboard.ConcealedType"
            | "org.nspasteboard.TransientType"
            | "org.nspasteboard.AutoGeneratedType"
            | "com.agilebits.onepassword"
            | "com.typeit4me.clipping"
            | "de.petermaurer.TransientPasteboardType"
    )
}

/// Maps a canonical `global_hotkey::hotkey::Code` to its macOS Carbon virtual keycode (`kVK_*`).
#[cfg(any(target_os = "macos", test))]
pub(super) const fn macos_virtual_keycode(code: Code) -> Option<u16> {
    match code {
        Code::KeyA => Some(0x00),
        Code::KeyS => Some(0x01),
        Code::KeyD => Some(0x02),
        Code::KeyF => Some(0x03),
        Code::KeyH => Some(0x04),
        Code::KeyG => Some(0x05),
        Code::KeyZ => Some(0x06),
        Code::KeyX => Some(0x07),
        Code::KeyC => Some(0x08),
        Code::KeyV => Some(0x09),
        Code::KeyB => Some(0x0B),
        Code::KeyQ => Some(0x0C),
        Code::KeyW => Some(0x0D),
        Code::KeyE => Some(0x0E),
        Code::KeyR => Some(0x0F),
        Code::KeyY => Some(0x10),
        Code::KeyT => Some(0x11),
        Code::Digit1 => Some(0x12),
        Code::Digit2 => Some(0x13),
        Code::Digit3 => Some(0x14),
        Code::Digit4 => Some(0x15),
        Code::Digit6 => Some(0x16),
        Code::Digit5 => Some(0x17),
        Code::Equal => Some(0x18),
        Code::Digit9 => Some(0x19),
        Code::Digit7 => Some(0x1A),
        Code::Minus => Some(0x1B),
        Code::Digit8 => Some(0x1C),
        Code::Digit0 => Some(0x1D),
        Code::BracketRight => Some(0x1E),
        Code::KeyO => Some(0x1F),
        Code::KeyU => Some(0x20),
        Code::BracketLeft => Some(0x21),
        Code::KeyI => Some(0x22),
        Code::KeyP => Some(0x23),
        Code::Enter => Some(0x24),
        Code::KeyL => Some(0x25),
        Code::KeyJ => Some(0x26),
        Code::Quote => Some(0x27),
        Code::KeyK => Some(0x28),
        Code::Semicolon => Some(0x29),
        Code::Backslash => Some(0x2A),
        Code::Comma => Some(0x2B),
        Code::Slash => Some(0x2C),
        Code::KeyN => Some(0x2D),
        Code::KeyM => Some(0x2E),
        Code::Period => Some(0x2F),
        Code::Tab => Some(0x30),
        Code::Space => Some(0x31),
        Code::Backquote => Some(0x32),
        Code::Backspace => Some(0x33),
        Code::Escape => Some(0x35),
        Code::F5 => Some(0x60),
        Code::F6 => Some(0x61),
        Code::F7 => Some(0x62),
        Code::F3 => Some(0x63),
        Code::F8 => Some(0x64),
        Code::F9 => Some(0x65),
        Code::F11 => Some(0x67),
        Code::F10 => Some(0x6D),
        Code::F12 => Some(0x6F),
        Code::Home => Some(0x73),
        Code::PageUp => Some(0x74),
        Code::Delete => Some(0x75),
        Code::F4 => Some(0x76),
        Code::End => Some(0x77),
        Code::F2 => Some(0x78),
        Code::PageDown => Some(0x79),
        Code::F1 => Some(0x7A),
        Code::ArrowLeft => Some(0x7B),
        Code::ArrowRight => Some(0x7C),
        Code::ArrowDown => Some(0x7D),
        Code::ArrowUp => Some(0x7E),
        _ => None,
    }
}

/// Parses X11 `WM_CLASS` property bytes (`instance\0class\0`) into `(instance, class)`.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) fn parse_wm_class_bytes(bytes: &[u8]) -> (Option<String>, Option<String>) {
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
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) fn parse_net_workarea_quads(values: &[u64]) -> Vec<(i32, i32, i32, i32)> {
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

/// Intersects an individual XRandR monitor rectangle with the EWMH global `_NET_WORKAREA` so
/// panels/docks on primary monitors are excluded while secondary monitors keep their full usable area.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) fn intersect_monitor_with_workarea(
    monitor: (i32, i32, i32, i32),
    workarea: (i32, i32, i32, i32),
) -> (i32, i32, i32, i32) {
    let l = monitor.0.max(workarea.0);
    let t = monitor.1.max(workarea.1);
    let r = monitor.2.min(workarea.2);
    let b = monitor.3.min(workarea.3);
    if r > l && b > t {
        (l, t, r, b)
    } else {
        monitor
    }
}

/// Maps a canonical `global_hotkey::hotkey::Code` to its X11 KeySym (`XK_*`).
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) const fn x11_keysym_for_code(code: Code) -> Option<u64> {
    match code {
        Code::KeyA => Some(0x0061),
        Code::KeyB => Some(0x0062),
        Code::KeyC => Some(0x0063),
        Code::KeyD => Some(0x0064),
        Code::KeyE => Some(0x0065),
        Code::KeyF => Some(0x0066),
        Code::KeyG => Some(0x0067),
        Code::KeyH => Some(0x0068),
        Code::KeyI => Some(0x0069),
        Code::KeyJ => Some(0x006A),
        Code::KeyK => Some(0x006B),
        Code::KeyL => Some(0x006C),
        Code::KeyM => Some(0x006D),
        Code::KeyN => Some(0x006E),
        Code::KeyO => Some(0x006F),
        Code::KeyP => Some(0x0070),
        Code::KeyQ => Some(0x0071),
        Code::KeyR => Some(0x0072),
        Code::KeyS => Some(0x0073),
        Code::KeyT => Some(0x0074),
        Code::KeyU => Some(0x0075),
        Code::KeyV => Some(0x0076),
        Code::KeyW => Some(0x0077),
        Code::KeyX => Some(0x0078),
        Code::KeyY => Some(0x0079),
        Code::KeyZ => Some(0x007A),
        Code::Digit0 => Some(0x0030),
        Code::Digit1 => Some(0x0031),
        Code::Digit2 => Some(0x0032),
        Code::Digit3 => Some(0x0033),
        Code::Digit4 => Some(0x0034),
        Code::Digit5 => Some(0x0035),
        Code::Digit6 => Some(0x0036),
        Code::Digit7 => Some(0x0037),
        Code::Digit8 => Some(0x0038),
        Code::Digit9 => Some(0x0039),
        Code::Space => Some(0x0020),
        Code::Minus => Some(0x002D),
        Code::Equal => Some(0x003D),
        Code::BracketLeft => Some(0x005B),
        Code::BracketRight => Some(0x005D),
        Code::Backslash => Some(0x005C),
        Code::Semicolon => Some(0x003B),
        Code::Quote => Some(0x0027),
        Code::Backquote => Some(0x0060),
        Code::Comma => Some(0x002C),
        Code::Period => Some(0x002E),
        Code::Slash => Some(0x002F),
        Code::Backspace => Some(0xFF08),
        Code::Tab => Some(0xFF09),
        Code::Enter => Some(0xFF0D),
        Code::Escape => Some(0xFF1B),
        Code::Home => Some(0xFF50),
        Code::ArrowLeft => Some(0xFF51),
        Code::ArrowUp => Some(0xFF52),
        Code::ArrowRight => Some(0xFF53),
        Code::ArrowDown => Some(0xFF54),
        Code::PageUp => Some(0xFF55),
        Code::PageDown => Some(0xFF56),
        Code::End => Some(0xFF57),
        Code::Insert => Some(0xFF63),
        Code::Delete => Some(0xFFFF),
        Code::F1 => Some(0xFFBE),
        Code::F2 => Some(0xFFBF),
        Code::F3 => Some(0xFFC0),
        Code::F4 => Some(0xFFC1),
        Code::F5 => Some(0xFFC2),
        Code::F6 => Some(0xFFC3),
        Code::F7 => Some(0xFFC4),
        Code::F8 => Some(0xFFC5),
        Code::F9 => Some(0xFFC6),
        Code::F10 => Some(0xFFC7),
        Code::F11 => Some(0xFFC8),
        Code::F12 => Some(0xFFC9),
        _ => None,
    }
}

/// Checks whether an X11 `keycode` bit is set in the 32-byte vector returned by `XQueryKeymap`.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) const fn x11_keymap_has_keycode(keymap: &[u8; 32], keycode: u8) -> bool {
    if keycode == 0 {
        return false;
    }
    let byte_idx = (keycode / 8) as usize;
    let bit_mask = 1u8 << (keycode % 8);
    (keymap[byte_idx] & bit_mask) != 0
}

/// Maps `WindowResizeEdge` to EWMH `_NET_WM_MOVERESIZE_*` direction constants.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) const fn x11_moveresize_direction(edge: WindowResizeEdge) -> i64 {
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

/// Recognizes Linux X11/Wayland password-manager clipboard target MIME types.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) fn is_linux_confidential_target_name(target: &str) -> bool {
    target.eq_ignore_ascii_case("x-kde-passwordManagerHint")
        || target.eq_ignore_ascii_case("application/x-keepassxc-secret")
        || target.eq_ignore_ascii_case("application/x-bitwarden-secret")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn shared_role_registry_enforces_mutual_exclusion() {
        let reg = SharedWindowRoleRegistry::new();
        reg.register(SharedWindowRole::Main, 100);
        reg.register(SharedWindowRole::HoverPreview, 200);
        reg.register(SharedWindowRole::TrayMenu, 300);
        reg.register(SharedWindowRole::PinSticker, 400);

        assert_eq!(reg.get(SharedWindowRole::Main), 100);
        assert_eq!(reg.get(SharedWindowRole::HoverPreview), 200);
        assert!(reg.is_reserved_for_other_role(200, SharedWindowRole::Main));
        assert!(!reg.is_reserved_for_other_role(200, SharedWindowRole::HoverPreview));

        // Re-registering handle 200 as Main must clear it from HoverPreview.
        reg.register(SharedWindowRole::Main, 200);
        assert_eq!(reg.get(SharedWindowRole::Main), 200);
        assert_eq!(reg.get(SharedWindowRole::HoverPreview), 0);

        reg.unregister(SharedWindowRole::PinSticker);
        assert_eq!(reg.get(SharedWindowRole::PinSticker), 0);
    }

    #[test]
    fn file_single_instance_lock_blocks_second_holder_and_reacquires_after_release() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let lock_path = std::env::temp_dir().join(format!(
            "clipboardx-test-lock-{}-{nanos}.lock",
            std::process::id()
        ));

        let first = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(first.is_some());
        let second = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(second.is_none());

        if let Some(mut guard) = first {
            guard.release();
        }
        let third = FileSingleInstanceLock::try_acquire_at(&lock_path);
        assert!(third.is_some());
        drop(third);
        let _ = std::fs::remove_file(&lock_path);
    }

    #[test]
    fn cocoa_top_left_coordinate_roundtrip_handles_primary_and_secondary_displays() {
        let primary_h = 1080.0;
        // Primary display window at top-left (100, 40) with size 328x420.
        let (cx, cy) = top_left_to_cocoa_origin(primary_h, 100, 40, 420);
        assert_eq!((cx, cy), (100.0, 620.0));
        let rect = cocoa_rect_to_top_left(primary_h, cx, cy, 328.0, 420.0);
        assert_eq!(rect, (100, 40, 428, 460));

        // Secondary monitor stacked above primary (negative top-left Y = -500).
        let (sx, sy) = top_left_to_cocoa_origin(primary_h, 200, -500, 300);
        let srect = cocoa_rect_to_top_left(primary_h, sx, sy, 400.0, 300.0);
        assert_eq!(srect, (200, -500, 600, -200));
    }

    #[test]
    fn hover_popup_layout_flips_to_right_when_docked_on_left_edge() {
        let work = (0, 0, 1920, 1040);
        let placement = HoverPopupPlacement {
            phys_canvas_w: 340,
            phys_canvas_h: 440,
            phys_card_w: 300,
            phys_card_h: 200,
            phys_card_radius: 12,
            phys_shadow_margin: 0,
            phys_row_center_y: 300,
            gap_phys: 8,
        };

        // Main panel near right edge -> opens on left.
        let ((_, _), on_left, card_l) =
            compute_hover_popup_layout((1580, 100, 1908, 520), work, placement);
        assert!(on_left);
        assert_eq!(card_l.2, 1580 - 8);

        // Main panel near left edge -> flips cleanly to right.
        let ((_, _), on_left_2, card_r) =
            compute_hover_popup_layout((12, 100, 340, 520), work, placement);
        assert!(!on_left_2);
        assert_eq!(card_r.0, 340 + 8);
    }

    #[test]
    fn parses_x11_wm_class_workarea_keymap_and_confidential_markers() {
        assert_eq!(
            parse_wm_class_bytes(b"code\0Code\0"),
            (Some("code".to_owned()), Some("Code".to_owned()))
        );
        assert_eq!(parse_wm_class_bytes(b"\0\0"), (None, None));

        let areas = parse_net_workarea_quads(&[0, 32, 1920, 1048, 0, 0, 0, 0]);
        assert_eq!(areas, vec![(0, 32, 1920, 1080)]);
        assert_eq!(
            intersect_monitor_with_workarea((0, 0, 1920, 1080), (0, 32, 1920, 1080)),
            (0, 32, 1920, 1080)
        );
        assert_eq!(
            intersect_monitor_with_workarea((1920, 0, 3840, 1080), (0, 32, 1920, 1080)),
            (1920, 0, 3840, 1080)
        );

        let mut km = [0u8; 32];
        km[55 / 8] |= 1 << (55 % 8);
        assert!(x11_keymap_has_keycode(&km, 55));
        assert!(!x11_keymap_has_keycode(&km, 54));
        assert!(!x11_keymap_has_keycode(&km, 0));

        assert!(is_macos_confidential_pasteboard_type(
            "org.nspasteboard.ConcealedType"
        ));
        assert!(!is_macos_confidential_pasteboard_type(
            "public.utf8-plain-text"
        ));
        assert!(is_linux_confidential_target_name(
            "x-kde-passwordManagerHint"
        ));
        assert!(!is_linux_confidential_target_name("UTF8_STRING"));

        assert_eq!(macos_virtual_keycode(Code::KeyV), Some(0x09));
        assert_eq!(x11_keysym_for_code(Code::KeyV), Some(0x0076));
        assert_eq!(x11_moveresize_direction(WindowResizeEdge::BottomRight), 4);
    }

    #[test]
    fn work_area_point_selection_and_origin_clamping_handle_multi_monitor() {
        let areas = [(0, 0, 1920, 1040), (1920, 0, 3840, 1080)];
        assert_eq!(
            select_work_area_for_point(&areas, 2100, 300),
            Some((1920, 0, 3840, 1080))
        );
        assert_eq!(
            select_work_area_for_point(&areas, -100, 500),
            Some((0, 0, 1920, 1040))
        );
        assert_eq!(
            clamp_origin_in_work_area((0, 0, 1920, 1040), 680, 420, (1800, 900), 12),
            (1228, 608)
        );
        // Tray anchor near bottom taskbar opens above anchor and stays clamped inside work area.
        assert_eq!(
            compute_transient_popup_origin(1880, 1030, 220, 180, (0, 0, 1920, 1040), 8),
            (1692, 842)
        );
        // Tray anchor near top macOS/GNOME menu bar flips cleanly below anchor.
        assert_eq!(
            compute_transient_popup_origin(1880, 24, 220, 180, (0, 28, 1920, 1080), 8),
            (1692, 36)
        );
    }
}
