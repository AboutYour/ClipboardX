//! Minimal isolated OS FFI contract layer.
//!
//! Platform-specific implementations live orthogonally in `windows.rs`, `macos.rs`, and
//! `linux.rs`, each statically checked against [`PlatformFfi`] so all three OS targets
//! expose identical function names and signatures. Every `unsafe` block stays inside the
//! narrowest possible OS FFI scope with an explicit `// SAFETY:` invariant comment.

pub(crate) mod hotkey_hook;
pub mod native_drag;
#[cfg(any(not(target_os = "windows"), test))]
mod shared;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
type ActiveFfi = windows::WindowsFfi;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
type ActiveFfi = macos::MacOsFfi;
#[cfg(target_os = "macos")]
pub use macos::{show_update_recovery_alert, swap_app_bundles};

#[cfg(any(all(unix, not(target_os = "macos")), test))]
mod linux;
#[cfg(all(unix, not(target_os = "macos")))]
type ActiveFfi = linux::LinuxFfi;

use clipboardx_model::{ForegroundWindowToken, PlatformError, SimulatedKey};

pub use native_drag::{
    DROPFILES_HEADER_BYTES, NativeDragData, NativeDragOutcome, cleanup_stale_temp_drag_pngs,
    cleanup_temp_drag_dir_older_than, encode_drop_files, encode_unicode_text, encode_uri_list,
    is_http_url, is_native_drag_active, start_native_drag, temp_drag_dir, write_temp_drag_png,
    write_temp_drag_png_in,
};

#[derive(Debug, Clone)]
pub struct ActiveWindowInfo {
    pub app_name: Option<String>,
    pub app_id: Option<String>,
}

/// Eight-directional resize handle edge for borderless floating windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowResizeEdge {
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    TopLeft,
}

/// Geometry parameters for positioning and hit-testing the non-activating hover preview popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverPopupPlacement {
    pub phys_canvas_w: i32,
    pub phys_canvas_h: i32,
    pub phys_card_w: i32,
    pub phys_card_h: i32,
    pub phys_card_radius: i32,
    pub phys_shadow_margin: i32,
    pub phys_row_center_y: i32,
    pub gap_phys: i32,
}

/// Compile-time cross-platform FFI contract enforced identically across Windows, macOS, and Linux.
pub(super) trait PlatformFfi {
    type SingleInstanceHandle;

    fn has_confidential_clipboard_marker() -> bool;
    fn query_active_window_info() -> ActiveWindowInfo;
    fn capture_foreground_window() -> Option<ForegroundWindowToken>;
    fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError>;
    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool;
    fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool;
    fn are_any_modifiers_held() -> bool;
    fn is_restricted_wayland() -> bool;
    fn begin_native_window_drag();
    fn begin_native_window_resize(edge: WindowResizeEdge);
    fn remember_own_window_hwnd();
    fn reset_own_window_hwnd();
    fn register_hover_preview_hwnd();
    fn register_tray_popup_hwnd();
    fn is_own_process_foreground() -> bool;
    fn is_cursor_over_own_window() -> Option<bool>;
    fn set_own_window_topmost(topmost: bool);
    fn bring_own_window_to_front(keep_topmost: bool);
    fn reset_transient_popup_hwnd();
    fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32);
    fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    );
    fn configure_pin_sticker_window();
    fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)>;
    fn cursor_screen_y() -> Option<i32>;
    fn cursor_screen_pos() -> Option<(i32, i32)>;
    fn is_left_mouse_button_down() -> bool;
    fn is_any_mouse_button_down() -> bool;
    fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool;
    fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)>;
    fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)>;
    fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)>;
    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)>;
    fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)>;
    fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool;
    fn flush_own_window_paint();
    fn begin_atomic_window_transition(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        flush_before_capture: bool,
    ) -> bool;
    fn finish_atomic_window_transition(wait_vsync: bool);
    fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool;
    fn is_cursor_over_hover_preview() -> Option<bool>;
    fn local_utc_offset_seconds() -> i32;
    fn hide_hover_preview_popup();
    fn activate_hover_preview_popup();
    fn restore_main_window_focus_from_hover_preview();
    fn reset_hover_preview_popup_hwnd();
    fn own_window_visual_origin() -> Option<(i32, i32)>;
    fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)>;
    fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)>;
    fn list_running_desktop_apps() -> Vec<String>;
    fn is_accessibility_trusted() -> bool;
    fn trim_process_working_set();
    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle>;
    fn release_single_instance(handle: &mut Self::SingleInstanceHandle);
    fn send_native_paste() -> Option<Result<(), PlatformError>>;
    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>>;
}

/// Checks if the OS clipboard currently holds a confidential/password-manager marker.
pub fn has_confidential_clipboard_marker() -> bool {
    ActiveFfi::has_confidential_clipboard_marker()
}

/// Queries metadata about the currently focused foreground application.
pub fn query_active_window_info() -> ActiveWindowInfo {
    ActiveFfi::query_active_window_info()
}

/// Captures an opaque token representing the currently focused OS window.
pub fn capture_foreground_window() -> Option<ForegroundWindowToken> {
    ActiveFfi::capture_foreground_window()
}

/// Restores input focus to a previously captured OS window token.
pub fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError> {
    ActiveFfi::restore_foreground_window(token)
}

/// Polls whether the modifier keys specified in `hotkey_spec` are physically held down.
pub fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
    ActiveFfi::is_hotkey_modifier_held(hotkey_spec)
}

/// Polls whether the non-modifier trigger key in `hotkey_spec` (e.g. `V` in `"Alt+V"`)
/// is physically held down so auto-repeat cannot leak characters into the search box.
pub fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
    ActiveFfi::is_hotkey_main_key_held(hotkey_spec)
}

/// Polls whether either the modifier keys or the main trigger key of `hotkey_spec` is still held.
pub fn is_hotkey_any_key_held(hotkey_spec: &str) -> bool {
    is_hotkey_modifier_held(hotkey_spec) || is_hotkey_main_key_held(hotkey_spec)
}

/// Returns `true` if any physical modifier key (`Alt`, `Shift`, `Ctrl`, or `Win`) is currently
/// pressed down, allowing `simulate_paste` to wait briefly so synthetic `Ctrl+V` never collides
/// with held shortcut modifiers.
pub fn are_any_modifiers_held() -> bool {
    ActiveFfi::are_any_modifiers_held()
}

/// Detects whether the current desktop session is a restricted Wayland compositor.
pub fn is_restricted_wayland() -> bool {
    ActiveFfi::is_restricted_wayland()
}

/// Initiates an OS-native borderless window drag on the currently active window.
pub fn begin_native_window_drag() {
    ActiveFfi::begin_native_window_drag();
}

/// Initiates an OS-native borderless window resize from the specified edge/corner.
pub fn begin_native_window_resize(edge: WindowResizeEdge) {
    ActiveFfi::begin_native_window_resize(edge);
}

/// Records the active native window handle belonging to the current process for edge docking.
pub fn remember_own_window_hwnd() {
    ActiveFfi::remember_own_window_hwnd();
}

/// Clears the cached main floating window HWND and subclass state (e.g. when the panel closes).
pub fn reset_own_window_hwnd() {
    ActiveFfi::reset_own_window_hwnd();
}

/// Explicitly registers the newly created/focused hover preview popup window handle under
/// `WindowRole::HoverPreview` so subsequent window operations never cross-match roles.
pub fn register_hover_preview_hwnd() {
    ActiveFfi::register_hover_preview_hwnd();
}

/// Explicitly registers the newly created/focused tray context menu popup window handle under
/// `WindowRole::TrayMenu` so subsequent window operations never cross-match roles.
pub fn register_tray_popup_hwnd() {
    ActiveFfi::register_tray_popup_hwnd();
}

/// Returns `true` when the currently focused OS foreground window belongs to this process.
pub fn is_own_process_foreground() -> bool {
    ActiveFfi::is_own_process_foreground()
}

/// Returns `Some(true/false)` indicating whether the OS cursor currently lies inside our
/// floating window bounds (works reliably even when the window is unfocused), or `None`
/// when OS cursor queries are restricted (e.g. UIPI) or on platforms using toolkit hover events.
pub fn is_cursor_over_own_window() -> Option<bool> {
    ActiveFfi::is_cursor_over_own_window()
}

/// Updates the always-on-top z-order of the floating window without stealing focus.
pub fn set_own_window_topmost(topmost: bool) {
    ActiveFfi::set_own_window_topmost(topmost);
}

/// Raises the main floating window to the visual front of the desktop (even when Windows
/// ForegroundLock / UIPI prevents an unelevated process from stealing keyboard focus from an
/// elevated terminal/IDE) and requests foreground activation.
pub fn bring_own_window_to_front(keep_topmost: bool) {
    ActiveFfi::bring_own_window_to_front(keep_topmost);
}

/// Clears the cached transient tray popup HWND when the tray menu closes.
pub fn reset_transient_popup_hwnd() {
    ActiveFfi::reset_transient_popup_hwnd();
}

/// Disables OS DWM non-client shadow/rounding and installs `WM_NCHITTEST` pass-through
/// for the transparent outer shadow margin (`phys_shadow_margin`) and corner exterior
/// (`phys_corner_radius`), enabling arbitrary anti-aliased custom-rounded shadows.
pub fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
    ActiveFfi::configure_custom_shadow_window(phys_shadow_margin, phys_corner_radius);
}

/// Disables OS DWM shadow/rounding on the currently active transient popup window (such as the
/// custom-rendered tray context menu) without touching the main panel's cached HWND, and positions
/// it cleanly beside the physical anchor `(phys_anchor_x, phys_anchor_y)` inside the monitor work area.
pub fn configure_transient_popup_window(
    phys_anchor_x: i32,
    phys_anchor_y: i32,
    phys_visual_w: i32,
    phys_visual_h: i32,
    phys_shadow_margin: i32,
) {
    ActiveFfi::configure_transient_popup_window(
        phys_anchor_x,
        phys_anchor_y,
        phys_visual_w,
        phys_visual_h,
        phys_shadow_margin,
    );
}

/// Disables OS DWM non-client frame, default 1px border, and system rounding on active
/// desktop pin-sticker popup windows without touching cached main, hover-preview, or tray HWNDs.
pub fn configure_pin_sticker_window() {
    ActiveFfi::configure_pin_sticker_window();
}

/// Returns the current physical screen visual rect `(left, top, right, bottom)` of the main
/// floating window (excluding the transparent outer shadow margin).
pub fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
    ActiveFfi::own_window_visual_rect()
}

/// Returns the current OS cursor vertical coordinate in physical screen pixels.
pub fn cursor_screen_y() -> Option<i32> {
    ActiveFfi::cursor_screen_y()
}

/// Returns the current OS cursor `(x, y)` coordinates in physical screen pixels.
pub fn cursor_screen_pos() -> Option<(i32, i32)> {
    ActiveFfi::cursor_screen_pos()
}

/// Returns whether the primary (left) physical mouse button is currently held down.
pub fn is_left_mouse_button_down() -> bool {
    ActiveFfi::is_left_mouse_button_down()
}

/// Returns whether any physical mouse button (left, right, or middle) is currently held down,
/// used to detect deliberate clicks outside an unfocused floating panel.
pub fn is_any_mouse_button_down() -> bool {
    ActiveFfi::is_any_mouse_button_down()
}

/// Moves the floating window's visual top-left corner directly to `(phys_visual_x, phys_visual_y)`
/// without altering size, z-order, or focus (`SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE`),
/// enabling 1:1 zero-latency blind dragging from any surface or item row.
pub fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
    ActiveFfi::move_own_window_visual_to(phys_visual_x, phys_visual_y)
}

/// Returns the monitor work area `(left, top, right, bottom)` in physical screen pixels for the
/// monitor currently hosting the main floating window.
pub fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
    ActiveFfi::own_window_monitor_work_area()
}

/// Returns the monitor work area `(left, top, right, bottom)` in physical screen pixels for the
/// monitor currently hosting the OS mouse cursor (multi-monitor aware).
pub fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
    ActiveFfi::cursor_monitor_work_area()
}

/// Queries the foreground native text caret rectangle `(left, top, right, bottom)` in physical
/// screen pixels (Windows `GetGUIThreadInfo(0, ..)` + `ClientToScreen`). Returns `None` for
/// custom-rendered browser/Electron carets or unsupported platforms so callers fall back to cursor.
pub fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)> {
    ActiveFfi::foreground_caret_screen_rect()
}

/// Returns the monitor work area `(left, top, right, bottom)` in physical screen pixels for the
/// monitor containing or nearest to the physical point `(phys_x, phys_y)`.
pub fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
    ActiveFfi::monitor_work_area_at(phys_x, phys_y)
}

/// Returns the physical work areas `(left, top, right, bottom)` of all currently active monitors
/// for display hot-plug handling and off-screen saved-position protection.
pub fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
    ActiveFfi::all_monitor_work_areas()
}

/// Atomically applies exact physical visual bounds `(phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h)`
/// to the main floating window (accounting for outer transparent shadow margins and non-client delta)
/// without stealing focus.
pub fn apply_own_window_visual_bounds(
    phys_vis_x: i32,
    phys_vis_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    topmost: Option<bool>,
) -> bool {
    ActiveFfi::apply_own_window_visual_bounds(
        phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost,
    )
}

/// Forces an immediate synchronous repaint (`WM_PAINT`) of the main panel on Windows so a
/// newly resized/repositioned swapchain presents its pre-committed morph frame within the same
/// DWM composition cycle. Must only be called when no GPUI `App` borrow is active (e.g. outside
/// `window.update` inside an async task).
pub fn flush_own_window_paint() {
    ActiveFfi::flush_own_window_paint();
}

/// RAII guard for a zero-tear atomic window reposition/resize handoff on Windows.
///
/// While active, a native layered freeze-frame curtain covers the panel's exact pre-transition
/// screen pixels and the main HWND is DWM-cloaked (`DWMWA_CLOAK = TRUE`) so `SetWindowPos` and
/// DXGI `ResizeBuffers` happen invisibly without losing focus or shifting the old swapchain.
/// Calling [`Self::finish_after_paint`] waits for DWM to latch the freshly painted frame before
/// uncloaking and hiding the curtain; dropping early always uncloaks and hides the curtain safely.
#[derive(Debug)]
pub struct AtomicWindowTransitionGuard {
    active: bool,
}

impl AtomicWindowTransitionGuard {
    /// Returns `true` when the native freeze curtain and DWM cloak are actively engaged.
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Completes the atomic handoff after `SetWindowPos` + `flush_own_window_paint()` by waiting
    /// for DWM composition to latch the newly rendered swapchain, uncloaking the main window
    /// underneath the matching curtain, and then hiding the curtain seamlessly.
    pub fn finish_after_paint(mut self) {
        if self.active {
            self.active = false;
            ActiveFfi::finish_atomic_window_transition(true);
        }
    }
}

impl Drop for AtomicWindowTransitionGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            ActiveFfi::finish_atomic_window_transition(false);
        }
    }
}

/// Captures a freeze-frame curtain over `(phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h)`
/// (expanded by the native shadow margin) and DWM-cloaks the main window so an upcoming
/// origin-moving `SetWindowPos` + DXGI swapchain resize never flashes a torn frame.
///
/// Set `flush_before_capture = true` immediately after a closing animation's final present so
/// DWM composes the `p = 1.0` resting frame before the curtain snapshots the screen.
pub fn begin_atomic_window_transition(
    phys_vis_x: i32,
    phys_vis_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    flush_before_capture: bool,
) -> AtomicWindowTransitionGuard {
    let active = ActiveFfi::begin_atomic_window_transition(
        phys_vis_x,
        phys_vis_y,
        phys_vis_w,
        phys_vis_h,
        flush_before_capture,
    );
    AtomicWindowTransitionGuard { active }
}

/// Configures and positions the non-activating interactive hover preview popup window
/// beside the main floating panel (`gap_phys = 8px` logical scaled, vertically centered on
/// `phys_row_center_y`). Keeps the popup window at a constant `(phys_canvas_w, phys_canvas_h)`
/// size so switching between content types never triggers DXGI `ResizeBuffers` or layout drift,
/// while aligning the inner card flush to `main_l - gap` (left) or `main_r + gap` (right) and
/// passing through mouse hit-tests outside the active rounded card rectangle.
/// Returns `true` if placed on the left, `false` if flipped right.
pub fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
    ActiveFfi::position_hover_preview_popup(placement)
}

/// Returns `Some(true/false)` indicating whether the OS cursor currently lies inside the
/// visible interactive card region of the hover preview popup window, or `None` when OS cursor
/// queries are unavailable so callers fall back cleanly to toolkit hover state.
pub fn is_cursor_over_hover_preview() -> Option<bool> {
    ActiveFfi::is_cursor_over_hover_preview()
}

/// Returns the local timezone offset relative to UTC in seconds (e.g. `+28800` for `UTC+08:00`).
pub fn local_utc_offset_seconds() -> i32 {
    ActiveFfi::local_utc_offset_seconds()
}

/// Hides the cached hover preview popup window immediately (`SW_HIDE`) without destroying
/// its OS window or GPU swapchain so subsequent hovers display with sub-millisecond latency.
pub fn hide_hover_preview_popup() {
    ActiveFfi::hide_hover_preview_popup();
}

/// Activates the visible hover preview popup in-place (without moving, resizing, or altering
/// Z-order) when this process is already in the foreground, so GPUI finishes its asynchronous
/// window-activation / `bounds_changed` cycle before the user's first mouse-down text selection.
pub fn activate_hover_preview_popup() {
    ActiveFfi::activate_hover_preview_popup();
}

/// Smoothly hands OS foreground activation back to the main ClipboardX panel when the hover
/// preview popup is currently the active foreground window (never steals focus from other apps).
pub fn restore_main_window_focus_from_hover_preview() {
    ActiveFfi::restore_main_window_focus_from_hover_preview();
}

/// Clears the cached hover preview popup HWND when the preview window is destroyed.
pub fn reset_hover_preview_popup_hwnd() {
    ActiveFfi::reset_hover_preview_popup_hwnd();
}

/// Returns the current physical screen origin `(x, y)` of the floating window's *visual*
/// top-left corner (excluding the outer transparent shadow margin).
pub fn own_window_visual_origin() -> Option<(i32, i32)> {
    ActiveFfi::own_window_visual_origin()
}

/// Predicts the settled visual top-left origin `(x, y)` that `resize_own_window_clamped` will
/// choose without mutating the native HWND, allowing shell animations to lock the exact anchor
/// edge (`left` vs `right`) before resizing and eliminate 1-frame horizontal jump flashes.
pub fn predict_clamped_visual_origin(
    phys_visual_width: i32,
    phys_visual_height: i32,
    preferred_visual_origin: Option<(i32, i32)>,
    phys_edge_margin: i32,
) -> Option<(i32, i32)> {
    ActiveFfi::predict_clamped_visual_origin(
        phys_visual_width,
        phys_visual_height,
        preferred_visual_origin,
        phys_edge_margin,
    )
}

/// Atomically resizes the floating window to `(phys_visual_width, phys_visual_height)` while
/// keeping the visual rectangle inside the current monitor's work area (`phys_edge_margin`).
/// Prefers `preferred_visual_origin` (or the current visual top-left corner when `None`) and
/// pulls left/up only as needed to prevent edge clipping. Returns the settled visual origin.
pub fn resize_own_window_clamped(
    phys_visual_width: i32,
    phys_visual_height: i32,
    preferred_visual_origin: Option<(i32, i32)>,
    phys_edge_margin: i32,
) -> Option<(i32, i32)> {
    ActiveFfi::resize_own_window_clamped(
        phys_visual_width,
        phys_visual_height,
        preferred_visual_origin,
        phys_edge_margin,
    )
}

/// Lists deduplicated display/executable names of currently running desktop applications
/// with visible top-level windows, suitable for picking blacklist targets.
pub fn list_running_desktop_apps() -> Vec<String> {
    ActiveFfi::list_running_desktop_apps()
}

/// Checks whether Accessibility permission is granted for synthetic input injection.
pub fn is_accessibility_trusted() -> bool {
    ActiveFfi::is_accessibility_trusted()
}

/// Hints the OS to trim idle working-set pages while the app rests in capsule or tray standby.
pub fn trim_process_working_set() {
    ActiveFfi::trim_process_working_set();
}

/// RAII OS-level single-instance mutex guard released automatically when the process exits.
pub struct SingleInstanceGuard {
    inner: <ActiveFfi as PlatformFfi>::SingleInstanceHandle,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        ActiveFfi::release_single_instance(&mut self.inner);
    }
}

/// Attempts to claim the per-user ClipboardX single-instance lock.
/// Returns `None` if another ClipboardX process is already running in this user session.
pub fn try_acquire_single_instance() -> Option<SingleInstanceGuard> {
    ActiveFfi::try_acquire_single_instance().map(|inner| SingleInstanceGuard { inner })
}

/// Sends an OS-native atomic paste chord when supported (Windows `SendInput`), returning `None`
/// on platforms that delegate to the cross-platform input backend.
pub(crate) fn send_native_paste() -> Option<Result<(), PlatformError>> {
    ActiveFfi::send_native_paste()
}

/// Sends an OS-native atomic single-key tap (`Tab` / `Enter`) when supported (Windows `SendInput`),
/// returning `None` on platforms that delegate to the cross-platform input backend.
pub(crate) fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
    ActiveFfi::send_native_key_tap(key)
}

#[cfg(any(not(target_os = "windows"), test))]
pub(super) fn parse_utc_offset_z(raw: &str) -> i32 {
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

#[cfg(any(not(target_os = "windows"), test))]
pub(super) fn query_unix_utc_offset_seconds() -> i32 {
    use std::sync::OnceLock;

    static OFFSET_SECS: OnceLock<i32> = OnceLock::new();
    *OFFSET_SECS.get_or_init(|| {
        let Ok(out) = std::process::Command::new("date").arg("+%z").output() else {
            return 0;
        };
        let raw = String::from_utf8_lossy(&out.stdout);
        parse_utc_offset_z(&raw)
    })
}

#[cfg(any(all(unix, not(target_os = "macos")), test))]
pub(super) fn is_wayland_session_vars(
    has_wayland_display: bool,
    xdg_session_type: Option<&str>,
) -> bool {
    has_wayland_display
        || xdg_session_type
            .map(|s| s.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    type ScreenRect = (i32, i32, i32, i32);
    type ScreenPoint = (i32, i32);

    /// Compile-time contract assertion ensuring any OS backend implements the complete
    /// `PlatformFfi` surface with exact signatures.
    fn assert_platform_ffi_contract<T: PlatformFfi>() {
        let _: fn() -> bool = T::has_confidential_clipboard_marker;
        let _: fn() -> ActiveWindowInfo = T::query_active_window_info;
        let _: fn() -> Option<ForegroundWindowToken> = T::capture_foreground_window;
        let _: fn(ForegroundWindowToken) -> Result<(), PlatformError> =
            T::restore_foreground_window;
        let _: fn(&str) -> bool = T::is_hotkey_modifier_held;
        let _: fn(&str) -> bool = T::is_hotkey_main_key_held;
        let _: fn() -> bool = T::are_any_modifiers_held;
        let _: fn() -> bool = T::is_restricted_wayland;
        let _: fn() = T::begin_native_window_drag;
        let _: fn(WindowResizeEdge) = T::begin_native_window_resize;
        let _: fn() = T::remember_own_window_hwnd;
        let _: fn() = T::reset_own_window_hwnd;
        let _: fn() = T::register_hover_preview_hwnd;
        let _: fn() = T::register_tray_popup_hwnd;
        let _: fn() -> bool = T::is_own_process_foreground;
        let _: fn() -> Option<bool> = T::is_cursor_over_own_window;
        let _: fn(bool) = T::set_own_window_topmost;
        let _: fn(bool) = T::bring_own_window_to_front;
        let _: fn() = T::reset_transient_popup_hwnd;
        let _: fn(i32, i32) = T::configure_custom_shadow_window;
        let _: fn(i32, i32, i32, i32, i32) = T::configure_transient_popup_window;
        let _: fn() = T::configure_pin_sticker_window;
        let _: fn() -> Option<ScreenRect> = T::own_window_visual_rect;
        let _: fn() -> Option<i32> = T::cursor_screen_y;
        let _: fn() -> Option<ScreenPoint> = T::cursor_screen_pos;
        let _: fn() -> bool = T::is_left_mouse_button_down;
        let _: fn() -> bool = T::is_any_mouse_button_down;
        let _: fn(i32, i32) -> bool = T::move_own_window_visual_to;
        let _: fn() -> Option<ScreenRect> = T::own_window_monitor_work_area;
        let _: fn() -> Option<ScreenRect> = T::cursor_monitor_work_area;
        let _: fn() -> Option<ScreenRect> = T::foreground_caret_screen_rect;
        let _: fn(i32, i32) -> Option<ScreenRect> = T::monitor_work_area_at;
        let _: fn() -> Vec<ScreenRect> = T::all_monitor_work_areas;
        let _: fn(i32, i32, i32, i32, Option<bool>) -> bool = T::apply_own_window_visual_bounds;
        let _: fn(HoverPopupPlacement) -> bool = T::position_hover_preview_popup;
        let _: fn() -> Option<bool> = T::is_cursor_over_hover_preview;
        let _: fn() -> i32 = T::local_utc_offset_seconds;
        let _: fn() = T::hide_hover_preview_popup;
        let _: fn() = T::activate_hover_preview_popup;
        let _: fn() = T::restore_main_window_focus_from_hover_preview;
        let _: fn() = T::reset_hover_preview_popup_hwnd;
        let _: fn() -> Option<ScreenPoint> = T::own_window_visual_origin;
        let _: fn(i32, i32, Option<ScreenPoint>, i32) -> Option<ScreenPoint> =
            T::predict_clamped_visual_origin;
        let _: fn(i32, i32, Option<ScreenPoint>, i32) -> Option<ScreenPoint> =
            T::resize_own_window_clamped;
        let _: fn() -> Vec<String> = T::list_running_desktop_apps;
        let _: fn() -> bool = T::is_accessibility_trusted;
        let _: fn() = T::trim_process_working_set;
        let _: fn() -> Option<T::SingleInstanceHandle> = T::try_acquire_single_instance;
        let _: fn(&mut T::SingleInstanceHandle) = T::release_single_instance;
        let _: fn() -> Option<Result<(), PlatformError>> = T::send_native_paste;
        let _: fn(SimulatedKey) -> Option<Result<(), PlatformError>> = T::send_native_key_tap;
    }

    #[test]
    fn active_and_linux_backends_satisfy_full_ffi_contract() {
        assert_platform_ffi_contract::<ActiveFfi>();
        assert_platform_ffi_contract::<linux::LinuxFfi>();

        // Verify Linux fallback defaults preserve expected cross-platform invariants.
        assert!(linux::LinuxFfi::is_left_mouse_button_down());
        assert!(!linux::LinuxFfi::is_any_mouse_button_down());
        assert!(linux::LinuxFfi::is_accessibility_trusted());
        assert_eq!(linux::LinuxFfi::foreground_caret_screen_rect(), None);
        assert_eq!(linux::LinuxFfi::monitor_work_area_at(0, 0), None);
        assert!(linux::LinuxFfi::all_monitor_work_areas().is_empty());
        assert!(linux::LinuxFfi::send_native_key_tap(SimulatedKey::Tab).is_none());
        assert!(linux::LinuxFfi::position_hover_preview_popup(
            HoverPopupPlacement {
                phys_canvas_w: 320,
                phys_canvas_h: 240,
                phys_card_w: 300,
                phys_card_h: 220,
                phys_card_radius: 10,
                phys_shadow_margin: 12,
                phys_row_center_y: 120,
                gap_phys: 8,
            }
        ));
        let mut handle = linux::LinuxFfi::try_acquire_single_instance();
        assert!(handle.is_some());
        if let Some(ref mut guard) = handle {
            linux::LinuxFfi::release_single_instance(guard);
        }
    }

    #[test]
    fn parses_unix_date_z_utc_offsets() {
        assert_eq!(parse_utc_offset_z("+0800\n"), 8 * 3600);
        assert_eq!(parse_utc_offset_z("-0530"), -(5 * 3600 + 30 * 60));
        assert_eq!(parse_utc_offset_z("+0000"), 0);
        assert_eq!(parse_utc_offset_z("invalid"), 0);
        assert_eq!(parse_utc_offset_z(""), 0);
    }

    #[test]
    fn detects_wayland_session_from_env_vars() {
        assert!(is_wayland_session_vars(true, None));
        assert!(is_wayland_session_vars(true, Some("x11")));
        assert!(is_wayland_session_vars(false, Some("wayland")));
        assert!(is_wayland_session_vars(false, Some("Wayland")));
        assert!(!is_wayland_session_vars(false, Some("x11")));
        assert!(!is_wayland_session_vars(false, None));
    }
}
