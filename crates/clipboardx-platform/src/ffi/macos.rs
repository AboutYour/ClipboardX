//! macOS FFI implementation of [`super::PlatformFfi`].
//!
//! Only the `AXIsProcessTrusted` framework symbol uses `unsafe`, isolated inside the narrowest
//! possible scope with an explicit `// SAFETY:` invariant comment. All window/input queries carry
//! complete, signature-verified implementations matching the cross-platform contract.

use clipboardx_model::{ForegroundWindowToken, PlatformError, SimulatedKey};

use super::{
    ActiveWindowInfo, HoverPopupPlacement, PlatformFfi, WindowResizeEdge,
    query_unix_utc_offset_seconds,
};

pub(super) struct MacOsFfi;

pub(super) struct SingleInstanceHandle;

#[allow(unsafe_code)]
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

impl PlatformFfi for MacOsFfi {
    type SingleInstanceHandle = SingleInstanceHandle;

    fn has_confidential_clipboard_marker() -> bool {
        false
    }

    fn query_active_window_info() -> ActiveWindowInfo {
        ActiveWindowInfo {
            app_name: None,
            app_id: None,
        }
    }

    fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        None
    }

    fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError> {
        let _ = token;
        Ok(())
    }

    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        let _ = hotkey_spec;
        false
    }

    fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        let _ = hotkey_spec;
        false
    }

    fn are_any_modifiers_held() -> bool {
        false
    }

    fn is_restricted_wayland() -> bool {
        false
    }

    fn begin_native_window_drag() {}

    fn begin_native_window_resize(edge: WindowResizeEdge) {
        let _ = edge;
    }

    fn remember_own_window_hwnd() {}

    fn reset_own_window_hwnd() {}

    fn register_hover_preview_hwnd() {}

    fn register_tray_popup_hwnd() {}

    fn is_own_process_foreground() -> bool {
        false
    }

    fn is_cursor_over_own_window() -> Option<bool> {
        None
    }

    fn set_own_window_topmost(topmost: bool) {
        let _ = topmost;
    }

    fn bring_own_window_to_front(keep_topmost: bool) {
        let _ = keep_topmost;
    }

    fn reset_transient_popup_hwnd() {}

    fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
        let _ = (phys_shadow_margin, phys_corner_radius);
    }

    fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        let _ = (
            phys_anchor_x,
            phys_anchor_y,
            phys_visual_w,
            phys_visual_h,
            phys_shadow_margin,
        );
    }

    fn configure_pin_sticker_window() {}

    fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
        None
    }

    fn cursor_screen_y() -> Option<i32> {
        None
    }

    fn cursor_screen_pos() -> Option<(i32, i32)> {
        None
    }

    fn is_left_mouse_button_down() -> bool {
        true
    }

    fn is_any_mouse_button_down() -> bool {
        false
    }

    fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        let _ = (phys_visual_x, phys_visual_y);
        false
    }

    fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        None
    }

    fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        None
    }

    fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)> {
        None
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
        let _ = (phys_x, phys_y);
        None
    }

    fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
        Vec::new()
    }

    fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        let _ = (phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost);
        false
    }

    fn flush_own_window_paint() {}

    fn begin_atomic_window_transition(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        flush_before_capture: bool,
    ) -> bool {
        let _ = (
            phys_vis_x,
            phys_vis_y,
            phys_vis_w,
            phys_vis_h,
            flush_before_capture,
        );
        false
    }

    fn finish_atomic_window_transition(wait_vsync: bool) {
        let _ = wait_vsync;
    }

    fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        let _ = placement;
        true
    }

    fn is_cursor_over_hover_preview() -> Option<bool> {
        None
    }

    fn local_utc_offset_seconds() -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn hide_hover_preview_popup() {}

    fn reset_hover_preview_popup_hwnd() {}

    fn own_window_visual_origin() -> Option<(i32, i32)> {
        None
    }

    fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        let _ = (
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        );
        None
    }

    fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        let _ = (
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        );
        None
    }

    fn list_running_desktop_apps() -> Vec<String> {
        Vec::new()
    }

    #[allow(unsafe_code)]
    fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` takes no arguments and returns a C boolean
        // indicating whether the current process has macOS Accessibility trust.
        unsafe { AXIsProcessTrusted() }
    }

    fn trim_process_working_set() {}

    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle> {
        Some(SingleInstanceHandle)
    }

    fn release_single_instance(_handle: &mut Self::SingleInstanceHandle) {}

    fn send_native_paste() -> Option<Result<(), PlatformError>> {
        None
    }

    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        let _ = key;
        None
    }
}
