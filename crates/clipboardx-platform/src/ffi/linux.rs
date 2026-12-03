//! Linux / Unix (non-macOS) implementation of [`super::PlatformFfi`].
//!
//! Dynamically loads `libX11.so.6` (and optional `libXrandr.so.2`) at runtime via `dlopen` so
//! X11/XWayland sessions get full EWMH window/focus/monitor/input/drag-and-drop capabilities while
//! pure Wayland sessions without X11 libraries degrade cleanly without startup link failures.
//! Single-instance locking uses Rust's cross-platform kernel file lock (`File::try_lock`).

use clipboardx_model::{ForegroundWindowToken, PlatformError, SimulatedKey};

use super::shared::FileSingleInstanceLock;
use super::{
    ActiveWindowInfo, HoverPopupPlacement, PlatformFfi, WindowResizeEdge, is_wayland_session_vars,
    query_unix_utc_offset_seconds,
};

pub(super) struct LinuxFfi;

pub(super) struct SingleInstanceHandle(FileSingleInstanceLock);

impl PlatformFfi for LinuxFfi {
    type SingleInstanceHandle = SingleInstanceHandle;

    fn has_confidential_clipboard_marker() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::has_confidential_clipboard_marker()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn query_active_window_info() -> ActiveWindowInfo {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::query_active_window_info()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            ActiveWindowInfo {
                app_name: None,
                app_id: None,
            }
        }
    }

    fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::capture_foreground_window()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::restore_foreground_window(token)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = token;
            Ok(())
        }
    }

    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_hotkey_modifier_held(hotkey_spec)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = hotkey_spec;
            false
        }
    }

    fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_hotkey_main_key_held(hotkey_spec)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = hotkey_spec;
            false
        }
    }

    fn are_any_modifiers_held() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::are_any_modifiers_held()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn is_restricted_wayland() -> bool {
        let has_wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
        is_wayland_session_vars(has_wayland_display, xdg_session_type.as_deref())
    }

    fn begin_native_window_drag() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::begin_native_window_drag();
        }
    }

    fn begin_native_window_resize(edge: WindowResizeEdge) {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::begin_native_window_resize(edge);
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = edge;
        }
    }

    fn remember_own_window_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::remember_own_window_hwnd();
        }
    }

    fn reset_own_window_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::reset_own_window_hwnd();
        }
    }

    fn register_hover_preview_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::register_hover_preview_hwnd();
        }
    }

    fn register_tray_popup_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::register_tray_popup_hwnd();
        }
    }

    fn is_own_process_foreground() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_own_process_foreground()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn is_cursor_over_own_window() -> Option<bool> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_cursor_over_own_window()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn set_own_window_topmost(topmost: bool) {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::set_own_window_topmost(topmost);
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = topmost;
        }
    }

    fn bring_own_window_to_front(keep_topmost: bool) {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::bring_own_window_to_front(keep_topmost);
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = keep_topmost;
        }
    }

    fn reset_transient_popup_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::reset_transient_popup_hwnd();
        }
    }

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
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::configure_transient_popup_window(
                phys_anchor_x,
                phys_anchor_y,
                phys_visual_w,
                phys_visual_h,
                phys_shadow_margin,
            );
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (
                phys_anchor_x,
                phys_anchor_y,
                phys_visual_w,
                phys_visual_h,
                phys_shadow_margin,
            );
        }
    }

    fn configure_pin_sticker_window() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::configure_pin_sticker_window();
        }
    }

    fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::own_window_visual_rect()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn cursor_screen_y() -> Option<i32> {
        Self::cursor_screen_pos().map(|(_, y)| y)
    }

    fn cursor_screen_pos() -> Option<(i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::cursor_screen_pos()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn is_left_mouse_button_down() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_left_mouse_button_down()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            true
        }
    }

    fn is_any_mouse_button_down() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_any_mouse_button_down()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::move_own_window_visual_to(phys_visual_x, phys_visual_y)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (phys_visual_x, phys_visual_y);
            false
        }
    }

    fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::own_window_monitor_work_area()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::cursor_monitor_work_area()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)> {
        None
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::monitor_work_area_at(phys_x, phys_y)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (phys_x, phys_y);
            None
        }
    }

    fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::all_monitor_work_areas()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            Vec::new()
        }
    }

    fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::apply_own_window_visual_bounds(
                phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost,
            )
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost);
            false
        }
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
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::position_hover_preview_popup(placement)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = placement;
            true
        }
    }

    fn is_cursor_over_hover_preview() -> Option<bool> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::is_cursor_over_hover_preview()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            None
        }
    }

    fn local_utc_offset_seconds() -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn hide_hover_preview_popup() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::hide_hover_preview_popup();
        }
    }

    fn activate_hover_preview_popup() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::activate_hover_preview_popup();
        }
    }

    fn restore_main_window_focus_from_hover_preview() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::restore_main_window_focus_from_hover_preview();
        }
    }

    fn reset_hover_preview_popup_hwnd() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::reset_hover_preview_popup_hwnd();
        }
    }

    fn own_window_visual_origin() -> Option<(i32, i32)> {
        Self::own_window_visual_rect().map(|(l, t, _, _)| (l, t))
    }

    fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::predict_clamped_visual_origin(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            );
            None
        }
    }

    fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::resize_own_window_clamped(
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            )
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (
                phys_visual_width,
                phys_visual_height,
                preferred_visual_origin,
                phys_edge_margin,
            );
            None
        }
    }

    fn list_running_desktop_apps() -> Vec<String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::list_running_desktop_apps()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            Vec::new()
        }
    }

    fn is_accessibility_trusted() -> bool {
        true
    }

    fn trim_process_working_set() {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            x11_native::trim_process_working_set();
        }
    }

    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle> {
        FileSingleInstanceLock::try_acquire_default().map(SingleInstanceHandle)
    }

    fn release_single_instance(handle: &mut Self::SingleInstanceHandle) {
        handle.0.release();
    }

    fn send_native_paste() -> Option<Result<(), PlatformError>> {
        None
    }

    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        let _ = key;
        None
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(unsafe_code)]
mod x11_native {
    use std::collections::{BTreeSet, HashMap};
    use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
    use std::ptr::{null, null_mut};
    use std::sync::{Mutex, Once, OnceLock};
    use std::time::{Duration, Instant};

    use clipboardx_model::{ForegroundWindowToken, PlatformError};

    use super::super::shared::{
        SharedWindowRole, SharedWindowRoleRegistry, clamp_origin_in_work_area,
        compute_hover_popup_layout, compute_transient_popup_origin,
        intersect_monitor_with_workarea, is_linux_confidential_target_name,
        parse_net_workarea_quads, parse_wm_class_bytes, point_in_rect, select_work_area_for_point,
        x11_keymap_has_keycode, x11_keysym_for_code, x11_moveresize_direction,
    };
    use super::super::{ActiveWindowInfo, HoverPopupPlacement, WindowResizeEdge};
    use crate::hotkey::parse_hotkey_spec;

    const RTLD_LAZY: c_int = 1;
    const RTLD_LOCAL: c_int = 0;
    const CURRENT_TIME: c_ulong = 0;
    const NONE: c_ulong = 0;
    const ANY_PROPERTY_TYPE: c_ulong = 0;
    const XA_ATOM: c_ulong = 4;
    const XA_CARDINAL: c_ulong = 6;
    const XA_WINDOW: c_ulong = 33;
    const REVERT_TO_POINTER_ROOT: c_int = 1;
    const CLIENT_MESSAGE: c_int = 33;
    const SELECTION_NOTIFY: c_int = 31;
    const SUBSTRUCTURE_REDIRECT_MASK: c_long = 1 << 20;
    const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;
    const BUTTON1_MASK: c_uint = 1 << 8;
    const BUTTON2_MASK: c_uint = 1 << 9;
    const BUTTON3_MASK: c_uint = 1 << 10;
    const NET_WM_MOVERESIZE_MOVE: c_long = 8;

    const XK_SHIFT_L: c_ulong = 0xFFE1;
    const XK_SHIFT_R: c_ulong = 0xFFE2;
    const XK_CONTROL_L: c_ulong = 0xFFE3;
    const XK_CONTROL_R: c_ulong = 0xFFE4;
    const XK_ALT_L: c_ulong = 0xFFE9;
    const XK_ALT_R: c_ulong = 0xFFEA;
    const XK_SUPER_L: c_ulong = 0xFFEB;
    const XK_SUPER_R: c_ulong = 0xFFEC;

    type XErrorHandler = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

    unsafe extern "C" fn x11_ignore_error(_dpy: *mut c_void, _err: *mut c_void) -> c_int {
        0
    }

    #[cfg(target_pointer_width = "64")]
    const fn ulong_to_u64(v: c_ulong) -> u64 {
        v
    }
    #[cfg(not(target_pointer_width = "64"))]
    const fn ulong_to_u64(v: c_ulong) -> u64 {
        v as u64
    }

    #[cfg(target_pointer_width = "64")]
    const fn u64_to_ulong(v: u64) -> c_ulong {
        v
    }
    #[cfg(not(target_pointer_width = "64"))]
    const fn u64_to_ulong(v: u64) -> c_ulong {
        v as c_ulong
    }

    #[cfg(target_pointer_width = "64")]
    const fn i64_to_clong(v: i64) -> c_long {
        v
    }
    #[cfg(not(target_pointer_width = "64"))]
    const fn i64_to_clong(v: i64) -> c_long {
        v as c_long
    }

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageData {
        l: [c_long; 5],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        message_type: c_ulong,
        format: c_int,
        data: XClientMessageData,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XSelectionEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        requestor: c_ulong,
        selection: c_ulong,
        target: c_ulong,
        property: c_ulong,
        time: c_ulong,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union XEvent {
        event_type: c_int,
        client: XClientMessageEvent,
        sel_notify: XSelectionEvent,
        pad: [c_long; 24],
    }

    #[repr(C)]
    struct XrrMonitorInfo {
        name: c_ulong,
        primary: c_int,
        automatic: c_int,
        noutput: c_int,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        mwidth: c_int,
        mheight: c_int,
        outputs: *mut c_ulong,
    }

    struct X11Api {
        open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
        close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
        set_error_handler: unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>,
        default_root_window: unsafe extern "C" fn(*mut c_void) -> c_ulong,
        default_screen: unsafe extern "C" fn(*mut c_void) -> c_int,
        display_width: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
        display_height: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
        intern_atom: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong,
        get_atom_name: unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_char,
        get_selection_owner: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong,
        get_window_property: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_ulong,
            c_long,
            c_long,
            c_int,
            c_ulong,
            *mut c_ulong,
            *mut c_int,
            *mut c_ulong,
            *mut c_ulong,
            *mut *mut c_uchar,
        ) -> c_int,
        query_pointer: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            *mut c_ulong,
            *mut c_ulong,
            *mut c_int,
            *mut c_int,
            *mut c_int,
            *mut c_int,
            *mut c_uint,
        ) -> c_int,
        query_keymap: unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int,
        keysym_to_keycode: unsafe extern "C" fn(*mut c_void, c_ulong) -> u8,
        get_geometry: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            *mut c_ulong,
            *mut c_int,
            *mut c_int,
            *mut c_uint,
            *mut c_uint,
            *mut c_uint,
            *mut c_uint,
        ) -> c_int,
        translate_coordinates: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_ulong,
            c_int,
            c_int,
            *mut c_int,
            *mut c_int,
            *mut c_ulong,
        ) -> c_int,
        move_window: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int,
        move_resize_window:
            unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int,
        raise_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        map_raised: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        unmap_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        set_input_focus: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_ulong) -> c_int,
        get_input_focus: unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int,
        send_event: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_long, *mut XEvent) -> c_int,
        create_simple_window: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_int,
            c_uint,
            c_uint,
            c_uint,
            c_ulong,
            c_ulong,
        ) -> c_ulong,
        destroy_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        convert_selection:
            unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong, c_ulong, c_ulong) -> c_int,
        pending: unsafe extern "C" fn(*mut c_void) -> c_int,
        next_event: unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int,
        flush: unsafe extern "C" fn(*mut c_void) -> c_int,
        free: unsafe extern "C" fn(*mut c_void) -> c_int,
        xrr_get_monitors: Option<
            unsafe extern "C" fn(*mut c_void, c_ulong, c_int, *mut c_int) -> *mut XrrMonitorInfo,
        >,
        xrr_free_monitors: Option<unsafe extern "C" fn(*mut XrrMonitorInfo)>,
    }

    // SAFETY: Function pointers loaded from `libX11.so.6` / `libXrandr.so.2` are immutable for process lifetime.
    unsafe impl Send for X11Api {}
    // SAFETY: All accesses to shared `Display*` are serialized by `SHARED_SESSION`'s `Mutex`.
    unsafe impl Sync for X11Api {}

    struct SharedX11Conn {
        api: &'static X11Api,
        dpy: *mut c_void,
        atoms: HashMap<&'static str, c_ulong>,
    }

    // SAFETY: `SharedX11Conn` is exclusively owned inside `SHARED_SESSION: Mutex<Option<SharedX11Conn>>`
    // so only one thread ever calls Xlib on `dpy` at a time.
    unsafe impl Send for SharedX11Conn {}

    impl Drop for SharedX11Conn {
        fn drop(&mut self) {
            if !self.dpy.is_null() {
                // SAFETY: Closes the X11 Display opened in `SharedX11Conn`.
                unsafe {
                    let _ = (self.api.close_display)(self.dpy);
                }
                self.dpy = null_mut();
            }
        }
    }

    static X11_API: OnceLock<Option<X11Api>> = OnceLock::new();
    static SHARED_SESSION: Mutex<Option<SharedX11Conn>> = Mutex::new(None);
    static WINDOW_ROLES: SharedWindowRoleRegistry = SharedWindowRoleRegistry::new();
    static HOVER_CARD_RECT_PHYS: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

    fn x11() -> Option<&'static X11Api> {
        std::env::var_os("DISPLAY")?;
        X11_API
            .get_or_init(|| {
                // SAFETY: Dynamically resolves standard libX11 / optional libXrandr symbols once
                // and installs a non-fatal error handler so stale `BadWindow` races never abort.
                unsafe {
                    let lib = dlopen(c"libX11.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                    if lib.is_null() {
                        return None;
                    }
                    macro_rules! sym {
                        ($name:expr, $ty:ty) => {{
                            let p = dlsym(lib, $name.as_ptr());
                            if p.is_null() {
                                return None;
                            }
                            std::mem::transmute::<*mut c_void, $ty>(p)
                        }};
                    }

                    let xrr = dlopen(c"libXrandr.so.2".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                    let (xrr_get_monitors, xrr_free_monitors) = if !xrr.is_null() {
                        let g = dlsym(xrr, c"XRRGetMonitors".as_ptr());
                        let f = dlsym(xrr, c"XRRFreeMonitors".as_ptr());
                        if !g.is_null() && !f.is_null() {
                            (
                                Some(std::mem::transmute::<
                                    *mut c_void,
                                    unsafe extern "C" fn(
                                        *mut c_void,
                                        c_ulong,
                                        c_int,
                                        *mut c_int,
                                    )
                                        -> *mut XrrMonitorInfo,
                                >(g)),
                                Some(std::mem::transmute::<
                                    *mut c_void,
                                    unsafe extern "C" fn(*mut XrrMonitorInfo),
                                >(f)),
                            )
                        } else {
                            (None, None)
                        }
                    } else {
                        (None, None)
                    };

                    let api = X11Api {
                        open_display: sym!(
                            c"XOpenDisplay",
                            unsafe extern "C" fn(*const c_char) -> *mut c_void
                        ),
                        close_display: sym!(
                            c"XCloseDisplay",
                            unsafe extern "C" fn(*mut c_void) -> c_int
                        ),
                        set_error_handler: sym!(
                            c"XSetErrorHandler",
                            unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>
                        ),
                        default_root_window: sym!(
                            c"XDefaultRootWindow",
                            unsafe extern "C" fn(*mut c_void) -> c_ulong
                        ),
                        default_screen: sym!(
                            c"XDefaultScreen",
                            unsafe extern "C" fn(*mut c_void) -> c_int
                        ),
                        display_width: sym!(
                            c"XDisplayWidth",
                            unsafe extern "C" fn(*mut c_void, c_int) -> c_int
                        ),
                        display_height: sym!(
                            c"XDisplayHeight",
                            unsafe extern "C" fn(*mut c_void, c_int) -> c_int
                        ),
                        intern_atom: sym!(
                            c"XInternAtom",
                            unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong
                        ),
                        get_atom_name: sym!(
                            c"XGetAtomName",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_char
                        ),
                        get_selection_owner: sym!(
                            c"XGetSelectionOwner",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong
                        ),
                        get_window_property: sym!(
                            c"XGetWindowProperty",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                c_ulong,
                                c_long,
                                c_long,
                                c_int,
                                c_ulong,
                                *mut c_ulong,
                                *mut c_int,
                                *mut c_ulong,
                                *mut c_ulong,
                                *mut *mut c_uchar,
                            ) -> c_int
                        ),
                        query_pointer: sym!(
                            c"XQueryPointer",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                *mut c_ulong,
                                *mut c_ulong,
                                *mut c_int,
                                *mut c_int,
                                *mut c_int,
                                *mut c_int,
                                *mut c_uint,
                            ) -> c_int
                        ),
                        query_keymap: sym!(
                            c"XQueryKeymap",
                            unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int
                        ),
                        keysym_to_keycode: sym!(
                            c"XKeysymToKeycode",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> u8
                        ),
                        get_geometry: sym!(
                            c"XGetGeometry",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                *mut c_ulong,
                                *mut c_int,
                                *mut c_int,
                                *mut c_uint,
                                *mut c_uint,
                                *mut c_uint,
                                *mut c_uint,
                            ) -> c_int
                        ),
                        translate_coordinates: sym!(
                            c"XTranslateCoordinates",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                c_ulong,
                                c_int,
                                c_int,
                                *mut c_int,
                                *mut c_int,
                                *mut c_ulong,
                            ) -> c_int
                        ),
                        move_window: sym!(
                            c"XMoveWindow",
                            unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int
                        ),
                        move_resize_window: sym!(
                            c"XMoveResizeWindow",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                c_int,
                                c_int,
                                c_uint,
                                c_uint,
                            ) -> c_int
                        ),
                        raise_window: sym!(
                            c"XRaiseWindow",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                        ),
                        map_raised: sym!(
                            c"XMapRaised",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                        ),
                        unmap_window: sym!(
                            c"XUnmapWindow",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                        ),
                        set_input_focus: sym!(
                            c"XSetInputFocus",
                            unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_ulong) -> c_int
                        ),
                        get_input_focus: sym!(
                            c"XGetInputFocus",
                            unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int
                        ),
                        send_event: sym!(
                            c"XSendEvent",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                c_int,
                                c_long,
                                *mut XEvent,
                            ) -> c_int
                        ),
                        create_simple_window: sym!(
                            c"XCreateSimpleWindow",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                c_int,
                                c_int,
                                c_uint,
                                c_uint,
                                c_uint,
                                c_ulong,
                                c_ulong,
                            ) -> c_ulong
                        ),
                        destroy_window: sym!(
                            c"XDestroyWindow",
                            unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                        ),
                        convert_selection: sym!(
                            c"XConvertSelection",
                            unsafe extern "C" fn(
                                *mut c_void,
                                c_ulong,
                                c_ulong,
                                c_ulong,
                                c_ulong,
                                c_ulong,
                            ) -> c_int
                        ),
                        pending: sym!(c"XPending", unsafe extern "C" fn(*mut c_void) -> c_int),
                        next_event: sym!(
                            c"XNextEvent",
                            unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int
                        ),
                        flush: sym!(c"XFlush", unsafe extern "C" fn(*mut c_void) -> c_int),
                        free: sym!(c"XFree", unsafe extern "C" fn(*mut c_void) -> c_int),
                        xrr_get_monitors,
                        xrr_free_monitors,
                    };
                    static INSTALL_ERR_HANDLER: Once = Once::new();
                    INSTALL_ERR_HANDLER.call_once(|| {
                        let _ = (api.set_error_handler)(Some(x11_ignore_error));
                    });
                    Some(api)
                }
            })
            .as_ref()
    }

    fn with_x11<R>(f: impl FnOnce(&mut SharedX11Conn) -> R) -> Option<R> {
        let api = x11()?;
        let mut guard = SHARED_SESSION.lock().ok()?;
        if guard.is_none() {
            // SAFETY: Opens one persistent X11 Display connection serialized by `SHARED_SESSION`.
            let dpy = unsafe { (api.open_display)(null()) };
            if dpy.is_null() {
                return None;
            }
            *guard = Some(SharedX11Conn {
                api,
                dpy,
                atoms: HashMap::with_capacity(16),
            });
        }
        guard.as_mut().map(f)
    }

    impl SharedX11Conn {
        fn root(&self) -> c_ulong {
            // SAFETY: `self.dpy` is a valid open X11 Display.
            unsafe { (self.api.default_root_window)(self.dpy) }
        }

        fn atom(&mut self, name: &'static str) -> c_ulong {
            if let Some(&cached) = self.atoms.get(name) {
                return cached;
            }
            let Ok(cstr) = CString::new(name) else {
                return NONE;
            };
            // SAFETY: `self.dpy` is valid and `cstr` is NUL-terminated.
            let id = unsafe { (self.api.intern_atom)(self.dpy, cstr.as_ptr(), 0) };
            if id != NONE {
                self.atoms.insert(name, id);
            }
            id
        }

        fn read_u64_prop(&self, win: c_ulong, prop: c_ulong, req_type: c_ulong) -> Vec<u64> {
            let mut actual_type: c_ulong = 0;
            let mut actual_format: c_int = 0;
            let mut nitems: c_ulong = 0;
            let mut bytes_after: c_ulong = 0;
            let mut data: *mut c_uchar = null_mut();
            // SAFETY: Queries 32-bit property array on `win` and immediately copies + frees Xlib buffer.
            let status = unsafe {
                (self.api.get_window_property)(
                    self.dpy,
                    win,
                    prop,
                    0,
                    4096,
                    0,
                    req_type,
                    &mut actual_type,
                    &mut actual_format,
                    &mut nitems,
                    &mut bytes_after,
                    &mut data,
                )
            };
            if status != 0 || data.is_null() {
                return Vec::new();
            }
            let mut out = Vec::new();
            if actual_format == 32 && nitems > 0 {
                let count = nitems as usize;
                out.reserve(count);
                let step = std::mem::size_of::<c_ulong>();
                for i in 0..count {
                    // SAFETY: Xlib stores format-32 properties as `count` packed `c_ulong` values;
                    // `read_unaligned` avoids alignment UB regardless of allocator guarantees.
                    let val =
                        unsafe { std::ptr::read_unaligned(data.add(i * step).cast::<c_ulong>()) };
                    out.push(ulong_to_u64(val));
                }
            }
            // SAFETY: Frees Xlib-allocated property buffer.
            unsafe {
                let _ = (self.api.free)(data.cast());
            }
            out
        }

        fn read_bytes_prop(&self, win: c_ulong, prop: c_ulong) -> Vec<u8> {
            let mut actual_type: c_ulong = 0;
            let mut actual_format: c_int = 0;
            let mut nitems: c_ulong = 0;
            let mut bytes_after: c_ulong = 0;
            let mut data: *mut c_uchar = null_mut();
            // SAFETY: Queries 8-bit property bytes on `win` and immediately copies + frees Xlib buffer.
            let status = unsafe {
                (self.api.get_window_property)(
                    self.dpy,
                    win,
                    prop,
                    0,
                    1024,
                    0,
                    ANY_PROPERTY_TYPE,
                    &mut actual_type,
                    &mut actual_format,
                    &mut nitems,
                    &mut bytes_after,
                    &mut data,
                )
            };
            if status != 0 || data.is_null() {
                return Vec::new();
            }
            let out = if actual_format == 8 && nitems > 0 {
                // SAFETY: `actual_format == 8` yields `nitems` readable bytes.
                unsafe { std::slice::from_raw_parts(data, nitems as usize) }.to_vec()
            } else {
                Vec::new()
            };
            // SAFETY: Frees Xlib-allocated property buffer.
            unsafe {
                let _ = (self.api.free)(data.cast());
            }
            out
        }

        fn active_window(&mut self) -> Option<c_ulong> {
            let atom = self.atom("_NET_ACTIVE_WINDOW");
            let vals = self.read_u64_prop(self.root(), atom, XA_WINDOW);
            if let Some(&w) = vals.first()
                && w != 0
            {
                return Some(u64_to_ulong(w));
            }
            let mut focus_win: c_ulong = 0;
            let mut revert: c_int = 0;
            // SAFETY: Falls back to `XGetInputFocus` when WM does not publish `_NET_ACTIVE_WINDOW`.
            unsafe {
                let _ = (self.api.get_input_focus)(self.dpy, &mut focus_win, &mut revert);
            }
            if focus_win > 1 { Some(focus_win) } else { None }
        }

        fn window_pid(&mut self, win: c_ulong) -> Option<u32> {
            let atom = self.atom("_NET_WM_PID");
            self.read_u64_prop(win, atom, XA_CARDINAL)
                .first()
                .and_then(|&v| u32::try_from(v).ok())
                .filter(|&pid| pid > 0)
        }

        fn window_rect(&self, win: c_ulong) -> Option<(i32, i32, i32, i32)> {
            let mut geom_root: c_ulong = 0;
            let mut x: c_int = 0;
            let mut y: c_int = 0;
            let mut w: c_uint = 0;
            let mut h: c_uint = 0;
            let mut border: c_uint = 0;
            let mut depth: c_uint = 0;
            // SAFETY: Queries window dimensions and translates `(0, 0)` into root coordinates.
            let ok = unsafe {
                (self.api.get_geometry)(
                    self.dpy,
                    win,
                    &mut geom_root,
                    &mut x,
                    &mut y,
                    &mut w,
                    &mut h,
                    &mut border,
                    &mut depth,
                )
            };
            if ok == 0 || w == 0 || h == 0 {
                return None;
            }
            let mut root_x: c_int = 0;
            let mut root_y: c_int = 0;
            let mut child: c_ulong = 0;
            let tr = unsafe {
                (self.api.translate_coordinates)(
                    self.dpy,
                    win,
                    self.root(),
                    0,
                    0,
                    &mut root_x,
                    &mut root_y,
                    &mut child,
                )
            };
            if tr == 0 {
                return None;
            }
            Some((
                root_x,
                root_y,
                root_x.saturating_add(w as i32),
                root_y.saturating_add(h as i32),
            ))
        }

        fn send_root_client_msg(&self, target_win: c_ulong, msg_type: c_ulong, data: [c_long; 5]) {
            let mut ev = XEvent {
                client: XClientMessageEvent {
                    event_type: CLIENT_MESSAGE,
                    serial: 0,
                    send_event: 1,
                    display: self.dpy,
                    window: target_win,
                    message_type: msg_type,
                    format: 32,
                    data: XClientMessageData { l: data },
                },
            };
            // SAFETY: Sends a standard EWMH `ClientMessage` to the root window.
            unsafe {
                let _ = (self.api.send_event)(
                    self.dpy,
                    self.root(),
                    0,
                    SUBSTRUCTURE_REDIRECT_MASK | SUBSTRUCTURE_NOTIFY_MASK,
                    &mut ev,
                );
                let _ = (self.api.flush)(self.dpy);
            }
        }

        fn query_pointer_root(&self) -> Option<(i32, i32, c_uint)> {
            let mut qr_root: c_ulong = 0;
            let mut qr_child: c_ulong = 0;
            let mut rx: c_int = 0;
            let mut ry: c_int = 0;
            let mut wx: c_int = 0;
            let mut wy: c_int = 0;
            let mut mask: c_uint = 0;
            // SAFETY: Read-only root pointer coordinate and button mask query.
            let ok = unsafe {
                (self.api.query_pointer)(
                    self.dpy,
                    self.root(),
                    &mut qr_root,
                    &mut qr_child,
                    &mut rx,
                    &mut ry,
                    &mut wx,
                    &mut wy,
                    &mut mask,
                )
            };
            if ok != 0 { Some((rx, ry, mask)) } else { None }
        }

        fn find_own_window_for_role(&mut self, role: SharedWindowRole) -> Option<c_ulong> {
            let self_pid = std::process::id();
            if let Some(active) = self.active_window()
                && self.window_pid(active) == Some(self_pid)
                && !WINDOW_ROLES.is_reserved_for_other_role(active as usize, role)
            {
                return Some(active);
            }
            let client_list_atom = self.atom("_NET_CLIENT_LIST");
            let clients = self.read_u64_prop(self.root(), client_list_atom, XA_WINDOW);
            for &raw in clients.iter().rev() {
                let win = u64_to_ulong(raw);
                if win != 0
                    && self.window_pid(win) == Some(self_pid)
                    && !WINDOW_ROLES.is_reserved_for_other_role(win as usize, role)
                {
                    return Some(win);
                }
            }
            None
        }

        fn resolve_role(&mut self, role: SharedWindowRole) -> Option<c_ulong> {
            let cached = WINDOW_ROLES.get(role) as c_ulong;
            if cached != 0 && self.window_rect(cached).is_some() {
                return Some(cached);
            }
            if role == SharedWindowRole::Main
                && let Some(found) = self.find_own_window_for_role(role)
            {
                WINDOW_ROLES.register(role, found as usize);
                return Some(found);
            }
            None
        }

        fn set_window_above(&mut self, win: c_ulong, above: bool) {
            let wm_state = self.atom("_NET_WM_STATE");
            let state_above = self.atom("_NET_WM_STATE_ABOVE");
            let action: c_long = if above { 1 } else { 0 };
            self.send_root_client_msg(win, wm_state, [action, state_above as c_long, 0, 1, 0]);
        }

        fn set_window_skip_taskbar_and_pager(&mut self, win: c_ulong) {
            let wm_state = self.atom("_NET_WM_STATE");
            let skip_taskbar = self.atom("_NET_WM_STATE_SKIP_TASKBAR");
            let skip_pager = self.atom("_NET_WM_STATE_SKIP_PAGER");
            self.send_root_client_msg(
                win,
                wm_state,
                [1, skip_taskbar as c_long, skip_pager as c_long, 1, 0],
            );
        }

        fn activate_window(&mut self, win: c_ulong) {
            let active_atom = self.atom("_NET_ACTIVE_WINDOW");
            self.send_root_client_msg(win, active_atom, [1, CURRENT_TIME as c_long, 0, 0, 0]);
            // SAFETY: Raises and requests input focus on `win`.
            unsafe {
                let _ = (self.api.raise_window)(self.dpy, win);
                let _ =
                    (self.api.set_input_focus)(self.dpy, win, REVERT_TO_POINTER_ROOT, CURRENT_TIME);
                let _ = (self.api.flush)(self.dpy);
            }
        }

        fn all_monitor_work_areas_inner(&mut self) -> Vec<(i32, i32, i32, i32)> {
            let net_workarea_atom = self.atom("_NET_WORKAREA");
            let global_workarea = parse_net_workarea_quads(&self.read_u64_prop(
                self.root(),
                net_workarea_atom,
                XA_CARDINAL,
            ))
            .into_iter()
            .next();

            if let (Some(get_mons), Some(free_mons)) =
                (self.api.xrr_get_monitors, self.api.xrr_free_monitors)
            {
                let mut nmon: c_int = 0;
                // SAFETY: Enumerates active XRandR monitors and frees the returned array immediately.
                let ptr = unsafe { get_mons(self.dpy, self.root(), 1, &mut nmon) };
                if !ptr.is_null() && nmon > 0 {
                    let slice = unsafe { std::slice::from_raw_parts(ptr, nmon as usize) };
                    let mut areas = Vec::with_capacity(slice.len());
                    for mon in slice {
                        if mon.width > 0 && mon.height > 0 {
                            let rect = (
                                mon.x,
                                mon.y,
                                mon.x.saturating_add(mon.width),
                                mon.y.saturating_add(mon.height),
                            );
                            areas.push(match global_workarea {
                                Some(wa) => intersect_monitor_with_workarea(rect, wa),
                                None => rect,
                            });
                        }
                    }
                    unsafe {
                        free_mons(ptr);
                    }
                    if !areas.is_empty() {
                        return areas;
                    }
                }
            }

            if let Some(wa) = global_workarea {
                return vec![wa];
            }
            // SAFETY: Queries default X11 screen dimensions as final fallback.
            let (w, h) = unsafe {
                let scr = (self.api.default_screen)(self.dpy);
                (
                    (self.api.display_width)(self.dpy, scr),
                    (self.api.display_height)(self.dpy, scr),
                )
            };
            if w > 0 && h > 0 {
                vec![(0, 0, w, h)]
            } else {
                Vec::new()
            }
        }
    }

    fn read_proc_comm(pid: u32) -> Option<String> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    pub(super) fn has_confidential_clipboard_marker() -> bool {
        let external_owner = with_x11(|conn| {
            let clipboard_atom = conn.atom("CLIPBOARD");
            // SAFETY: Read-only `XGetSelectionOwner` query.
            let owner = unsafe { (conn.api.get_selection_owner)(conn.dpy, clipboard_atom) };
            if owner == NONE {
                return false;
            }
            conn.window_pid(owner) != Some(std::process::id())
        })
        .unwrap_or(false);
        if !external_owner {
            return false;
        }

        let Some(api) = x11() else {
            return false;
        };
        // SAFETY: Uses an isolated transient Display for `SelectionNotify` polling (60ms ceiling)
        // so selection events never interfere with the shared query connection.
        unsafe {
            let dpy = (api.open_display)(null());
            if dpy.is_null() {
                return false;
            }
            let root = (api.default_root_window)(dpy);
            let clipboard_atom = (api.intern_atom)(dpy, c"CLIPBOARD".as_ptr(), 0);
            let targets_atom = (api.intern_atom)(dpy, c"TARGETS".as_ptr(), 0);
            let prop_atom = (api.intern_atom)(dpy, c"CLIPBOARDX_TARGETS_PROBE".as_ptr(), 0);
            let probe = (api.create_simple_window)(dpy, root, -10, -10, 1, 1, 0, 0, 0);
            if probe == NONE {
                let _ = (api.close_display)(dpy);
                return false;
            }
            let _ = (api.convert_selection)(
                dpy,
                clipboard_atom,
                targets_atom,
                prop_atom,
                probe,
                CURRENT_TIME,
            );
            let _ = (api.flush)(dpy);

            let deadline = Instant::now() + Duration::from_millis(60);
            let mut found_confidential = false;
            while Instant::now() < deadline {
                if (api.pending)(dpy) == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let mut ev = std::mem::zeroed::<XEvent>();
                let _ = (api.next_event)(dpy, &mut ev);
                if ev.event_type == SELECTION_NOTIFY {
                    if ev.sel_notify.property != NONE {
                        let mut actual_type: c_ulong = 0;
                        let mut actual_format: c_int = 0;
                        let mut nitems: c_ulong = 0;
                        let mut bytes_after: c_ulong = 0;
                        let mut data: *mut c_uchar = null_mut();
                        let status = (api.get_window_property)(
                            dpy,
                            probe,
                            prop_atom,
                            0,
                            1024,
                            0,
                            XA_ATOM,
                            &mut actual_type,
                            &mut actual_format,
                            &mut nitems,
                            &mut bytes_after,
                            &mut data,
                        );
                        if status == 0 && !data.is_null() {
                            if actual_format == 32 && nitems > 0 {
                                let step = std::mem::size_of::<c_ulong>();
                                for i in 0..(nitems as usize) {
                                    let atom_id = std::ptr::read_unaligned(
                                        data.add(i * step).cast::<c_ulong>(),
                                    );
                                    let name_ptr = (api.get_atom_name)(dpy, atom_id);
                                    if !name_ptr.is_null() {
                                        let name = CStr::from_ptr(name_ptr).to_string_lossy();
                                        let hit = is_linux_confidential_target_name(&name);
                                        let _ = (api.free)(name_ptr.cast());
                                        if hit {
                                            found_confidential = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            let _ = (api.free)(data.cast());
                        }
                    }
                    break;
                }
            }
            let _ = (api.destroy_window)(dpy, probe);
            let _ = (api.close_display)(dpy);
            found_confidential
        }
    }

    pub(super) fn query_active_window_info() -> ActiveWindowInfo {
        with_x11(|conn| {
            let Some(win) = conn.active_window() else {
                return ActiveWindowInfo {
                    app_name: None,
                    app_id: None,
                };
            };
            let wm_class_atom = conn.atom("WM_CLASS");
            let (instance, class_name) =
                parse_wm_class_bytes(&conn.read_bytes_prop(win, wm_class_atom));
            let proc_name = conn.window_pid(win).and_then(read_proc_comm);
            let app_name = class_name
                .or_else(|| proc_name.clone())
                .or(instance.clone());
            let app_id = instance.or(proc_name);
            ActiveWindowInfo { app_name, app_id }
        })
        .unwrap_or(ActiveWindowInfo {
            app_name: None,
            app_id: None,
        })
    }

    pub(super) fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        with_x11(|conn| {
            let win = conn.active_window()?;
            if conn.window_pid(win) == Some(std::process::id()) {
                return None;
            }
            Some(ForegroundWindowToken(win as isize))
        })
        .flatten()
    }

    pub(super) fn restore_foreground_window(
        token: ForegroundWindowToken,
    ) -> Result<(), PlatformError> {
        let win = token.0 as usize as c_ulong;
        if win != 0 {
            let _ = with_x11(|conn| {
                conn.activate_window(win);
            });
        }
        Ok(())
    }

    fn keymap_is_any_sym_down(conn: &SharedX11Conn, keymap: &[u8; 32], syms: &[c_ulong]) -> bool {
        syms.iter().any(|&sym| {
            // SAFETY: `conn.dpy` is valid; converts X11 KeySym to hardware keycode.
            let kc = unsafe { (conn.api.keysym_to_keycode)(conn.dpy, sym) };
            x11_keymap_has_keycode(keymap, kc)
        })
    }

    fn read_keymap(conn: &SharedX11Conn) -> [u8; 32] {
        let mut out = [0u8; 32];
        // SAFETY: `XQueryKeymap` writes 32 raw key-bitmask bytes into `out`.
        unsafe {
            let _ = (conn.api.query_keymap)(conn.dpy, out.as_mut_ptr().cast());
        }
        out
    }

    pub(super) fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        let Ok(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let mods = parsed.modifiers;
        if !(mods.ctrl || mods.alt || mods.shift || mods.win) {
            return false;
        }
        with_x11(|conn| {
            let km = read_keymap(conn);
            (!mods.ctrl || keymap_is_any_sym_down(conn, &km, &[XK_CONTROL_L, XK_CONTROL_R]))
                && (!mods.alt || keymap_is_any_sym_down(conn, &km, &[XK_ALT_L, XK_ALT_R]))
                && (!mods.shift || keymap_is_any_sym_down(conn, &km, &[XK_SHIFT_L, XK_SHIFT_R]))
                && (!mods.win || keymap_is_any_sym_down(conn, &km, &[XK_SUPER_L, XK_SUPER_R]))
        })
        .unwrap_or(false)
    }

    pub(super) fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        let Ok(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let Some(sym) = x11_keysym_for_code(parsed.code) else {
            return false;
        };
        with_x11(|conn| {
            let km = read_keymap(conn);
            keymap_is_any_sym_down(conn, &km, &[u64_to_ulong(sym)])
        })
        .unwrap_or(false)
    }

    pub(super) fn are_any_modifiers_held() -> bool {
        with_x11(|conn| {
            let km = read_keymap(conn);
            keymap_is_any_sym_down(
                conn,
                &km,
                &[
                    XK_CONTROL_L,
                    XK_CONTROL_R,
                    XK_ALT_L,
                    XK_ALT_R,
                    XK_SHIFT_L,
                    XK_SHIFT_R,
                    XK_SUPER_L,
                    XK_SUPER_R,
                ],
            )
        })
        .unwrap_or(false)
    }

    pub(super) fn begin_native_window_drag() {
        let _ = with_x11(|conn| {
            let Some(win) = conn.resolve_role(SharedWindowRole::Main) else {
                return;
            };
            let Some((rx, ry, _)) = conn.query_pointer_root() else {
                return;
            };
            let atom = conn.atom("_NET_WM_MOVERESIZE");
            conn.send_root_client_msg(
                win,
                atom,
                [
                    c_long::from(rx),
                    c_long::from(ry),
                    NET_WM_MOVERESIZE_MOVE,
                    1,
                    1,
                ],
            );
        });
    }

    pub(super) fn begin_native_window_resize(edge: WindowResizeEdge) {
        let _ = with_x11(|conn| {
            let Some(win) = conn.resolve_role(SharedWindowRole::Main) else {
                return;
            };
            let Some((rx, ry, _)) = conn.query_pointer_root() else {
                return;
            };
            let atom = conn.atom("_NET_WM_MOVERESIZE");
            let dir = i64_to_clong(x11_moveresize_direction(edge));
            conn.send_root_client_msg(win, atom, [c_long::from(rx), c_long::from(ry), dir, 1, 1]);
        });
    }

    pub(super) fn remember_own_window_hwnd() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(SharedWindowRole::Main) {
                WINDOW_ROLES.register(SharedWindowRole::Main, win as usize);
            }
        });
    }

    pub(super) fn reset_own_window_hwnd() {
        WINDOW_ROLES.unregister(SharedWindowRole::Main);
    }

    pub(super) fn register_hover_preview_hwnd() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(SharedWindowRole::HoverPreview) {
                WINDOW_ROLES.register(SharedWindowRole::HoverPreview, win as usize);
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    pub(super) fn register_tray_popup_hwnd() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(SharedWindowRole::TrayMenu) {
                WINDOW_ROLES.register(SharedWindowRole::TrayMenu, win as usize);
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    pub(super) fn reset_transient_popup_hwnd() {
        WINDOW_ROLES.unregister(SharedWindowRole::TrayMenu);
    }

    pub(super) fn is_own_process_foreground() -> bool {
        with_x11(|conn| {
            let Some(active) = conn.active_window() else {
                return false;
            };
            conn.window_pid(active) == Some(std::process::id())
        })
        .unwrap_or(false)
    }

    pub(super) fn is_cursor_over_own_window() -> Option<bool> {
        with_x11(|conn| {
            let win = conn.resolve_role(SharedWindowRole::Main)?;
            let rect = conn.window_rect(win)?;
            let (cx, cy, _) = conn.query_pointer_root()?;
            Some(point_in_rect(rect, cx, cy))
        })
        .flatten()
    }

    pub(super) fn set_own_window_topmost(topmost: bool) {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_role(SharedWindowRole::Main) {
                conn.set_window_above(win, topmost);
            }
        });
    }

    pub(super) fn bring_own_window_to_front(keep_topmost: bool) {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_role(SharedWindowRole::Main) {
                conn.set_window_above(win, keep_topmost);
                conn.activate_window(win);
            }
        });
    }

    pub(super) fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        let _ = with_x11(|conn| {
            let Some(win) = conn.resolve_role(SharedWindowRole::TrayMenu) else {
                return;
            };
            let areas = conn.all_monitor_work_areas_inner();
            let work = select_work_area_for_point(&areas, phys_anchor_x, phys_anchor_y)
                .or_else(|| {
                    conn.query_pointer_root()
                        .and_then(|(cx, cy, _)| select_work_area_for_point(&areas, cx, cy))
                })
                .unwrap_or((0, 0, 1920, 1080));
            let (x, y) = compute_transient_popup_origin(
                phys_anchor_x,
                phys_anchor_y,
                phys_visual_w,
                phys_visual_h,
                work,
                phys_shadow_margin.max(8),
            );
            conn.set_window_above(win, true);
            conn.set_window_skip_taskbar_and_pager(win);
            // SAFETY: Repositions, maps, and raises the tray menu X11 window.
            unsafe {
                let _ = (conn.api.move_resize_window)(
                    conn.dpy,
                    win,
                    x,
                    y,
                    phys_visual_w.max(24) as c_uint,
                    phys_visual_h.max(24) as c_uint,
                );
                let _ = (conn.api.map_raised)(conn.dpy, win);
                let _ = (conn.api.flush)(conn.dpy);
            }
            conn.activate_window(win);
        });
    }

    pub(super) fn configure_pin_sticker_window() {
        let _ = with_x11(|conn| {
            if let Some(win) = conn.find_own_window_for_role(SharedWindowRole::PinSticker) {
                WINDOW_ROLES.register(SharedWindowRole::PinSticker, win as usize);
                conn.set_window_above(win, true);
                conn.set_window_skip_taskbar_and_pager(win);
            }
        });
    }

    pub(super) fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
        with_x11(|conn| {
            let win = conn.resolve_role(SharedWindowRole::Main)?;
            conn.window_rect(win)
        })
        .flatten()
    }

    pub(super) fn cursor_screen_pos() -> Option<(i32, i32)> {
        with_x11(|conn| {
            let (rx, ry, _) = conn.query_pointer_root()?;
            Some((rx, ry))
        })
        .flatten()
    }

    pub(super) fn is_left_mouse_button_down() -> bool {
        with_x11(|conn| {
            conn.query_pointer_root()
                .is_none_or(|(_, _, mask)| (mask & BUTTON1_MASK) != 0)
        })
        .unwrap_or(true)
    }

    pub(super) fn is_any_mouse_button_down() -> bool {
        with_x11(|conn| {
            conn.query_pointer_root().is_some_and(|(_, _, mask)| {
                (mask & (BUTTON1_MASK | BUTTON2_MASK | BUTTON3_MASK)) != 0
            })
        })
        .unwrap_or(false)
    }

    pub(super) fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        with_x11(|conn| {
            let Some(win) = conn.resolve_role(SharedWindowRole::Main) else {
                return false;
            };
            // SAFETY: Translates the validated main X11 window without altering size or focus.
            unsafe {
                let _ = (conn.api.move_window)(conn.dpy, win, phys_visual_x, phys_visual_y);
                let _ = (conn.api.flush)(conn.dpy);
            }
            true
        })
        .unwrap_or(false)
    }

    pub(super) fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
        with_x11(|conn| conn.all_monitor_work_areas_inner()).unwrap_or_default()
    }

    pub(super) fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
        let areas = all_monitor_work_areas();
        select_work_area_for_point(&areas, phys_x, phys_y)
    }

    pub(super) fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        with_x11(|conn| {
            let win = conn.resolve_role(SharedWindowRole::Main)?;
            let (l, t, r, b) = conn.window_rect(win)?;
            let areas = conn.all_monitor_work_areas_inner();
            select_work_area_for_point(&areas, l + (r - l) / 2, t + (b - t) / 2)
        })
        .flatten()
    }

    pub(super) fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        with_x11(|conn| {
            let (cx, cy, _) = conn.query_pointer_root()?;
            let areas = conn.all_monitor_work_areas_inner();
            select_work_area_for_point(&areas, cx, cy)
        })
        .flatten()
    }

    pub(super) fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        with_x11(|conn| {
            let Some(win) = conn.resolve_role(SharedWindowRole::Main) else {
                return false;
            };
            if let Some(top) = topmost {
                conn.set_window_above(win, top);
            }
            // SAFETY: Atomically updates the main X11 window position and size.
            unsafe {
                let _ = (conn.api.move_resize_window)(
                    conn.dpy,
                    win,
                    phys_vis_x,
                    phys_vis_y,
                    phys_vis_w.max(24) as c_uint,
                    phys_vis_h.max(24) as c_uint,
                );
                let _ = (conn.api.flush)(conn.dpy);
            }
            true
        })
        .unwrap_or(false)
    }

    pub(super) fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        with_x11(|conn| {
            let Some(main_win) = conn.resolve_role(SharedWindowRole::Main) else {
                return true;
            };
            let Some(main_rect) = conn.window_rect(main_win) else {
                return true;
            };
            let areas = conn.all_monitor_work_areas_inner();
            let work = select_work_area_for_point(
                &areas,
                main_rect.0 + (main_rect.2 - main_rect.0) / 2,
                main_rect.1 + (main_rect.3 - main_rect.1) / 2,
            )
            .unwrap_or((0, 0, 1920, 1080));
            let ((canvas_x, canvas_y), on_left, card_rect) =
                compute_hover_popup_layout(main_rect, work, placement);
            if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
                *guard = Some(card_rect);
            }
            if let Some(win) = conn.resolve_role(SharedWindowRole::HoverPreview) {
                conn.set_window_above(win, true);
                conn.set_window_skip_taskbar_and_pager(win);
                // SAFETY: Repositions and maps the hover preview X11 window without forcing input focus.
                unsafe {
                    let _ = (conn.api.move_resize_window)(
                        conn.dpy,
                        win,
                        canvas_x,
                        canvas_y,
                        placement.phys_canvas_w.max(24) as c_uint,
                        placement.phys_canvas_h.max(24) as c_uint,
                    );
                    let _ = (conn.api.map_raised)(conn.dpy, win);
                    let _ = (conn.api.flush)(conn.dpy);
                }
            }
            on_left
        })
        .unwrap_or(true)
    }

    pub(super) fn is_cursor_over_hover_preview() -> Option<bool> {
        let cached_card = HOVER_CARD_RECT_PHYS.lock().ok().and_then(|g| *g);
        with_x11(|conn| {
            let (cx, cy, _) = conn.query_pointer_root()?;
            if let Some(rect) = cached_card {
                return Some(point_in_rect(rect, cx, cy));
            }
            let win = conn.resolve_role(SharedWindowRole::HoverPreview)?;
            let rect = conn.window_rect(win)?;
            Some(point_in_rect(rect, cx, cy))
        })
        .flatten()
    }

    pub(super) fn hide_hover_preview_popup() {
        restore_main_window_focus_from_hover_preview();
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = None;
        }
        let _ = with_x11(|conn| {
            if let Some(win) = conn.resolve_role(SharedWindowRole::HoverPreview) {
                // SAFETY: Unmaps the hover preview window while preserving its X11/GPU surface.
                unsafe {
                    let _ = (conn.api.unmap_window)(conn.dpy, win);
                    let _ = (conn.api.flush)(conn.dpy);
                }
            }
        });
    }

    pub(super) fn activate_hover_preview_popup() {
        let _ = with_x11(|conn| {
            let Some(active) = conn.active_window() else {
                return;
            };
            if conn.window_pid(active) != Some(std::process::id()) {
                return;
            }
            if let Some(win) = conn.resolve_role(SharedWindowRole::HoverPreview) {
                conn.activate_window(win);
            }
        });
    }

    pub(super) fn restore_main_window_focus_from_hover_preview() {
        let preview = WINDOW_ROLES.get(SharedWindowRole::HoverPreview) as c_ulong;
        if preview == 0 {
            return;
        }
        let _ = with_x11(|conn| {
            if conn.active_window() == Some(preview)
                && let Some(main) = conn.resolve_role(SharedWindowRole::Main)
            {
                conn.activate_window(main);
            }
        });
    }

    pub(super) fn reset_hover_preview_popup_hwnd() {
        WINDOW_ROLES.unregister(SharedWindowRole::HoverPreview);
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = None;
        }
    }

    pub(super) fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        with_x11(|conn| {
            let preferred = preferred_visual_origin.or_else(|| {
                let win = conn.resolve_role(SharedWindowRole::Main)?;
                let (l, t, _, _) = conn.window_rect(win)?;
                Some((l, t))
            })?;
            let areas = conn.all_monitor_work_areas_inner();
            let work =
                select_work_area_for_point(&areas, preferred.0, preferred.1).or_else(|| {
                    conn.query_pointer_root()
                        .and_then(|(cx, cy, _)| select_work_area_for_point(&areas, cx, cy))
                })?;
            Some(clamp_origin_in_work_area(
                work,
                phys_visual_width,
                phys_visual_height,
                preferred,
                phys_edge_margin,
            ))
        })
        .flatten()
    }

    pub(super) fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        let origin = predict_clamped_visual_origin(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )?;
        if apply_own_window_visual_bounds(
            origin.0,
            origin.1,
            phys_visual_width,
            phys_visual_height,
            None,
        ) {
            Some(origin)
        } else {
            None
        }
    }

    pub(super) fn list_running_desktop_apps() -> Vec<String> {
        with_x11(|conn| {
            let self_pid = std::process::id();
            let client_list_atom = conn.atom("_NET_CLIENT_LIST");
            let wm_class_atom = conn.atom("WM_CLASS");
            let clients = conn.read_u64_prop(conn.root(), client_list_atom, XA_WINDOW);
            let mut names = BTreeSet::new();
            for raw in clients {
                let win = u64_to_ulong(raw);
                if win == 0 || conn.window_pid(win) == Some(self_pid) {
                    continue;
                }
                let (instance, class_name) =
                    parse_wm_class_bytes(&conn.read_bytes_prop(win, wm_class_atom));
                let label = class_name
                    .or_else(|| conn.window_pid(win).and_then(read_proc_comm))
                    .or(instance);
                if let Some(name) = label
                    && !name.eq_ignore_ascii_case("clipboardx")
                    && !name.eq_ignore_ascii_case("clipboardx-app")
                {
                    names.insert(name);
                }
            }
            names.into_iter().collect()
        })
        .unwrap_or_default()
    }

    pub(super) fn trim_process_working_set() {
        static MALLOC_TRIM: OnceLock<Option<unsafe extern "C" fn(usize) -> c_int>> =
            OnceLock::new();
        let func = *MALLOC_TRIM.get_or_init(|| {
            // SAFETY: Looks up optional glibc `malloc_trim` from the global symbol table (`RTLD_DEFAULT = NULL`).
            unsafe {
                let sym = dlsym(null_mut(), c"malloc_trim".as_ptr());
                if sym.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(usize) -> c_int,
                    >(sym))
                }
            }
        });
        if let Some(trim) = func {
            // SAFETY: `malloc_trim(0)` safely asks glibc to release free top-of-heap pages to the OS.
            unsafe {
                let _ = trim(0);
            }
        }
    }
}
