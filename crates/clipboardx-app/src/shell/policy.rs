//! Capability-driven desktop window shell policy for `clipboardx-app`.
//!
//! Centralizes all OS-dependent window shell decisions (custom shadow margins,
//! borderless resize / sticker drag dispatch, initial focus heuristics,
//! shortcut modifier display labels, font bold weight compensation, and
//! background worker window suppression) behind `PlatformCapabilities`.
//!
//! This is the **only** source file in `clipboardx-app` (aside from the crate-root
//! `#![cfg_attr(..., windows_subsystem = "windows")]` attribute in `main.rs`)
//! permitted to contain platform-specific process/window policy details.

use std::process::Command;
use std::sync::OnceLock;

use clipboardx_model::{OsKind, PlatformCapabilities};
use clipboardx_platform::{WindowResizeEdge, begin_native_window_resize, capabilities};
use gpui_kit::{ResizeEdge, Window};

/// Process-lifetime immutable subset of desktop capabilities cached on first access.
fn static_capabilities() -> &'static PlatformCapabilities {
    static CAPS: OnceLock<PlatformCapabilities> = OnceLock::new();
    CAPS.get_or_init(capabilities)
}

/// Returns the active operating system family (`Windows` / `MacOs` / `Linux`).
pub fn os_kind() -> OsKind {
    static_capabilities().os_kind()
}

/// Returns `true` when running on macOS.
pub fn is_macos() -> bool {
    os_kind().is_macos()
}

/// Returns `true` when running on Windows.
pub fn is_windows() -> bool {
    os_kind().is_windows()
}

/// Returns `true` when the active runtime has a stable OS credential store capable of
/// caching a trusted passwordless vault DEK.
pub fn supports_trusted_vault_keyring() -> bool {
    static_capabilities().supports_trusted_vault_keyring()
}

/// Returns the outer transparent shadow expansion margin in logical pixels
/// (`52.0` on Windows transparent custom-shadow HWNDs; `0.0` on macOS/Linux).
pub fn window_shadow_margin() -> f32 {
    static_capabilities().custom_shadow_margin_logical
}

/// Returns whether bold UI headings should use `FontWeight::SEMIBOLD` (600) to compensate
/// for Windows DirectWrite variable-font synthetic bold weight inflation.
pub fn prefer_semibold_for_ui_bold() -> bool {
    static_capabilities().prefer_semibold_for_ui_bold
}

/// Returns the platform primary shortcut modifier label (`"Cmd"` on macOS, `"Ctrl"` elsewhere).
pub fn primary_shortcut_modifier_label() -> &'static str {
    primary_shortcut_modifier_label_for(os_kind())
}

/// Pure helper mapping [`OsKind`] to its primary shortcut modifier display label.
pub const fn primary_shortcut_modifier_label_for(os: OsKind) -> &'static str {
    match os {
        OsKind::MacOs => "Cmd",
        OsKind::Windows | OsKind::Linux => "Ctrl",
    }
}

/// Returns the platform meta/super modifier key token (`"Cmd"` on macOS, `"Win"` elsewhere).
pub fn platform_meta_key_label() -> &'static str {
    platform_meta_key_label_for(os_kind())
}

/// Pure helper mapping [`OsKind`] to its hotkey meta/super key token.
pub const fn platform_meta_key_label_for(os: OsKind) -> &'static str {
    match os {
        OsKind::MacOs => "Cmd",
        OsKind::Windows | OsKind::Linux => "Win",
    }
}

/// Returns `true` when the main window handle should be captured immediately after desktop
/// integration setup (macOS Cocoa panel tracking).
pub fn should_remember_window_on_launch() -> bool {
    os_kind().is_macos()
}

/// Initiates an interactive borderless window resize using the platform-preferred mechanism:
/// OS native resize messages on Windows, or GPUI toolkit resize on macOS/Linux.
pub fn start_borderless_window_resize(
    native_edge: WindowResizeEdge,
    gpui_edge: ResizeEdge,
    window: &mut Window,
) {
    if static_capabilities().native_window_resize {
        begin_native_window_resize(native_edge);
    } else {
        window.start_window_resize(gpui_edge);
    }
}

/// Initiates interactive dragging for a frameless pin sticker window when driven by GPUI
/// (`toolkit_window_move_for_stickers == true` on macOS/Linux; Windows uses native `HTCAPTION`).
pub fn start_sticker_window_drag(window: &mut Window) {
    if static_capabilities().toolkit_window_move_for_stickers {
        window.start_window_move();
    }
}

/// Evaluates whether the floating panel should be treated as focused immediately after opening.
///
/// On non-Windows sessions where native visual rect introspection is unavailable (e.g. Wayland),
/// we trust the freshly shown panel to avoid immediate false-positive auto-hide.
pub fn is_panel_initially_focused(os_fg: bool, has_visual_rect: bool) -> bool {
    is_panel_initially_focused_for(os_kind(), os_fg, has_visual_rect)
}

/// Pure policy helper for [`is_panel_initially_focused`].
pub const fn is_panel_initially_focused_for(
    os: OsKind,
    os_fg: bool,
    has_visual_rect: bool,
) -> bool {
    os_fg || (!os.is_windows() && !has_visual_rect)
}

/// Decides whether the shell focus poll tick needs to query GPUI window activation state.
pub fn needs_window_active_poll(
    hover_state_changed: bool,
    capsule_timer_pending: bool,
    os_fg: bool,
) -> bool {
    needs_window_active_poll_for(os_kind(), hover_state_changed, capsule_timer_pending, os_fg)
}

/// Pure policy helper for [`needs_window_active_poll`].
pub const fn needs_window_active_poll_for(
    os: OsKind,
    hover_state_changed: bool,
    capsule_timer_pending: bool,
    os_fg: bool,
) -> bool {
    !os.is_windows() || hover_state_changed || capsule_timer_pending || !os_fg
}

/// Resolves whether the main floating workspace is considered focused across OS and toolkit signals.
///
/// Windows relies strictly on OS foreground HWND state; macOS/Linux combine OS foreground state
/// with GPUI main/hover-preview window activation flags.
pub fn resolve_panel_focus(os_fg: bool, main_active: bool, preview_active: bool) -> bool {
    resolve_panel_focus_for(os_kind(), os_fg, main_active, preview_active)
}

/// Pure policy helper for [`resolve_panel_focus`].
pub const fn resolve_panel_focus_for(
    os: OsKind,
    os_fg: bool,
    main_active: bool,
    preview_active: bool,
) -> bool {
    if os.is_windows() {
        os_fg
    } else {
        os_fg || main_active || preview_active
    }
}

/// Configures a short-lived background helper child process (such as `--native-ocr-worker`)
/// so it never flashes a visible console window on Windows.
pub fn configure_background_child_command(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_labels_adapt_to_os_kind() {
        assert_eq!(primary_shortcut_modifier_label_for(OsKind::MacOs), "Cmd");
        assert_eq!(primary_shortcut_modifier_label_for(OsKind::Windows), "Ctrl");
        assert_eq!(primary_shortcut_modifier_label_for(OsKind::Linux), "Ctrl");

        assert_eq!(platform_meta_key_label_for(OsKind::MacOs), "Cmd");
        assert_eq!(platform_meta_key_label_for(OsKind::Windows), "Win");
        assert_eq!(platform_meta_key_label_for(OsKind::Linux), "Win");
    }

    #[test]
    fn focus_policies_distinguish_windows_and_non_windows_semantics() {
        assert!(!is_panel_initially_focused_for(
            OsKind::Windows,
            false,
            false
        ));
        assert!(is_panel_initially_focused_for(OsKind::Linux, false, false));
        assert!(!is_panel_initially_focused_for(OsKind::Linux, false, true));

        assert!(!needs_window_active_poll_for(
            OsKind::Windows,
            false,
            false,
            true
        ));
        assert!(needs_window_active_poll_for(
            OsKind::Windows,
            false,
            false,
            false
        ));
        assert!(needs_window_active_poll_for(
            OsKind::MacOs,
            false,
            false,
            true
        ));

        assert!(!resolve_panel_focus_for(OsKind::Windows, false, true, true));
        assert!(resolve_panel_focus_for(OsKind::Windows, true, false, false));
        assert!(resolve_panel_focus_for(OsKind::Linux, false, true, false));
        assert!(resolve_panel_focus_for(OsKind::MacOs, false, false, true));
    }

    #[test]
    fn shadow_margin_matches_capabilities_contract() {
        assert_eq!(
            window_shadow_margin(),
            capabilities().custom_shadow_margin_logical
        );
    }
}
