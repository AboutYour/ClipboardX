//! Cross-platform desktop OS bridge for ClipboardX.
//!
//! All `unsafe` OS FFI calls are strictly isolated inside `mod ffi` with explicit
//! `// SAFETY:` invariants. All other modules forbid `unsafe_code`.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod autofill;
pub mod bridge;
pub mod clipboard;
pub mod diagnostics;
pub mod ffi;
pub mod hotkey;
pub mod privacy;
pub mod startup;
pub mod tray;

pub use autofill::{AutofillAction, execute_account_autofill};
pub use bridge::DesktopPlatformBridge;
pub use clipboard::{
    is_supported_image_file_path, load_image_file_as_png_bytes,
    single_image_file_path_from_payload, start_clipboard_watcher,
};
pub use diagnostics::{DesktopSessionDiagnostics, DesktopSessionKind, collect_session_diagnostics};
pub use ffi::{
    AtomicWindowTransitionGuard, DROPFILES_HEADER_BYTES, HoverPopupPlacement, NativeDragData,
    NativeDragOutcome, SingleInstanceGuard, WindowResizeEdge, activate_hover_preview_popup,
    all_monitor_work_areas, apply_own_window_visual_bounds, begin_atomic_window_transition,
    begin_native_window_drag, begin_native_window_resize, bring_own_window_to_front,
    cleanup_stale_temp_drag_pngs, cleanup_temp_drag_dir_older_than, configure_custom_shadow_window,
    configure_pin_sticker_window, configure_transient_popup_window, cursor_monitor_work_area,
    cursor_screen_pos, cursor_screen_y, encode_drop_files, encode_unicode_text, encode_uri_list,
    flush_own_window_paint, foreground_caret_screen_rect, hide_hover_preview_popup,
    is_any_mouse_button_down, is_cursor_over_hover_preview, is_cursor_over_own_window,
    is_hotkey_any_key_held, is_hotkey_main_key_held, is_http_url, is_left_mouse_button_down,
    is_native_drag_active, is_own_process_foreground, list_running_desktop_apps,
    local_utc_offset_seconds, monitor_work_area_at, move_own_window_visual_to,
    own_window_monitor_work_area, own_window_visual_origin, own_window_visual_rect,
    position_hover_preview_popup, predict_clamped_visual_origin, register_hover_preview_hwnd,
    register_tray_popup_hwnd, remember_own_window_hwnd, reset_hover_preview_popup_hwnd,
    reset_own_window_hwnd, reset_transient_popup_hwnd, resize_own_window_clamped,
    restore_main_window_focus_from_hover_preview, set_own_window_topmost, start_native_drag,
    temp_drag_dir, trim_process_working_set, try_acquire_single_instance, write_temp_drag_png,
    write_temp_drag_png_in,
};
pub use hotkey::{
    CapturedHotkeyEvent, HotkeyCaptureGuard, HotkeyService, HotkeyTriggerStateMachine,
    is_reserved_system_hotkey, parse_hotkey, start_hotkey_capture,
};
pub use privacy::{CaptureGate, SelfWriteSuppressor};
pub use startup::sync_launch_at_startup;
pub use tray::{TrayAction, TrayService};

/// Safely opens an `http://` or `https://` URL in the user's default OS web browser.
pub fn open_external_url(url: &str) -> Result<(), clipboardx_model::PlatformError> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err(clipboardx_model::PlatformError::Unsupported(
            "only http and https URLs can be opened externally".to_owned(),
        ));
    }

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", trimmed]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(trimmed);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(trimmed);
        c
    };

    cmd.spawn().map_err(|err| {
        clipboardx_model::PlatformError::Unsupported(format!("open browser failed: {err}"))
    })?;
    Ok(())
}

/// Reveals a local file or directory inside the operating system's native file manager.
pub fn reveal_file_in_os(raw_path: &str) -> Result<(), clipboardx_model::PlatformError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(clipboardx_model::PlatformError::Unsupported(
            "empty file path".to_owned(),
        ));
    }
    let target = std::path::Path::new(trimmed);
    if !target.exists() {
        if let Some(parent) = target.parent().filter(|p| p.exists()) {
            return open_directory_in_os(parent);
        }
        return Err(clipboardx_model::PlatformError::Unsupported(
            "target file or directory does not exist".to_owned(),
        ));
    }

    if target.is_dir() {
        return open_directory_in_os(target);
    }

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer.exe");
        let normalized = trimmed.replace('/', "\\");
        c.arg(format!("/select,{normalized}"));
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.args(["-R", trimmed]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let dir = target.parent().unwrap_or(target);
        let mut c = std::process::Command::new("xdg-open");
        c.arg(dir);
        c
    };

    cmd.spawn().map_err(|err| {
        clipboardx_model::PlatformError::Unsupported(format!("reveal file failed: {err}"))
    })?;
    Ok(())
}

fn open_directory_in_os(dir: &std::path::Path) -> Result<(), clipboardx_model::PlatformError> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer.exe");
        c.arg(dir);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(dir);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(dir);
        c
    };

    cmd.spawn().map_err(|err| {
        clipboardx_model::PlatformError::Unsupported(format!("open directory failed: {err}"))
    })?;
    Ok(())
}
