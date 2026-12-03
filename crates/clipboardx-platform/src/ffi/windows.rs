//! Windows Win32 FFI implementation of [`super::PlatformFfi`].
//!
//! `unsafe_code` is strictly limited to this OS FFI adapter and every `unsafe` block carries
//! an explicit `// SAFETY:` invariant explanation.

#![allow(unsafe_code)]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use clipboardx_model::{ForegroundWindowToken, PlatformError, SimulatedKey};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT,
    POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR,
    DWMWA_CLOAK, DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmFlush, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt, CAPTUREBLT,
    ClientToScreen, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, MonitorFromWindow, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    SETPROCESSWORKINGSETSIZEEX_FLAGS, SetProcessWorkingSetSizeEx,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetActiveWindow, GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, KEYEVENTF_KEYUP, ReleaseCapture, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON,
    VK_LWIN, VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_RETURN, VK_RWIN, VK_SHIFT, VK_TAB, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DefWindowProcW, EnumWindows, GUITHREADINFO, GW_HWNDPREV,
    GWL_EXSTYLE, GWLP_WNDPROC, GetClientRect, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HTBOTTOM, HTBOTTOMLEFT,
    HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HTTRANSPARENT,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, ICON_BIG, ICON_SMALL, IMAGE_ICON, IsIconic, IsWindow,
    IsWindowVisible, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, MINMAXINFO, PostMessageW,
    RegisterClassExW, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_ERASEBKGND,
    WM_GETMINMAXINFO, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_SETICON, WNDCLASSEXW, WNDPROC,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, PCSTR, PCWSTR, PWSTR};

use super::{ActiveWindowInfo, HoverPopupPlacement, PlatformFfi, WindowResizeEdge};
use crate::hotkey::{HotkeyModifiers, parse_hotkey_spec};

pub(super) struct WindowsFfi;

pub(super) struct SingleInstanceHandle(isize);

/// Explicit native window identity roles owned by ClipboardX.
///
/// Every window resolution and `EnumWindows` fallback queries [`WindowRoleRegistry`] as the single
/// source of truth so no two window roles can ever cross-match or overwrite each other's HWND.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowRole {
    Main,
    HoverPreview,
    TrayMenu,
    PinSticker,
    FreezeCurtain,
}

struct WindowRoleState {
    main: isize,
    hover_preview: isize,
    tray_menu: isize,
    freeze_curtain: isize,
    pin_stickers: Vec<isize>,
}

impl WindowRoleState {
    const fn new() -> Self {
        Self {
            main: 0,
            hover_preview: 0,
            tray_menu: 0,
            freeze_curtain: 0,
            pin_stickers: Vec::new(),
        }
    }

    fn role_of(&self, raw: isize) -> Option<WindowRole> {
        if raw == 0 {
            return None;
        }
        if self.main == raw {
            Some(WindowRole::Main)
        } else if self.hover_preview == raw {
            Some(WindowRole::HoverPreview)
        } else if self.tray_menu == raw {
            Some(WindowRole::TrayMenu)
        } else if self.freeze_curtain == raw {
            Some(WindowRole::FreezeCurtain)
        } else if self.pin_stickers.contains(&raw) {
            Some(WindowRole::PinSticker)
        } else {
            None
        }
    }

    fn clear_from_all_roles(&mut self, raw: isize) {
        if self.main == raw {
            self.main = 0;
        }
        if self.hover_preview == raw {
            self.hover_preview = 0;
        }
        if self.tray_menu == raw {
            self.tray_menu = 0;
        }
        if self.freeze_curtain == raw {
            self.freeze_curtain = 0;
        }
        self.pin_stickers.retain(|&h| h != raw);
    }
}

struct WindowRoleRegistry {
    state: Mutex<WindowRoleState>,
}

impl WindowRoleRegistry {
    const fn new() -> Self {
        Self {
            state: Mutex::new(WindowRoleState::new()),
        }
    }

    fn register_with_liveness<F>(&self, role: WindowRole, raw: isize, is_live: F)
    where
        F: FnMut(isize) -> bool,
    {
        if raw == 0 {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            state.clear_from_all_roles(raw);
            match role {
                WindowRole::Main => state.main = raw,
                WindowRole::HoverPreview => state.hover_preview = raw,
                WindowRole::TrayMenu => state.tray_menu = raw,
                WindowRole::FreezeCurtain => state.freeze_curtain = raw,
                WindowRole::PinSticker => {
                    register_pin_sticker_in(&mut state.pin_stickers, raw, is_live);
                }
            }
        }
    }

    fn register(&self, role: WindowRole, raw: isize) {
        self.register_with_liveness(role, raw, is_hwnd_live);
    }

    fn unregister(&self, role: WindowRole) {
        if let Ok(mut state) = self.state.lock() {
            match role {
                WindowRole::Main => state.main = 0,
                WindowRole::HoverPreview => state.hover_preview = 0,
                WindowRole::TrayMenu => state.tray_menu = 0,
                WindowRole::FreezeCurtain => state.freeze_curtain = 0,
                WindowRole::PinSticker => state.pin_stickers.clear(),
            }
        }
    }

    fn get(&self, role: WindowRole) -> isize {
        self.state
            .lock()
            .map(|state| match role {
                WindowRole::Main => state.main,
                WindowRole::HoverPreview => state.hover_preview,
                WindowRole::TrayMenu => state.tray_menu,
                WindowRole::FreezeCurtain => state.freeze_curtain,
                WindowRole::PinSticker => state.pin_stickers.last().copied().unwrap_or(0),
            })
            .unwrap_or(0)
    }

    fn role_of(&self, raw: isize) -> Option<WindowRole> {
        if raw == 0 {
            return None;
        }
        self.state.lock().ok().and_then(|state| state.role_of(raw))
    }

    fn is_reserved_for_other_role(&self, raw: isize, target_role: WindowRole) -> bool {
        raw != 0
            && self
                .role_of(raw)
                .is_some_and(|existing| existing != target_role)
    }
}

static WINDOW_ROLES: WindowRoleRegistry = WindowRoleRegistry::new();
static CONFIGURED_PREVIEW_HWND: AtomicIsize = AtomicIsize::new(0);
static PREVIEW_SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
static PREVIEW_ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static PREVIEW_CARD_REL_L: AtomicI32 = AtomicI32::new(0);
static PREVIEW_CARD_REL_T: AtomicI32 = AtomicI32::new(0);
static PREVIEW_CARD_REL_R: AtomicI32 = AtomicI32::new(0);
static PREVIEW_CARD_REL_B: AtomicI32 = AtomicI32::new(0);
static PREVIEW_CARD_RADIUS_PHYS: AtomicI32 = AtomicI32::new(10);
static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static SHADOW_MARGIN_LOGICAL_X100: AtomicI32 = AtomicI32::new(-1);
static CORNER_RADIUS_LOGICAL_X100: AtomicI32 = AtomicI32::new(-1);
static SHADOW_MARGIN_FALLBACK_PHYS: AtomicI32 = AtomicI32::new(0);
static CORNER_RADIUS_FALLBACK_PHYS: AtomicI32 = AtomicI32::new(0);

impl PlatformFfi for WindowsFfi {
    type SingleInstanceHandle = SingleInstanceHandle;

    fn has_confidential_clipboard_marker() -> bool {
        has_confidential_marker()
    }

    fn query_active_window_info() -> ActiveWindowInfo {
        active_window_info()
    }

    fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        capture_foreground_hwnd()
    }

    fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError> {
        restore_foreground_hwnd(token)
    }

    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        is_modifier_held_with(hotkey_spec, is_vk_down)
    }

    fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        is_main_key_held_with(hotkey_spec, is_vk_down)
    }

    fn are_any_modifiers_held() -> bool {
        are_any_modifiers_held()
    }

    fn is_restricted_wayland() -> bool {
        false
    }

    fn begin_native_window_drag() {
        post_nc_lbutton_down(HTCAPTION);
    }

    fn begin_native_window_resize(edge: WindowResizeEdge) {
        begin_window_resize(edge);
    }

    fn remember_own_window_hwnd() {
        remember_own_window_hwnd();
    }

    fn reset_own_window_hwnd() {
        reset_own_window_hwnd();
    }

    fn register_hover_preview_hwnd() {
        register_hover_preview_hwnd();
    }

    fn register_tray_popup_hwnd() {
        register_tray_popup_hwnd();
    }

    fn is_own_process_foreground() -> bool {
        is_own_process_foreground()
    }

    fn is_cursor_over_own_window() -> Option<bool> {
        is_cursor_over_own_window()
    }

    fn set_own_window_topmost(topmost: bool) {
        set_own_window_topmost(topmost);
    }

    fn bring_own_window_to_front(keep_topmost: bool) {
        bring_own_window_to_front(keep_topmost);
    }

    fn reset_transient_popup_hwnd() {
        WINDOW_ROLES.unregister(WindowRole::TrayMenu);
    }

    fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
        configure_custom_shadow_window(phys_shadow_margin, phys_corner_radius);
    }

    fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        configure_transient_popup_window(
            phys_anchor_x,
            phys_anchor_y,
            phys_visual_w,
            phys_visual_h,
            phys_shadow_margin,
        );
    }

    fn configure_pin_sticker_window() {
        configure_pin_sticker_window();
    }

    fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
        own_window_visual_rect()
    }

    fn cursor_screen_y() -> Option<i32> {
        cursor_screen_y()
    }

    fn cursor_screen_pos() -> Option<(i32, i32)> {
        cursor_screen_pos()
    }

    fn is_left_mouse_button_down() -> bool {
        is_vk_down(VK_LBUTTON.0 as i32)
    }

    fn is_any_mouse_button_down() -> bool {
        is_vk_down(VK_LBUTTON.0 as i32)
            || is_vk_down(VK_RBUTTON.0 as i32)
            || is_vk_down(VK_MBUTTON.0 as i32)
    }

    fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        move_own_window_visual_to(phys_visual_x, phys_visual_y)
    }

    fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        own_window_monitor_work_area()
    }

    fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        cursor_monitor_work_area()
    }

    fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)> {
        foreground_caret_screen_rect()
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
        monitor_work_area_at(phys_x, phys_y)
    }

    fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
        all_monitor_work_areas()
    }

    fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        apply_own_window_visual_bounds(phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h, topmost)
    }

    fn flush_own_window_paint() {
        flush_own_window_paint();
    }

    fn begin_atomic_window_transition(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        flush_before_capture: bool,
    ) -> bool {
        begin_atomic_window_transition(
            phys_vis_x,
            phys_vis_y,
            phys_vis_w,
            phys_vis_h,
            flush_before_capture,
        )
    }

    fn finish_atomic_window_transition(wait_vsync: bool) {
        finish_atomic_window_transition(wait_vsync);
    }

    fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
        position_hover_preview_popup(placement)
    }

    fn is_cursor_over_hover_preview() -> Option<bool> {
        is_cursor_over_hover_preview()
    }

    fn local_utc_offset_seconds() -> i32 {
        local_utc_offset_seconds()
    }

    fn hide_hover_preview_popup() {
        hide_hover_preview_popup();
    }

    fn activate_hover_preview_popup() {
        activate_hover_preview_popup();
    }

    fn restore_main_window_focus_from_hover_preview() {
        restore_main_window_focus_from_hover_preview();
    }

    fn reset_hover_preview_popup_hwnd() {
        reset_hover_preview_popup_hwnd();
    }

    fn own_window_visual_origin() -> Option<(i32, i32)> {
        own_window_visual_origin()
    }

    fn predict_clamped_visual_origin(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        predict_clamped_visual_origin(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )
    }

    fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        resize_own_window_clamped(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )
    }

    fn list_running_desktop_apps() -> Vec<String> {
        list_running_desktop_apps()
    }

    fn is_accessibility_trusted() -> bool {
        true
    }

    fn trim_process_working_set() {
        trim_process_working_set();
    }

    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle> {
        try_acquire_single_instance_mutex().map(SingleInstanceHandle)
    }

    fn release_single_instance(handle: &mut Self::SingleInstanceHandle) {
        if handle.0 != 0 {
            close_mutex_handle(handle.0);
            handle.0 = 0;
        }
    }

    fn send_native_paste() -> Option<Result<(), PlatformError>> {
        Some(send_native_ctrl_v())
    }

    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        Some(send_native_key_tap_impl(key))
    }
}

fn register_format_id(name_utf16: &[u16]) -> u32 {
    // SAFETY: `name_utf16` is a static null-terminated UTF-16 slice valid for the call.
    unsafe { RegisterClipboardFormatW(PCWSTR::from_raw(name_utf16.as_ptr())) }
}

fn has_confidential_marker() -> bool {
    // Standard Windows clipboard privacy format names (UTF-16 null-terminated).
    const EXCLUDE_MONITOR: &[u16] = &[
        b'E' as u16,
        b'x' as u16,
        b'c' as u16,
        b'l' as u16,
        b'u' as u16,
        b'd' as u16,
        b'e' as u16,
        b'C' as u16,
        b'l' as u16,
        b'i' as u16,
        b'p' as u16,
        b'b' as u16,
        b'o' as u16,
        b'a' as u16,
        b'r' as u16,
        b'd' as u16,
        b'C' as u16,
        b'o' as u16,
        b'n' as u16,
        b't' as u16,
        b'e' as u16,
        b'n' as u16,
        b't' as u16,
        b'F' as u16,
        b'r' as u16,
        b'o' as u16,
        b'm' as u16,
        b'M' as u16,
        b'o' as u16,
        b'n' as u16,
        b'i' as u16,
        b't' as u16,
        b'o' as u16,
        b'r' as u16,
        b'P' as u16,
        b'r' as u16,
        b'o' as u16,
        b'c' as u16,
        b'e' as u16,
        b's' as u16,
        b's' as u16,
        b'i' as u16,
        b'n' as u16,
        b'g' as u16,
        0,
    ];
    const VIEWER_IGNORE: &[u16] = &[
        b'C' as u16,
        b'l' as u16,
        b'i' as u16,
        b'p' as u16,
        b'b' as u16,
        b'o' as u16,
        b'a' as u16,
        b'r' as u16,
        b'd' as u16,
        b' ' as u16,
        b'V' as u16,
        b'i' as u16,
        b'e' as u16,
        b'w' as u16,
        b'e' as u16,
        b'r' as u16,
        b' ' as u16,
        b'I' as u16,
        b'g' as u16,
        b'n' as u16,
        b'o' as u16,
        b'r' as u16,
        b'e' as u16,
        0,
    ];

    for fmt in [
        register_format_id(EXCLUDE_MONITOR),
        register_format_id(VIEWER_IGNORE),
    ] {
        if fmt != 0 {
            // SAFETY: `IsClipboardFormatAvailable` takes an integer clipboard format ID
            // and performs a thread-safe OS query without opening the clipboard.
            let available = unsafe { IsClipboardFormatAvailable(fmt).is_ok() };
            if available {
                return true;
            }
        }
    }
    false
}

fn active_window_info() -> ActiveWindowInfo {
    // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return ActiveWindowInfo {
            app_name: None,
            app_id: None,
        };
    }

    let mut pid: u32 = 0;
    // SAFETY: `hwnd` is a valid foreground handle and `pid` is a mutable stack u32.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return ActiveWindowInfo {
            app_name: None,
            app_id: None,
        };
    }

    // SAFETY: Requests read-only limited process information for `pid`.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return ActiveWindowInfo {
            app_name: None,
            app_id: None,
        };
    };

    let mut buf = vec![0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `handle` is an open process handle and `buf` is a writable UTF-16 buffer of `len`.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR::from_raw(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    // SAFETY: `handle` must be closed once queried.
    let _ = unsafe { CloseHandle(handle) };

    if !ok || len == 0 {
        return ActiveWindowInfo {
            app_name: None,
            app_id: None,
        };
    }

    let exe_path = String::from_utf16_lossy(&buf[..len as usize]);
    let app_name = Path::new(&exe_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned);

    ActiveWindowInfo {
        app_name,
        app_id: Some(exe_path),
    }
}

fn capture_foreground_hwnd() -> Option<ForegroundWindowToken> {
    // SAFETY: `GetForegroundWindow` safely returns the current foreground HWND.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        None
    } else {
        Some(ForegroundWindowToken(hwnd.0 as isize))
    }
}

fn restore_foreground_hwnd(token: ForegroundWindowToken) -> Result<(), PlatformError> {
    let hwnd = HWND(token.0 as *mut core::ffi::c_void);
    if hwnd.0.is_null() {
        return Err(PlatformError::Window("invalid null HWND token".to_owned()));
    }

    // SAFETY: `hwnd` came from a valid `GetForegroundWindow` call; Win32 handles stale
    // window handles safely by returning FALSE if the window no longer exists.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if !SetForegroundWindow(hwnd).as_bool() {
            return Err(PlatformError::Window(
                "SetForegroundWindow returned false".to_owned(),
            ));
        }
    }
    Ok(())
}

fn parse_required_modifiers(hotkey_spec: &str) -> HotkeyModifiers {
    let mut mods = HotkeyModifiers::default();
    for part in hotkey_spec.split('+') {
        match part.trim().to_ascii_uppercase().as_str() {
            "ALT" | "OPTION" => mods.alt = true,
            "CTRL" | "CONTROL" => mods.ctrl = true,
            "SHIFT" => mods.shift = true,
            "WIN" | "SUPER" | "CMD" | "META" => mods.win = true,
            _ => {}
        }
    }
    mods
}

fn is_modifier_held_with<F>(hotkey_spec: &str, is_down: F) -> bool
where
    F: Fn(i32) -> bool,
{
    let mods = parse_required_modifiers(hotkey_spec);
    if !(mods.alt || mods.ctrl || mods.shift || mods.win) {
        return false;
    }
    if mods.alt && !is_down(VK_MENU.0 as i32) {
        return false;
    }
    if mods.ctrl && !is_down(VK_CONTROL.0 as i32) {
        return false;
    }
    if mods.shift && !is_down(VK_SHIFT.0 as i32) {
        return false;
    }
    if mods.win && !(is_down(VK_LWIN.0 as i32) || is_down(VK_RWIN.0 as i32)) {
        return false;
    }
    true
}

fn is_main_key_held_with<F>(hotkey_spec: &str, is_down: F) -> bool
where
    F: Fn(i32) -> bool,
{
    let Some(vk) = parse_main_key_vk(hotkey_spec) else {
        return false;
    };
    is_down(vk)
}

fn parse_main_key_vk(hotkey_spec: &str) -> Option<i32> {
    parse_hotkey_spec(hotkey_spec)
        .ok()
        .map(|parsed| parsed.vk as i32)
}

fn is_vk_down(vk: i32) -> bool {
    // SAFETY: `GetAsyncKeyState` takes a Win32 virtual-key code and checks the MSB down bit.
    let state = unsafe { GetAsyncKeyState(vk) };
    (state as u16 & 0x8000) != 0
}

fn are_any_modifiers_held() -> bool {
    [
        VK_MENU.0 as i32,
        VK_SHIFT.0 as i32,
        VK_CONTROL.0 as i32,
        VK_LWIN.0 as i32,
        VK_RWIN.0 as i32,
    ]
    .into_iter()
    .any(is_vk_down)
}

const BASE_DPI: u32 = 96;

fn phys_to_logical_x100(phys: i32, dpi: u32) -> i32 {
    let safe_dpi = i64::from(if dpi == 0 { BASE_DPI } else { dpi });
    let numer = i64::from(phys.max(0)) * i64::from(BASE_DPI) * 100 + safe_dpi / 2;
    (numer / safe_dpi) as i32
}

fn logical_x100_to_phys(logical_x100: i32, dpi: u32) -> i32 {
    let safe_dpi = i64::from(if dpi == 0 { BASE_DPI } else { dpi });
    let denom = i64::from(BASE_DPI) * 100;
    let numer = i64::from(logical_x100.max(0)) * safe_dpi + denom / 2;
    (numer / denom) as i32
}

fn query_window_dpi(hwnd: HWND) -> u32 {
    type GetDpiForWindowFn = unsafe extern "system" fn(HWND) -> u32;
    static GET_DPI_FOR_WINDOW: OnceLock<Option<GetDpiForWindowFn>> = OnceLock::new();

    let func = *GET_DPI_FOR_WINDOW.get_or_init(|| {
        const USER32_UTF16: &[u16] = &[
            b'u' as u16,
            b's' as u16,
            b'e' as u16,
            b'r' as u16,
            b'3' as u16,
            b'2' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        // SAFETY: `user32.dll` is always loaded in GUI processes; `GetDpiForWindow` matches the
        // documented `UINT WINAPI GetDpiForWindow(HWND)` signature on Windows 10 1607+.
        unsafe {
            let module = GetModuleHandleW(PCWSTR(USER32_UTF16.as_ptr())).ok()?;
            let proc = GetProcAddress(module, PCSTR(c"GetDpiForWindow".as_ptr().cast()))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                GetDpiForWindowFn,
            >(proc))
        }
    });

    match func {
        Some(f) => {
            // SAFETY: `f` is `user32!GetDpiForWindow`; Win32 returns 0 for invalid handles.
            let dpi = unsafe { f(hwnd) };
            if dpi == 0 { BASE_DPI } else { dpi }
        }
        None => BASE_DPI,
    }
}

fn shadow_margin_for_hwnd(hwnd: HWND) -> i32 {
    let logical_x100 = SHADOW_MARGIN_LOGICAL_X100.load(Ordering::Acquire);
    if logical_x100 >= 0 {
        logical_x100_to_phys(logical_x100, query_window_dpi(hwnd))
    } else {
        SHADOW_MARGIN_FALLBACK_PHYS.load(Ordering::Acquire).max(0)
    }
}

fn corner_radius_for_hwnd(hwnd: HWND) -> i32 {
    let logical_x100 = CORNER_RADIUS_LOGICAL_X100.load(Ordering::Acquire);
    if logical_x100 >= 0 {
        logical_x100_to_phys(logical_x100, query_window_dpi(hwnd))
    } else {
        CORNER_RADIUS_FALLBACK_PHYS.load(Ordering::Acquire).max(0)
    }
}

fn is_hwnd_live(raw: isize) -> bool {
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` is a read-only Win32 liveness check.
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

fn register_pin_sticker_in<F>(list: &mut Vec<isize>, raw: isize, mut is_live: F)
where
    F: FnMut(isize) -> bool,
{
    list.retain(|&h| h != 0 && is_live(h));
    if raw != 0 && !list.contains(&raw) {
        list.push(raw);
    }
}

fn reset_own_window_hwnd() {
    hide_freeze_curtain();
    WINDOW_ROLES.unregister(WindowRole::Main);
    SUBCLASSED_HWND.store(0, Ordering::Release);
    ORIG_WNDPROC.store(0, Ordering::Release);
}

fn make_keyboard_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn build_ctrl_v_inputs() -> [INPUT; 4] {
    [
        make_keyboard_input(VK_CONTROL, false),
        make_keyboard_input(VK_V, false),
        make_keyboard_input(VK_V, true),
        make_keyboard_input(VK_CONTROL, true),
    ]
}

fn build_key_tap_inputs(key: SimulatedKey) -> [INPUT; 2] {
    let vk = match key {
        SimulatedKey::Tab => VK_TAB,
        SimulatedKey::Enter => VK_RETURN,
    };
    [
        make_keyboard_input(vk, false),
        make_keyboard_input(vk, true),
    ]
}

fn send_native_ctrl_v() -> Result<(), PlatformError> {
    let inputs = build_ctrl_v_inputs();
    // SAFETY: `inputs` is a fully initialized 4-element `INPUT_KEYBOARD` stack array whose
    // element size matches `size_of::<INPUT>()`; atomic injection guarantees paired keydown/keyup.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(PlatformError::InputSimulation(format!(
            "SendInput(Ctrl+V) injected {sent}/{} events",
            inputs.len()
        )));
    }
    Ok(())
}

fn send_native_key_tap_impl(key: SimulatedKey) -> Result<(), PlatformError> {
    let inputs = build_key_tap_inputs(key);
    // SAFETY: `inputs` is a fully initialized 2-element `INPUT_KEYBOARD` stack array whose
    // element size matches `size_of::<INPUT>()`; atomic injection guarantees paired keydown/keyup.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(PlatformError::InputSimulation(format!(
            "SendInput({key:?}) injected {sent}/{} events",
            inputs.len()
        )));
    }
    Ok(())
}

fn is_substantial_visible_hwnd(hwnd: HWND) -> Option<i64> {
    // SAFETY: `IsWindow`, `IsWindowVisible`, and `GetWindowRect` are read-only Win32 queries.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w >= 30 && h >= 30 {
            Some(i64::from(w) * i64::from(h))
        } else {
            None
        }
    }
}

fn is_layered_window(hwnd: HWND) -> bool {
    // SAFETY: `GetWindowLongPtrW` is a read-only extended style query on `hwnd`.
    unsafe { (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_LAYERED.0 as isize) != 0 }
}

fn remember_own_window_hwnd() {
    let cached = WINDOW_ROLES.get(WindowRole::Main);
    if cached != 0 {
        let cached_hwnd = HWND(cached as *mut core::ffi::c_void);
        if !WINDOW_ROLES.is_reserved_for_other_role(cached, WindowRole::Main)
            && is_substantial_visible_hwnd(cached_hwnd).is_some()
        {
            return;
        }
        WINDOW_ROLES.unregister(WindowRole::Main);
    }

    let self_pid = std::process::id();

    // SAFETY: Queries the active/foreground window of the current process and validates
    // process ownership via `GetWindowThreadProcessId` before caching the HWND.
    unsafe {
        let mut hwnd = GetActiveWindow();
        if hwnd.0.is_null() {
            hwnd = GetForegroundWindow();
        }
        if !hwnd.0.is_null() {
            let raw = hwnd.0 as isize;
            if !WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::Main) {
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == self_pid && is_substantial_visible_hwnd(hwnd).is_some() {
                    WINDOW_ROLES.register(WindowRole::Main, raw);
                    return;
                }
            }
        }
    }

    // Fallback when launched or woken behind an elevated window / Windows ForegroundLock:
    // enumerate visible top-level windows of our own process and pick the main panel HWND.
    struct MainFinder {
        self_pid: u32,
        best_hwnd: isize,
        best_area: i64,
    }

    unsafe extern "system" fn enum_main(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-pinned `MainFinder` for the duration of `EnumWindows`.
        let finder = unsafe { &mut *(lparam.0 as *mut MainFinder) };
        let raw = hwnd.0 as isize;
        if WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::Main) {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack mutable u32.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != finder.self_pid {
            return BOOL(1);
        }
        if let Some(area) = is_substantial_visible_hwnd(hwnd)
            && area > finder.best_area
        {
            finder.best_area = area;
            finder.best_hwnd = raw;
        }
        BOOL(1)
    }

    let mut finder = MainFinder {
        self_pid,
        best_hwnd: 0,
        best_area: 0,
    };
    // SAFETY: `enum_main` executes synchronously while `finder` lives on the stack.
    let _ = unsafe {
        EnumWindows(
            Some(enum_main),
            LPARAM(&mut finder as *mut MainFinder as isize),
        )
    };
    if finder.best_hwnd != 0 {
        WINDOW_ROLES.register(WindowRole::Main, finder.best_hwnd);
    }
}

fn is_own_process_foreground() -> bool {
    // SAFETY: `GetForegroundWindow` and `GetWindowThreadProcessId` are read-only Win32 queries.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let raw = hwnd.0 as isize;
        if matches!(
            WINDOW_ROLES.role_of(raw),
            Some(WindowRole::PinSticker | WindowRole::FreezeCurtain)
        ) {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let is_own = pid == std::process::id();
        if is_own
            && WINDOW_ROLES.get(WindowRole::Main) == 0
            && !WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::Main)
            && is_substantial_visible_hwnd(hwnd).is_some()
        {
            WINDOW_ROLES.register(WindowRole::Main, raw);
        }
        is_own
    }
}

fn resolve_own_hwnd() -> Option<HWND> {
    let raw = WINDOW_ROLES.get(WindowRole::Main);
    if raw == 0 {
        remember_own_window_hwnd();
    }
    let raw = WINDOW_ROLES.get(WindowRole::Main);
    if raw == 0 {
        return None;
    }
    if is_hwnd_live(raw) {
        Some(HWND(raw as *mut core::ffi::c_void))
    } else {
        WINDOW_ROLES.unregister(WindowRole::Main);
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct RoundedBox {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radius: i32,
}

impl RoundedBox {
    fn contains_point(self, screen_x: i32, screen_y: i32, degenerate_result: bool) -> bool {
        if self.right <= self.left || self.bottom <= self.top {
            return degenerate_result;
        }
        if screen_x < self.left
            || screen_x >= self.right
            || screen_y < self.top
            || screen_y >= self.bottom
        {
            return false;
        }
        let w = self.right - self.left;
        let h = self.bottom - self.top;
        let r = self.radius.clamp(0, (w / 2).min(h / 2));
        if r <= 0 {
            return true;
        }
        let lx = screen_x - self.left;
        let ly = screen_y - self.top;
        let dx = if lx < r {
            r - lx
        } else if lx >= w - r {
            lx - (w - r) + 1
        } else {
            0
        };
        let dy = if ly < r {
            r - ly
        } else if ly >= h - r {
            ly - (h - r) + 1
        } else {
            0
        };
        if dx == 0 || dy == 0 {
            return true;
        }
        (i64::from(dx) * i64::from(dx) + i64::from(dy) * i64::from(dy))
            <= (i64::from(r) * i64::from(r))
    }
}

fn point_inside_visual_rounded_rect(hwnd: HWND, rect: &RECT, screen_x: i32, screen_y: i32) -> bool {
    let margin = shadow_margin_for_hwnd(hwnd);
    RoundedBox {
        left: rect.left + margin,
        top: rect.top + margin,
        right: rect.right - margin,
        bottom: rect.bottom - margin,
        radius: corner_radius_for_hwnd(hwnd),
    }
    .contains_point(screen_x, screen_y, true)
}

unsafe extern "system" fn shadow_passthrough_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_ERASEBKGND {
        // Suppress GDI background erase on our DirectX-rendered transparent window to prevent
        // white/black flashes and GDI-DWM synchronization stalls during resize/morph.
        return LRESULT(1);
    }
    if msg == WM_GETMINMAXINFO && lparam.0 != 0 {
        // SAFETY: For `WM_GETMINMAXINFO`, Win32 passes a valid mutable `MINMAXINFO` pointer in `lparam`.
        // Lowering `ptMinTrackSize` allows the borderless window to shrink down to the 38x58 mini-capsule
        // without passing `SWP_NOSENDCHANGING` (which would suppress `WM_WINDOWPOSCHANGING` / `WM_SIZE`).
        let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
        mmi.ptMinTrackSize.x = 32;
        mmi.ptMinTrackSize.y = 32;
        return LRESULT(0);
    }
    if msg == WM_NCHITTEST {
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut rect = RECT::default();
        // SAFETY: `GetWindowRect` is a read-only Win32 query on the live `hwnd`.
        if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() }
            && !point_inside_visual_rounded_rect(hwnd, &rect, sx, sy)
        {
            return LRESULT(HTTRANSPARENT as isize);
        }
    }
    let orig_ptr = ORIG_WNDPROC.load(Ordering::Acquire);
    if orig_ptr != 0 {
        // SAFETY: `orig_ptr` was returned by `SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ...)`
        // for this exact window class and remains valid for the window's lifetime.
        unsafe {
            let orig: WNDPROC = std::mem::transmute(orig_ptr);
            CallWindowProcW(orig, hwnd, msg, wparam, lparam)
        }
    } else {
        // SAFETY: Fallback to standard Win32 default window procedure.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

/// Disables OS DWM non-client shadow, Win11 system 8px rounding, and Win11 1px rectangular
/// window border (`DWMWA_COLOR_NONE = 0xFFFFFFFE`) so custom diffused GPUI shadows fade to
/// pure zero-alpha with no rectangular outer box artifact.
///
/// # Safety
/// `hwnd` must be a live Win32 window handle belonging to the current process.
unsafe fn suppress_dwm_frame_and_shadow(hwnd: HWND) {
    const DWM_COLOR_NONE: u32 = 0xFFFF_FFFE;
    let nc_policy: DWMNCRENDERINGPOLICY = DWMNCRP_DISABLED;
    // SAFETY: Caller guarantees `hwnd` is live; stack attribute pointers match byte sizes.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            (&nc_policy as *const DWMNCRENDERINGPOLICY).cast(),
            std::mem::size_of::<DWMNCRENDERINGPOLICY>() as u32,
        );
        let corner_pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner_pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&DWM_COLOR_NONE as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
    let clamped_margin = phys_shadow_margin.max(0);
    let clamped_radius = phys_corner_radius.max(0);
    SHADOW_MARGIN_FALLBACK_PHYS.store(clamped_margin, Ordering::Release);
    CORNER_RADIUS_FALLBACK_PHYS.store(clamped_radius, Ordering::Release);
    let Some(hwnd) = resolve_own_hwnd() else {
        return;
    };
    let dpi = query_window_dpi(hwnd);
    SHADOW_MARGIN_LOGICAL_X100.store(phys_to_logical_x100(clamped_margin, dpi), Ordering::Release);
    CORNER_RADIUS_LOGICAL_X100.store(phys_to_logical_x100(clamped_radius, dpi), Ordering::Release);
    let hwnd_raw = hwnd.0 as isize;
    if SUBCLASSED_HWND.load(Ordering::Acquire) == hwnd_raw {
        return;
    }

    // SAFETY: `hwnd` was validated by `IsWindow`; disables DWM non-client shadow/border/rounding
    // and chains `GWLP_WNDPROC` once per HWND for shadow hit-test passthrough.
    unsafe {
        suppress_dwm_frame_and_shadow(hwnd);
        let prev = SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            shadow_passthrough_wndproc as *const () as usize as isize,
        );
        if prev != 0 && prev != (shadow_passthrough_wndproc as *const () as usize as isize) {
            ORIG_WNDPROC.store(prev, Ordering::Release);
            SUBCLASSED_HWND.store(hwnd_raw, Ordering::Release);
        }

        // Bind the embedded exe icon resource (ID 1 generated by winresource) to the live HWND
        // so Alt+Tab and window switchers display the brand icon.
        if let Ok(hmod) = GetModuleHandleW(None)
            && let Ok(hicon) = LoadImageW(
                Some(hmod.into()),
                PCWSTR(std::ptr::without_provenance::<u16>(1)),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            )
        {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(hicon.0 as isize)),
            );
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(hicon.0 as isize)),
            );
        }
    }
}

fn resolve_or_register_tray_popup_hwnd() -> Option<HWND> {
    let cached = WINDOW_ROLES.get(WindowRole::TrayMenu);
    if cached != 0 {
        if !WINDOW_ROLES.is_reserved_for_other_role(cached, WindowRole::TrayMenu)
            && is_hwnd_live(cached)
        {
            return Some(HWND(cached as *mut core::ffi::c_void));
        }
        WINDOW_ROLES.unregister(WindowRole::TrayMenu);
    }

    let self_pid = std::process::id();

    // SAFETY: Checks the active/foreground window first, then falls back to `EnumWindows`,
    // always consulting `WINDOW_ROLES.is_reserved_for_other_role` so no other role is matched.
    unsafe {
        let mut candidate = GetActiveWindow();
        if candidate.0.is_null() {
            candidate = GetForegroundWindow();
        }
        if !candidate.0.is_null() {
            let raw = candidate.0 as isize;
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(candidate, Some(&mut pid));
            if pid == self_pid
                && !is_layered_window(candidate)
                && !WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::TrayMenu)
            {
                WINDOW_ROLES.register(WindowRole::TrayMenu, raw);
                return Some(candidate);
            }
        }

        struct PopupFinder {
            self_pid: u32,
            found: isize,
        }
        unsafe extern "system" fn enum_popup(h: HWND, lp: LPARAM) -> BOOL {
            // SAFETY: `lp` points to stack-pinned `PopupFinder` during `EnumWindows`.
            let f = unsafe { &mut *(lp.0 as *mut PopupFinder) };
            let raw = h.0 as isize;
            if WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::TrayMenu) {
                return BOOL(1);
            }
            let mut pid: u32 = 0;
            // SAFETY: `pid` is a valid stack mutable u32.
            unsafe {
                GetWindowThreadProcessId(h, Some(&mut pid));
            }
            if pid == f.self_pid
                && !is_layered_window(h)
                && is_substantial_visible_hwnd(h).is_some()
            {
                f.found = raw;
                return BOOL(0);
            }
            BOOL(1)
        }
        let mut finder = PopupFinder { self_pid, found: 0 };
        let _ = EnumWindows(
            Some(enum_popup),
            LPARAM(&mut finder as *mut PopupFinder as isize),
        );
        if finder.found != 0 {
            WINDOW_ROLES.register(WindowRole::TrayMenu, finder.found);
            Some(HWND(finder.found as *mut core::ffi::c_void))
        } else {
            None
        }
    }
}

fn register_tray_popup_hwnd() {
    let _ = resolve_or_register_tray_popup_hwnd();
}

fn configure_transient_popup_window(
    phys_anchor_x: i32,
    phys_anchor_y: i32,
    phys_visual_w: i32,
    phys_visual_h: i32,
    phys_shadow_margin: i32,
) {
    let Some(hwnd) = resolve_or_register_tray_popup_hwnd() else {
        return;
    };

    // SAFETY: `hwnd` was resolved and registered under `WindowRole::TrayMenu` after validating
    // process ownership and role exclusivity; disables DWM frame and clamps to monitor work area.
    unsafe {
        suppress_dwm_frame_and_shadow(hwnd);

        let shadow_pad = phys_shadow_margin.max(0);
        let (nc_w, nc_h) = non_client_size_delta(hwnd);
        let vis_w = phys_visual_w.max(120);
        let vis_h = phys_visual_h.max(80);
        let total_w = vis_w + shadow_pad * 2 + nc_w;
        let total_h = vis_h + shadow_pad * 2 + nc_h;

        let (vis_x, vis_y) = if let Some((left, top, right, bottom)) =
            monitor_work_area_at(phys_anchor_x, phys_anchor_y)
        {
            let gap = 8;
            // Prefer opening upward above the bottom taskbar; fall back downward if near top.
            let preferred_y = if phys_anchor_y - vis_h - gap >= top {
                phys_anchor_y - vis_h - gap
            } else {
                phys_anchor_y + gap
            };
            let preferred_x = phys_anchor_x - vis_w / 2;
            let min_x = left + gap;
            let max_x = (right - vis_w - gap).max(min_x);
            let min_y = top + gap;
            let max_y = (bottom - vis_h - gap).max(min_y);
            (
                preferred_x.clamp(min_x, max_x),
                preferred_y.clamp(min_y, max_y),
            )
        } else {
            (phys_anchor_x - vis_w, phys_anchor_y - vis_h)
        };

        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            vis_x - shadow_pad,
            vis_y - shadow_pad,
            total_w,
            total_h,
            SWP_NOOWNERZORDER,
        );
    }
}

fn configure_pin_sticker_window() {
    let self_pid = std::process::id();

    // SAFETY: Validates process ownership and queries `WINDOW_ROLES.is_reserved_for_other_role`
    // before applying idempotent DWM frame/border/rounding suppression to active pin-sticker windows.
    unsafe {
        let active = GetActiveWindow();
        if !active.0.is_null() {
            let raw = active.0 as isize;
            if !WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::PinSticker) {
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(active, Some(&mut pid));
                if pid == self_pid
                    && !is_layered_window(active)
                    && is_substantial_visible_hwnd(active).is_some()
                {
                    WINDOW_ROLES.register(WindowRole::PinSticker, raw);
                    suppress_dwm_frame_and_shadow(active);
                    return;
                }
            }
        }

        // Fallback when called from a non-focused spawn or with multiple concurrent stickers:
        // apply idempotent DWM frame suppression to every visible sticker window of this process
        // while skipping every HWND reserved for another role.
        struct StickerSuppressor {
            self_pid: u32,
        }

        unsafe extern "system" fn enum_stickers(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: `lparam` points to stack-pinned `StickerSuppressor` for `EnumWindows`.
            let ctx = unsafe { &*(lparam.0 as *const StickerSuppressor) };
            let raw = hwnd.0 as isize;
            if WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::PinSticker) {
                return BOOL(1);
            }
            let mut pid: u32 = 0;
            // SAFETY: `pid` is a valid stack mutable u32.
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid == ctx.self_pid
                && !is_layered_window(hwnd)
                && is_substantial_visible_hwnd(hwnd).is_some()
            {
                WINDOW_ROLES.register(WindowRole::PinSticker, raw);
                // SAFETY: `hwnd` is a validated live window owned by the current process.
                unsafe {
                    suppress_dwm_frame_and_shadow(hwnd);
                }
            }
            BOOL(1)
        }

        let ctx = StickerSuppressor { self_pid };
        let _ = EnumWindows(
            Some(enum_stickers),
            LPARAM(&ctx as *const StickerSuppressor as isize),
        );
    }
}

fn is_cursor_over_own_window() -> Option<bool> {
    let hwnd = resolve_own_hwnd()?;
    // SAFETY: `hwnd` was validated by `IsWindow`; `GetCursorPos` and `GetWindowRect`
    // are read-only Win32 queries populating stack structs. Returns `None` if `GetCursorPos`
    // is blocked by UIPI so callers fall back to GPUI's native `WM_MOUSEMOVE` hover tracking.
    unsafe {
        let mut pt = POINT::default();
        let mut rect = RECT::default();
        if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut rect).is_ok() {
            Some(point_inside_visual_rounded_rect(hwnd, &rect, pt.x, pt.y))
        } else {
            None
        }
    }
}

fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
    let hwnd = resolve_own_hwnd()?;
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    let (nc_w, nc_h) = non_client_size_delta(hwnd);
    let mut rect = RECT::default();
    // SAFETY: `hwnd` was validated by `IsWindow`; `GetWindowRect` populates `rect`.
    if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
        Some((
            rect.left + shadow_pad,
            rect.top + shadow_pad,
            rect.right - shadow_pad - nc_w,
            rect.bottom - shadow_pad - nc_h,
        ))
    } else {
        None
    }
}

fn cursor_screen_y() -> Option<i32> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes into a stack `POINT`.
    if unsafe { GetCursorPos(&mut pt).is_ok() } {
        Some(pt.y)
    } else {
        None
    }
}

fn cursor_screen_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes physical screen cursor coordinates into a stack `POINT`.
    if unsafe { GetCursorPos(&mut pt).is_ok() } {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
    let Some(hwnd) = resolve_own_hwnd() else {
        return false;
    };
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    // SAFETY: `hwnd` was validated by `IsWindow`; `SetWindowPos` translates the outer window
    // origin without altering size, z-order, or active focus (`SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE`).
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            phys_visual_x - shadow_pad,
            phys_visual_y - shadow_pad,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
        .is_ok()
    }
}

fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
    let hwnd = resolve_own_hwnd()?;
    // SAFETY: Read-only Win32 monitor query for the validated `hwnd`.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let w = info.rcWork;
            Some((w.left, w.top, w.right, w.bottom))
        } else {
            None
        }
    }
}

fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
    let (cx, cy) = cursor_screen_pos()?;
    monitor_work_area_at(cx, cy)
}

fn validate_and_normalize_caret_rect(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<(i32, i32, i32, i32)> {
    const MAX_CARET_WIDTH_PHYS: i32 = 200;
    const MAX_CARET_HEIGHT_PHYS: i32 = 400;

    if left == 0 && top == 0 && right == 0 && bottom == 0 {
        return None;
    }
    let width = right.saturating_sub(left);
    let height = bottom.saturating_sub(top);
    if width < 0 || height <= 0 || width > MAX_CARET_WIDTH_PHYS || height > MAX_CARET_HEIGHT_PHYS {
        return None;
    }
    Some((left, top, right.max(left.saturating_add(1)), bottom))
}

fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `GetGUIThreadInfo(0, &mut info)` queries the foreground GUI thread atomically
    // into a stack-allocated `GUITHREADINFO` whose `cbSize` matches the struct byte size.
    let ok = unsafe { GetGUIThreadInfo(0, &mut info).is_ok() };
    if !ok || info.hwndCaret.0.is_null() {
        return None;
    }
    // SAFETY: `IsWindow` is a read-only Win32 liveness check on `hwndCaret`.
    if !unsafe { IsWindow(Some(info.hwndCaret)).as_bool() } {
        return None;
    }
    let rc = info.rcCaret;
    let (l, t, r, b) = validate_and_normalize_caret_rect(rc.left, rc.top, rc.right, rc.bottom)?;

    let mut top_left = POINT { x: l, y: t };
    let mut bottom_right = POINT { x: r, y: b };
    // SAFETY: `info.hwndCaret` was validated by `IsWindow`; `ClientToScreen` converts the
    // caret's client coordinates into physical screen pixels.
    let converted = unsafe {
        ClientToScreen(info.hwndCaret, &mut top_left).as_bool()
            && ClientToScreen(info.hwndCaret, &mut bottom_right).as_bool()
    };
    if !converted {
        return None;
    }
    // Guard against minimized/off-screen hidden caret coordinates (Windows parks minimized windows at -32000).
    if top_left.x <= -30_000 || top_left.y <= -30_000 || bottom_right.y <= top_left.y {
        return None;
    }
    Some((
        top_left.x,
        top_left.y,
        bottom_right.x.max(top_left.x.saturating_add(1)),
        bottom_right.y,
    ))
}

fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
    let pt = POINT {
        x: phys_x,
        y: phys_y,
    };
    // SAFETY: Read-only Win32 monitor query for the requested physical screen point.
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let w = info.rcWork;
            Some((w.left, w.top, w.right, w.bottom))
        } else {
            None
        }
    }
}

fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
    unsafe extern "system" fn enum_monitors_cb(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` points to the stack-pinned `Vec` for the duration of `EnumDisplayMonitors`.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<(i32, i32, i32, i32)>) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Read-only `GetMonitorInfoW` query on the enumerated `hmonitor`.
        if unsafe { GetMonitorInfoW(hmonitor, &mut info).as_bool() } {
            let w = info.rcWork;
            if w.right > w.left && w.bottom > w.top {
                out.push((w.left, w.top, w.right, w.bottom));
            }
        }
        BOOL(1)
    }

    let mut areas: Vec<(i32, i32, i32, i32)> = Vec::new();
    // SAFETY: `enum_monitors_cb` runs synchronously while `areas` stays pinned on stack.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_cb),
            LPARAM(&mut areas as *mut Vec<(i32, i32, i32, i32)> as isize),
        )
    };
    areas
}

fn apply_own_window_visual_bounds(
    phys_vis_x: i32,
    phys_vis_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    topmost: Option<bool>,
) -> bool {
    let Some(hwnd) = resolve_own_hwnd() else {
        return false;
    };
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    let (nc_w, nc_h) = non_client_size_delta(hwnd);
    let total_w = phys_vis_w.max(24) + shadow_pad * 2 + nc_w;
    let total_h = phys_vis_h.max(24) + shadow_pad * 2 + nc_h;
    let z_order = topmost.map(|top| if top { HWND_TOPMOST } else { HWND_NOTOPMOST });
    let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS;
    if z_order.is_none() {
        flags |= SWP_NOZORDER;
    }
    // SAFETY: `hwnd` was validated by `IsWindow`; atomically updates outer window position and size.
    unsafe {
        SetWindowPos(
            hwnd,
            z_order,
            phys_vis_x - shadow_pad,
            phys_vis_y - shadow_pad,
            total_w,
            total_h,
            flags,
        )
        .is_ok()
    }
}

fn flush_own_window_paint() {
    let Some(hwnd) = resolve_own_hwnd() else {
        return;
    };
    // SAFETY: `hwnd` was validated by `IsWindow`; triggers a synchronous `WM_PAINT` to present
    // the freshly resized swapchain immediately when no GPUI `App` borrow is held.
    unsafe {
        let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_UPDATENOW);
    }
}

unsafe extern "system" fn freeze_curtain_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    // SAFETY: Delegates all non-passthrough messages for the transient freeze curtain window.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_freeze_curtain_hwnd() -> Option<HWND> {
    let cached = WINDOW_ROLES.get(WindowRole::FreezeCurtain);
    if cached != 0 {
        if is_hwnd_live(cached) {
            return Some(HWND(cached as *mut core::ffi::c_void));
        }
        WINDOW_ROLES.unregister(WindowRole::FreezeCurtain);
    }

    static CLASS_NAME_UTF16: [u16; 28] = [
        b'C' as u16,
        b'l' as u16,
        b'i' as u16,
        b'p' as u16,
        b'b' as u16,
        b'o' as u16,
        b'a' as u16,
        b'r' as u16,
        b'd' as u16,
        b'X' as u16,
        b'_' as u16,
        b'F' as u16,
        b'r' as u16,
        b'e' as u16,
        b'e' as u16,
        b'z' as u16,
        b'e' as u16,
        b'C' as u16,
        b'u' as u16,
        b'r' as u16,
        b't' as u16,
        b'a' as u16,
        b'i' as u16,
        b'n' as u16,
        b'_' as u16,
        b'v' as u16,
        b'1' as u16,
        0,
    ];
    static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

    // SAFETY: Registers a minimal process-local Win32 popup window class once and creates a
    // hidden, click-through, non-activating layered window reused for zero-tear window swaps.
    unsafe {
        let hmodule = GetModuleHandleW(None).ok()?;
        let registered = *CLASS_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(freeze_curtain_wndproc),
                hInstance: hmodule.into(),
                lpszClassName: PCWSTR(CLASS_NAME_UTF16.as_ptr()),
                ..Default::default()
            };
            RegisterClassExW(&wc) != 0
        });
        if !registered {
            return None;
        }
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(CLASS_NAME_UTF16.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hmodule.into()),
            None,
        )
        .ok()?;
        if hwnd.0.is_null() {
            return None;
        }
        WINDOW_ROLES.register(WindowRole::FreezeCurtain, hwnd.0 as isize);
        Some(hwnd)
    }
}

fn set_window_cloaked(hwnd: HWND, cloaked: bool) -> bool {
    let flag = BOOL::from(cloaked);
    // SAFETY: `hwnd` is a validated live window owned by this process; `DWMWA_CLOAK` takes a
    // `BOOL` pointer matching `size_of::<BOOL>()` bytes.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            (&flag as *const BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        )
        .is_ok()
    }
}

fn hide_freeze_curtain() {
    let cached = WINDOW_ROLES.get(WindowRole::FreezeCurtain);
    if cached == 0 {
        return;
    }
    let hwnd = HWND(cached as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` validates the cached curtain HWND before hiding it via `ShowWindow`.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        } else {
            WINDOW_ROLES.unregister(WindowRole::FreezeCurtain);
        }
    }
}

fn sync_curtain_topmost_band(curtain_hwnd: HWND, target_topmost: bool) {
    // SAFETY: Both `curtain_hwnd` and `target_topmost` apply strictly to our process-owned
    // freeze curtain. Win32 `SetWindowPos` cannot promote or demote across the topmost/non-topmost
    // Z-order boundary by passing a sibling HWND, so we align the band explicitly first.
    unsafe {
        let curtain_topmost =
            (GetWindowLongPtrW(curtain_hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        if curtain_topmost != target_topmost {
            let band = if target_topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let _ = SetWindowPos(
                curtain_hwnd,
                Some(band),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

fn show_curtain_directly_above_main(curtain_hwnd: HWND, main_hwnd: HWND) -> bool {
    // SAFETY: `curtain_hwnd` and `main_hwnd` are validated live handles owned by this process.
    // Places `curtain_hwnd` strictly above `main_hwnd` within the exact same topmost band so it
    // never drops behind a topmost main window or stays stuck above other apps after unpinning.
    unsafe {
        let main_topmost =
            (GetWindowLongPtrW(main_hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        sync_curtain_topmost_band(curtain_hwnd, main_topmost);

        let mut prev = GetWindow(main_hwnd, GW_HWNDPREV).ok();
        let same_band_prev = loop {
            match prev {
                Some(h) if !h.0.is_null() => {
                    if h == curtain_hwnd {
                        prev = GetWindow(h, GW_HWNDPREV).ok();
                        continue;
                    }
                    let h_topmost =
                        (GetWindowLongPtrW(h, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
                    if h_topmost == main_topmost {
                        break Some(h);
                    }
                    // Crossed out of the non-topmost band into topmost windows: `main_hwnd` is
                    // already at the very top of its band.
                    break None;
                }
                _ => break None,
            }
        };

        let z_insert = same_band_prev.unwrap_or(if main_topmost { HWND_TOPMOST } else { HWND_TOP });
        SetWindowPos(
            curtain_hwnd,
            Some(z_insert),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

fn begin_atomic_window_transition(
    phys_vis_x: i32,
    phys_vis_y: i32,
    phys_vis_w: i32,
    phys_vis_h: i32,
    flush_before_capture: bool,
) -> bool {
    const MAX_CURTAIN_DIM: i32 = 4096;
    let Some(main_hwnd) = resolve_own_hwnd() else {
        return false;
    };
    let shadow_pad = shadow_margin_for_hwnd(main_hwnd);
    let cap_x = phys_vis_x - shadow_pad;
    let cap_y = phys_vis_y - shadow_pad;
    let cap_w = phys_vis_w.max(24) + shadow_pad * 2;
    let cap_h = phys_vis_h.max(24) + shadow_pad * 2;
    if cap_w <= 0 || cap_h <= 0 || cap_w > MAX_CURTAIN_DIM || cap_h > MAX_CURTAIN_DIM {
        return false;
    }

    // SAFETY: Validates `main_hwnd` visibility, ensures no stale curtain obscures the screen,
    // optionally flushes DWM so a just-presented frame is composed, snapshots its screen pixels
    // into a temporary 32bpp DIB, presents them synchronously onto the click-through layered
    // curtain directly above `main_hwnd`, waits one DWM composition cycle so the curtain is
    // latched before cloaking `main_hwnd`, and releases all GDI handles cleanly.
    unsafe {
        if !IsWindowVisible(main_hwnd).as_bool() || IsIconic(main_hwnd).as_bool() {
            return false;
        }
        let Some(curtain_hwnd) = ensure_freeze_curtain_hwnd() else {
            return false;
        };
        let mut need_flush = flush_before_capture;
        if IsWindowVisible(curtain_hwnd).as_bool() {
            let _ = ShowWindow(curtain_hwnd, SW_HIDE);
            let _ = set_window_cloaked(main_hwnd, false);
            need_flush = true;
        }
        if need_flush {
            let _ = DwmFlush();
        }

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return false;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return false;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cap_w,
                biHeight: -cap_h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbm) = CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return false;
        };

        let old_obj = SelectObject(mem_dc, hbm.into());
        let blit_ok = BitBlt(
            mem_dc,
            0,
            0,
            cap_w,
            cap_h,
            Some(screen_dc),
            cap_x,
            cap_y,
            SRCCOPY | CAPTUREBLT,
        )
        .is_ok();

        let layered_ok = if blit_ok {
            let pt_dst = POINT { x: cap_x, y: cap_y };
            let pt_src = POINT { x: 0, y: 0 };
            let sz = SIZE {
                cx: cap_w,
                cy: cap_h,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: 0,
            };
            UpdateLayeredWindow(
                curtain_hwnd,
                Some(screen_dc),
                Some(&pt_dst),
                Some(&sz),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .is_ok()
        } else {
            false
        };

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);

        if !layered_ok {
            return false;
        }

        if !show_curtain_directly_above_main(curtain_hwnd, main_hwnd) {
            return false;
        }

        // Wait one VSync so DWM latches the newly revealed layered curtain before cloaking
        // `main_hwnd`, preventing a 1-frame empty cutout at VSync boundaries.
        let _ = DwmFlush();

        if !set_window_cloaked(main_hwnd, true) {
            hide_freeze_curtain();
            return false;
        }
        true
    }
}

fn finish_atomic_window_transition(wait_vsync: bool) {
    // SAFETY: Uncloaks `main_hwnd` underneath the matching freeze curtain, then waits one DWM
    // VSync cycle so both the freshly rendered swapchain and the uncloak state latch together
    // atomically before hiding the curtain.
    unsafe {
        if let Some(main_hwnd) = resolve_own_hwnd() {
            let _ = set_window_cloaked(main_hwnd, false);
        }
        if wait_vsync {
            let _ = DwmFlush();
        }
        hide_freeze_curtain();
    }
}

fn activate_hover_preview_popup() {
    if !is_own_process_foreground() {
        return;
    }
    let cached = WINDOW_ROLES.get(WindowRole::HoverPreview);
    if cached == 0 || WINDOW_ROLES.is_reserved_for_other_role(cached, WindowRole::HoverPreview) {
        return;
    }
    let hwnd = HWND(cached as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` and `IsWindowVisible` validate `hwnd`; `SetForegroundWindow` activates
    // the visible same-process popup in-place without changing its bounds or Z-order.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool()
            && IsWindowVisible(hwnd).as_bool()
            && GetForegroundWindow() != hwnd
        {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn restore_main_window_focus_from_hover_preview() {
    let preview_cached = WINDOW_ROLES.get(WindowRole::HoverPreview);
    if preview_cached == 0 {
        return;
    }
    let Some(main_hwnd) = resolve_own_hwnd() else {
        return;
    };
    // SAFETY: `GetForegroundWindow` is read-only; only transfers activation back to `main_hwnd`
    // when the hover preview popup itself currently holds foreground activation.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0 as isize == preview_cached
            && IsWindow(Some(main_hwnd)).as_bool()
            && IsWindowVisible(main_hwnd).as_bool()
        {
            let _ = SetForegroundWindow(main_hwnd);
        }
    }
}

fn hide_hover_preview_popup() {
    restore_main_window_focus_from_hover_preview();
    let cached = WINDOW_ROLES.get(WindowRole::HoverPreview);
    if cached == 0 {
        return;
    }
    if WINDOW_ROLES.is_reserved_for_other_role(cached, WindowRole::HoverPreview) {
        WINDOW_ROLES.unregister(WindowRole::HoverPreview);
        return;
    }
    let hwnd = HWND(cached as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` validates the cached HWND before hiding it via `ShowWindow(SW_HIDE)`.
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        } else {
            WINDOW_ROLES.unregister(WindowRole::HoverPreview);
        }
    }
}

fn reset_hover_preview_popup_hwnd() {
    WINDOW_ROLES.unregister(WindowRole::HoverPreview);
    CONFIGURED_PREVIEW_HWND.store(0, Ordering::Release);
    PREVIEW_SUBCLASSED_HWND.store(0, Ordering::Release);
}

fn point_inside_preview_card_rect(rect: &RECT, screen_x: i32, screen_y: i32) -> bool {
    let rel_l = PREVIEW_CARD_REL_L.load(Ordering::Acquire);
    let rel_t = PREVIEW_CARD_REL_T.load(Ordering::Acquire);
    let rel_r = PREVIEW_CARD_REL_R.load(Ordering::Acquire);
    let rel_b = PREVIEW_CARD_REL_B.load(Ordering::Acquire);
    RoundedBox {
        left: rect.left + rel_l,
        top: rect.top + rel_t,
        right: rect.left + rel_r,
        bottom: rect.top + rel_b,
        radius: PREVIEW_CARD_RADIUS_PHYS.load(Ordering::Acquire),
    }
    .contains_point(screen_x, screen_y, false)
}

unsafe extern "system" fn preview_passthrough_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if msg == WM_NCHITTEST {
        let sx = (lparam.0 & 0xFFFF) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
        let mut rect = RECT::default();
        // SAFETY: `GetWindowRect` is a read-only Win32 query on the live preview `hwnd`.
        if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() }
            && !point_inside_preview_card_rect(&rect, sx, sy)
        {
            return LRESULT(HTTRANSPARENT as isize);
        }
    }
    let orig_ptr = PREVIEW_ORIG_WNDPROC.load(Ordering::Acquire);
    if orig_ptr != 0 {
        // SAFETY: `orig_ptr` was returned by `SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ...)`
        // for this preview window and remains valid for the window's lifetime.
        unsafe {
            let orig: WNDPROC = std::mem::transmute(orig_ptr);
            CallWindowProcW(orig, hwnd, msg, wparam, lparam)
        }
    } else {
        // SAFETY: Fallback to standard Win32 default window procedure.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

fn is_cursor_over_hover_preview() -> Option<bool> {
    let cached = WINDOW_ROLES.get(WindowRole::HoverPreview);
    if cached == 0 {
        return Some(false);
    }
    let hwnd = HWND(cached as *mut core::ffi::c_void);
    // SAFETY: Validates `hwnd` and visibility before querying cursor and window rects.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return Some(false);
        }
        let mut pt = POINT::default();
        let mut rect = RECT::default();
        if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut rect).is_ok() {
            Some(point_inside_preview_card_rect(&rect, pt.x, pt.y))
        } else {
            None
        }
    }
}

fn local_utc_offset_seconds() -> i32 {
    let mut tzi = TIME_ZONE_INFORMATION::default();
    // SAFETY: `GetTimeZoneInformation` writes into a valid stack `TIME_ZONE_INFORMATION`.
    let mode = unsafe { GetTimeZoneInformation(&mut tzi) };
    if mode == u32::MAX {
        return 0;
    }
    let bias_minutes = match mode {
        1 => tzi.Bias + tzi.StandardBias,
        2 => tzi.Bias + tzi.DaylightBias,
        _ => tzi.Bias,
    };
    -bias_minutes.saturating_mul(60)
}

fn resolve_hover_preview_hwnd() -> Option<HWND> {
    let cached = WINDOW_ROLES.get(WindowRole::HoverPreview);
    if cached != 0 {
        if !WINDOW_ROLES.is_reserved_for_other_role(cached, WindowRole::HoverPreview)
            && is_hwnd_live(cached)
        {
            return Some(HWND(cached as *mut core::ffi::c_void));
        }
        WINDOW_ROLES.unregister(WindowRole::HoverPreview);
    }

    let self_pid = std::process::id();

    // Fast path: if the freshly created preview window became active, register it immediately.
    // SAFETY: Read-only Win32 queries validating process ownership and role exclusivity.
    unsafe {
        let active = GetActiveWindow();
        if !active.0.is_null() {
            let raw = active.0 as isize;
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(active, Some(&mut pid));
            if pid == self_pid
                && !is_layered_window(active)
                && !WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::HoverPreview)
                && is_substantial_visible_hwnd(active).is_some()
            {
                WINDOW_ROLES.register(WindowRole::HoverPreview, raw);
                return Some(active);
            }
        }
    }

    struct Finder {
        self_pid: u32,
        found: isize,
    }

    unsafe extern "system" fn enum_find(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-pinned `Finder` for the duration of `EnumWindows`.
        let finder = unsafe { &mut *(lparam.0 as *mut Finder) };
        let raw = hwnd.0 as isize;
        if WINDOW_ROLES.is_reserved_for_other_role(raw, WindowRole::HoverPreview) {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack mutable u32.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        // GPUI hover preview windows use DirectComposition (`WS_EX_NOREDIRECTIONBITMAP`) rather
        // than legacy `WS_EX_LAYERED` surfaces (used by the native freeze curtain).
        if pid == finder.self_pid
            && !is_layered_window(hwnd)
            && is_substantial_visible_hwnd(hwnd).is_some()
        {
            finder.found = raw;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut finder = Finder { self_pid, found: 0 };
    // SAFETY: `enum_find` runs synchronously while `finder` lives on the stack.
    let _ = unsafe { EnumWindows(Some(enum_find), LPARAM(&mut finder as *mut Finder as isize)) };
    if finder.found != 0 {
        WINDOW_ROLES.register(WindowRole::HoverPreview, finder.found);
        Some(HWND(finder.found as *mut core::ffi::c_void))
    } else {
        None
    }
}

fn register_hover_preview_hwnd() {
    let _ = resolve_hover_preview_hwnd();
}

fn position_hover_preview_popup(placement: HoverPopupPlacement) -> bool {
    let Some(preview_hwnd) = resolve_hover_preview_hwnd() else {
        return true;
    };
    let Some((main_l, main_t, main_r, main_b)) = own_window_visual_rect() else {
        return true;
    };
    let shadow_pad = placement.phys_shadow_margin.max(0);
    let (nc_w, nc_h) = non_client_size_delta(preview_hwnd);
    let canvas_w = placement.phys_canvas_w.max(24);
    let canvas_h = placement.phys_canvas_h.max(24);
    let card_w = placement.phys_card_w.clamp(24, canvas_w);
    let card_h = placement.phys_card_h.clamp(24, canvas_h);
    let card_radius = placement.phys_card_radius.max(0);
    let total_w = canvas_w + shadow_pad * 2 + nc_w;
    let total_h = canvas_h + shadow_pad * 2 + nc_h;
    let gap = placement.gap_phys.max(0);

    // SAFETY: `preview_hwnd` was validated by `IsWindow`; disables DWM frame once per HWND,
    // installs `preview_passthrough_wndproc` (card-exact `HTTRANSPARENT`), and positions
    // beside the main panel with `SWP_NOACTIVATE` so glancing never steals focus while direct
    // clicks can activate the popup to render text-selection highlights and accept `Ctrl+C`.
    unsafe {
        let preview_raw = preview_hwnd.0 as isize;
        if CONFIGURED_PREVIEW_HWND.load(Ordering::Acquire) != preview_raw {
            suppress_dwm_frame_and_shadow(preview_hwnd);
            let cur_ex = GetWindowLongPtrW(preview_hwnd, GWL_EXSTYLE);
            let desired_ex =
                (cur_ex & !(WS_EX_TRANSPARENT.0 as isize) & !(WS_EX_NOACTIVATE.0 as isize))
                    | (WS_EX_TOOLWINDOW.0 as isize);
            if desired_ex != cur_ex {
                let _ = SetWindowLongPtrW(preview_hwnd, GWL_EXSTYLE, desired_ex);
            }
            if PREVIEW_SUBCLASSED_HWND.load(Ordering::Acquire) != preview_raw {
                let prev = SetWindowLongPtrW(
                    preview_hwnd,
                    GWLP_WNDPROC,
                    preview_passthrough_wndproc as *const () as usize as isize,
                );
                if prev != 0 && prev != (preview_passthrough_wndproc as *const () as usize as isize)
                {
                    PREVIEW_ORIG_WNDPROC.store(prev, Ordering::Release);
                    PREVIEW_SUBCLASSED_HWND.store(preview_raw, Ordering::Release);
                }
            }
            CONFIGURED_PREVIEW_HWND.store(preview_raw, Ordering::Release);
        }

        let main_hwnd = resolve_own_hwnd().unwrap_or(preview_hwnd);
        let monitor = MonitorFromWindow(main_hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let pad_y = (canvas_h - card_h).max(0) / 2;
        let (vis_x, vis_y, on_left) = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let work = info.rcWork;
            let fits_left = main_l - gap - card_w >= work.left + 4;
            let fits_right = main_r + gap + card_w <= work.right - 4;
            let on_left = fits_left || !fits_right;
            let x = if on_left {
                // Card is right-aligned (`.justify_end()`) inside `canvas_w`, so placing the
                // canvas at `main_l - gap - canvas_w` pins the card's right edge at `main_l - gap`.
                main_l - gap - canvas_w
            } else {
                // Card is left-aligned (`.justify_start()`) inside `canvas_w`, so placing the
                // canvas at `main_r + gap` pins the card's left edge at `main_r + gap`.
                main_r + gap
            };
            let anchor_y = placement.phys_row_center_y.clamp(main_t, main_b);
            let min_vis_y = work.top + 6 - pad_y;
            let max_vis_y = (work.bottom - 6 - pad_y - card_h).max(min_vis_y);
            let y = (anchor_y - canvas_h / 2).clamp(min_vis_y, max_vis_y);
            (x, y, on_left)
        } else {
            (
                main_l - gap - canvas_w,
                placement.phys_row_center_y - canvas_h / 2,
                true,
            )
        };

        let rel_l = if on_left {
            shadow_pad + (canvas_w - card_w)
        } else {
            shadow_pad
        };
        let rel_t = shadow_pad + pad_y;
        PREVIEW_CARD_REL_L.store(rel_l, Ordering::Release);
        PREVIEW_CARD_REL_T.store(rel_t, Ordering::Release);
        PREVIEW_CARD_REL_R.store(rel_l + card_w, Ordering::Release);
        PREVIEW_CARD_REL_B.store(rel_t + card_h, Ordering::Release);
        PREVIEW_CARD_RADIUS_PHYS.store(card_radius, Ordering::Release);

        let target_x = vis_x - shadow_pad;
        let target_y = vis_y - shadow_pad;
        let already_visible = IsWindowVisible(preview_hwnd).as_bool();
        let mut cur_rect = RECT::default();
        let got_rect = GetWindowRect(preview_hwnd, &mut cur_rect).is_ok();
        let same_size = got_rect
            && (cur_rect.right - cur_rect.left) == total_w
            && (cur_rect.bottom - cur_rect.top) == total_h;
        let same_pos = got_rect && cur_rect.left == target_x && cur_rect.top == target_y;
        if !(already_visible && same_size && same_pos) {
            let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS;
            if same_size {
                flags |= SWP_NOSIZE;
            }
            if same_pos {
                flags |= SWP_NOMOVE;
            }
            if already_visible {
                flags |= SWP_NOZORDER;
            } else {
                flags |= SWP_SHOWWINDOW;
            }
            let _ = SetWindowPos(
                preview_hwnd,
                if already_visible {
                    None
                } else {
                    Some(HWND_TOPMOST)
                },
                target_x,
                target_y,
                total_w,
                total_h,
                flags,
            );
        }
        on_left
    }
}

fn own_window_visual_origin() -> Option<(i32, i32)> {
    let hwnd = resolve_own_hwnd()?;
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    let mut rect = RECT::default();
    // SAFETY: `hwnd` was validated by `IsWindow`; `GetWindowRect` populates `rect`.
    if unsafe { GetWindowRect(hwnd, &mut rect).is_ok() } {
        Some((rect.left + shadow_pad, rect.top + shadow_pad))
    } else {
        None
    }
}

/// Computes the non-client border delta `(extra_w, extra_h)` between the outer window rect
/// and the GPUI client canvas rect so `SetWindowPos` always yields an exact client viewport.
fn non_client_size_delta(hwnd: HWND) -> (i32, i32) {
    let mut wr = RECT::default();
    let mut cr = RECT::default();
    // SAFETY: `hwnd` was validated by `IsWindow`; both queries populate stack `RECT`s.
    if unsafe { GetWindowRect(hwnd, &mut wr).is_ok() && GetClientRect(hwnd, &mut cr).is_ok() } {
        let win_w = (wr.right - wr.left).max(0);
        let win_h = (wr.bottom - wr.top).max(0);
        let cli_w = (cr.right - cr.left).max(0);
        let cli_h = (cr.bottom - cr.top).max(0);
        ((win_w - cli_w).max(0), (win_h - cli_h).max(0))
    } else {
        (0, 0)
    }
}

fn predict_clamped_visual_origin(
    phys_visual_width: i32,
    phys_visual_height: i32,
    preferred_visual_origin: Option<(i32, i32)>,
    phys_edge_margin: i32,
) -> Option<(i32, i32)> {
    let hwnd = resolve_own_hwnd()?;
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    let vis_w = phys_visual_width.max(24);
    let vis_h = phys_visual_height.max(24);
    let edge_margin = phys_edge_margin.max(0);

    // SAFETY: Read-only Win32 queries (`GetWindowRect`, `MonitorFromWindow`, `GetMonitorInfoW`).
    unsafe {
        let mut current_rect = RECT::default();
        if GetWindowRect(hwnd, &mut current_rect).is_err() {
            return None;
        }
        let (base_x, base_y) = preferred_visual_origin.unwrap_or((
            current_rect.left + shadow_pad,
            current_rect.top + shadow_pad,
        ));
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let work = info.rcWork;
            let min_x = work.left + edge_margin;
            let max_x = (work.right - vis_w - edge_margin).max(min_x);
            let min_y = work.top + edge_margin;
            let max_y = (work.bottom - vis_h - edge_margin).max(min_y);
            Some((base_x.clamp(min_x, max_x), base_y.clamp(min_y, max_y)))
        } else {
            Some((base_x, base_y))
        }
    }
}

fn resize_own_window_clamped(
    phys_visual_width: i32,
    phys_visual_height: i32,
    preferred_visual_origin: Option<(i32, i32)>,
    phys_edge_margin: i32,
) -> Option<(i32, i32)> {
    let hwnd = resolve_own_hwnd()?;
    let shadow_pad = shadow_margin_for_hwnd(hwnd);
    let (nc_w, nc_h) = non_client_size_delta(hwnd);
    let vis_w = phys_visual_width.max(24);
    let vis_h = phys_visual_height.max(24);
    let total_w = vis_w + shadow_pad * 2 + nc_w;
    let total_h = vis_h + shadow_pad * 2 + nc_h;
    let edge_margin = phys_edge_margin.max(0);

    // SAFETY: `hwnd` was validated by `IsWindow`; queries current monitor work area and
    // updates window bounds atomically via `SetWindowPos` without changing z-order or focus.
    unsafe {
        let mut current_rect = RECT::default();
        if GetWindowRect(hwnd, &mut current_rect).is_err() {
            return None;
        }
        let (base_x, base_y) = preferred_visual_origin.unwrap_or((
            current_rect.left + shadow_pad,
            current_rect.top + shadow_pad,
        ));

        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (vis_x, vis_y) = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let work = info.rcWork;
            let min_x = work.left + edge_margin;
            let max_x = (work.right - vis_w - edge_margin).max(min_x);
            let min_y = work.top + edge_margin;
            let max_y = (work.bottom - vis_h - edge_margin).max(min_y);
            (base_x.clamp(min_x, max_x), base_y.clamp(min_y, max_y))
        } else {
            (base_x, base_y)
        };

        let _ = SetWindowPos(
            hwnd,
            None,
            vis_x - shadow_pad,
            vis_y - shadow_pad,
            total_w,
            total_h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS,
        );
        Some((vis_x, vis_y))
    }
}

fn set_own_window_topmost(topmost: bool) {
    let Some(hwnd) = resolve_own_hwnd() else {
        return;
    };
    let z_insert = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: `hwnd` was validated by `IsWindow`; flags preserve geometry and avoid focus steal.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(z_insert),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

fn bring_own_window_to_front(keep_topmost: bool) {
    let Some(hwnd) = resolve_own_hwnd() else {
        return;
    };
    // SAFETY: `hwnd` was validated by `IsWindow`; restores/shows the window only when needed,
    // promotes z-order without redundant `SetWindowPos` churn, and requests foreground focus.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        if !keep_topmost {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

fn list_running_desktop_apps() -> Vec<String> {
    struct Collector {
        self_pid: u32,
        names: BTreeSet<String>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-pinned `Collector` for the duration of `EnumWindows`.
        let collector = unsafe { &mut *(lparam.0 as *mut Collector) };
        // SAFETY: `IsWindowVisible` & `GetWindowThreadProcessId` are read-only queries on `hwnd`.
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        // SAFETY: `pid` is a valid stack mutable u32.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == collector.self_pid {
            return BOOL(1);
        }
        // SAFETY: Request limited read-only query access to inspect executable name.
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return BOOL(1);
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `handle` is open and `buf` holds `len` writable UTF-16 code units.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR::from_raw(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok()
        };
        // SAFETY: Always close the opened process handle before returning.
        let _ = unsafe { CloseHandle(handle) };

        if ok && len > 0 {
            let exe_path = String::from_utf16_lossy(&buf[..len as usize]);
            if let Some(stem) = Path::new(&exe_path).file_stem().and_then(|s| s.to_str()) {
                let trimmed = stem.trim();
                if !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("ApplicationFrameHost")
                    && !trimmed.eq_ignore_ascii_case("TextInputHost")
                    && !trimmed.eq_ignore_ascii_case("ShellExperienceHost")
                    && !trimmed.eq_ignore_ascii_case("explorer")
                {
                    collector.names.insert(trimmed.to_owned());
                }
            }
        }
        BOOL(1)
    }

    let mut collector = Collector {
        self_pid: std::process::id(),
        names: BTreeSet::new(),
    };
    // SAFETY: `enum_cb` runs synchronously within `EnumWindows` while `collector` stays pinned on stack.
    let _ = unsafe {
        EnumWindows(
            Some(enum_cb),
            LPARAM(&mut collector as *mut Collector as isize),
        )
    };
    collector.names.into_iter().collect()
}

fn trim_process_working_set() {
    // SAFETY: Passing `usize::MAX` (`-1`) for both minimum and maximum working set sizes
    // to `SetProcessWorkingSetSizeEx` on `GetCurrentProcess()` is the documented Win32 API
    // to cooperatively trim idle pages from the current process working set.
    unsafe {
        let _ = SetProcessWorkingSetSizeEx(
            GetCurrentProcess(),
            usize::MAX,
            usize::MAX,
            SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
        );
    }
}

fn try_acquire_single_instance_mutex() -> Option<isize> {
    let mut name_utf16: Vec<u16> = "Local\\ClipboardX_SingleInstance_v1"
        .encode_utf16()
        .collect();
    name_utf16.push(0);
    // SAFETY: `name_utf16` is a valid null-terminated UTF-16 buffer alive across `CreateMutexW`;
    // `GetLastError()` immediately inspects whether another process already owns the named mutex.
    unsafe {
        let handle = CreateMutexW(None, false, PCWSTR(name_utf16.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            None
        } else {
            Some(handle.0 as isize)
        }
    }
}

fn close_mutex_handle(raw_handle: isize) {
    if raw_handle != 0 {
        // SAFETY: `raw_handle` was returned by `CreateMutexW` and owned uniquely by `SingleInstanceGuard`.
        unsafe {
            let _ = CloseHandle(HANDLE(raw_handle as *mut core::ffi::c_void));
        }
    }
}

fn begin_window_resize(edge: WindowResizeEdge) {
    let hit_test = match edge {
        WindowResizeEdge::Top => HTTOP,
        WindowResizeEdge::TopRight => HTTOPRIGHT,
        WindowResizeEdge::Right => HTRIGHT,
        WindowResizeEdge::BottomRight => HTBOTTOMRIGHT,
        WindowResizeEdge::Bottom => HTBOTTOM,
        WindowResizeEdge::BottomLeft => HTBOTTOMLEFT,
        WindowResizeEdge::Left => HTLEFT,
        WindowResizeEdge::TopLeft => HTTOPLEFT,
    };
    post_nc_lbutton_down(hit_test);
}

fn post_nc_lbutton_down(hit_test: u32) {
    let Some(hwnd) = resolve_own_hwnd() else {
        return;
    };
    // SAFETY: `hwnd` was validated by `resolve_own_hwnd`; `GetCursorPos` reads the cursor;
    // `ReleaseCapture` + `PostMessageW` queues `WM_NCLBUTTONDOWN` asynchronously so GPUI
    // releases its active `App` RefCell borrow before Win32 enters its modal move/resize loop.
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let packed_pos = (((pt.y as i16 as u16) as usize) << 16) | ((pt.x as i16 as u16) as usize);
        let _ = ReleaseCapture();
        let _ = PostMessageW(
            Some(hwnd),
            WM_NCLBUTTONDOWN,
            WPARAM(hit_test as usize),
            LPARAM(packed_pos as isize),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VK_V: i32 = 0x56;

    #[test]
    fn alt_v_physical_hold_tracks_modifier_and_main_key_independently() {
        let both_down = |vk: i32| vk == VK_MENU.0 as i32 || vk == VK_V;
        let only_v_down = |vk: i32| vk == VK_V;
        let only_alt_down = |vk: i32| vk == VK_MENU.0 as i32;
        let none_down = |_vk: i32| false;

        // Alt + V held simultaneously.
        assert!(is_modifier_held_with("Alt+V", both_down));
        assert!(is_main_key_held_with("Alt+V", both_down));

        // User released Alt first while still holding V -> main key stays held so 'vvvv' cannot leak.
        assert!(!is_modifier_held_with("Alt+V", only_v_down));
        assert!(is_main_key_held_with("Alt+V", only_v_down));

        // User released V first while still holding Alt -> modifier stays held.
        assert!(is_modifier_held_with("Alt+V", only_alt_down));
        assert!(!is_main_key_held_with("Alt+V", only_alt_down));

        // All keys released.
        assert!(!is_modifier_held_with("Alt+V", none_down));
        assert!(!is_main_key_held_with("Alt+V", none_down));
    }

    #[test]
    fn modifier_and_main_key_detection_covers_win_cmd_meta_and_extended_keys() {
        let rwin_v = |vk: i32| vk == VK_RWIN.0 as i32 || vk == VK_V;
        assert!(is_modifier_held_with("Win+V", rwin_v));
        assert!(is_modifier_held_with("Cmd+V", rwin_v));
        assert!(is_modifier_held_with("Meta+V", rwin_v));
        assert!(is_main_key_held_with("Win+V", rwin_v));

        // Without any modifier token, modifier_held must return false.
        assert!(!is_modifier_held_with("F8", |_| true));
        assert_eq!(parse_main_key_vk("Alt+F8"), Some(0x77));
        assert_eq!(parse_main_key_vk("Ctrl+\\"), Some(0xDC));
        assert_eq!(parse_main_key_vk("Alt+Insert"), Some(0x2D));
        assert_eq!(parse_main_key_vk("Ctrl+PageDown"), Some(0x22));
        assert_eq!(parse_main_key_vk("Ctrl+Shift+1"), Some(0x31));
        assert_eq!(parse_main_key_vk("Alt+"), None);
    }

    #[test]
    fn rounded_box_hit_test_passes_through_corner_exterior_and_hits_interior() {
        let rbox = RoundedBox {
            left: 10,
            top: 10,
            right: 110,
            bottom: 110,
            radius: 14,
        };
        assert!(rbox.contains_point(60, 60, true));
        // Outside bounding box.
        assert!(!rbox.contains_point(9, 60, true));
        assert!(!rbox.contains_point(110, 60, true));
        // Top-left corner exterior pixel is outside rounded arc.
        assert!(!rbox.contains_point(10, 10, true));
        // Pixel just inside the arc at top-left.
        assert!(rbox.contains_point(24, 10, true));
    }

    #[test]
    fn dpi_logical_shadow_margin_converts_accurately_across_monitors() {
        // Configured on a 150% (144 DPI) primary monitor with 78px physical shadow (52px logical).
        let logical_margin = phys_to_logical_x100(78, 144);
        assert_eq!(logical_margin, 5200);
        // Dragging onto 100% (96 DPI), 125% (120 DPI), 150% (144 DPI), and 200% (192 DPI) screens.
        assert_eq!(logical_x100_to_phys(logical_margin, 96), 52);
        assert_eq!(logical_x100_to_phys(logical_margin, 120), 65);
        assert_eq!(logical_x100_to_phys(logical_margin, 144), 78);
        assert_eq!(logical_x100_to_phys(logical_margin, 192), 104);

        // Zero DPI gracefully falls back to 96 DPI without division by zero.
        assert_eq!(phys_to_logical_x100(52, 0), 5200);
        assert_eq!(logical_x100_to_phys(5200, 0), 52);
    }

    #[test]
    fn pin_sticker_registry_dedups_and_prunes_stale_handles() {
        let mut reg = vec![101, 202];
        register_pin_sticker_in(&mut reg, 303, |h| h != 101);
        assert_eq!(reg, vec![202, 303]);

        // Duplicate handle is not inserted twice.
        register_pin_sticker_in(&mut reg, 303, |_| true);
        assert_eq!(reg, vec![202, 303]);
    }

    #[test]
    fn native_ctrl_v_input_batch_is_atomic_and_uses_vk_codes() {
        let inputs = build_ctrl_v_inputs();
        assert_eq!(inputs.len(), 4);
        // SAFETY: `build_ctrl_v_inputs` initializes all 4 entries as `INPUT_KEYBOARD` (`ki`).
        unsafe {
            assert_eq!(inputs[0].Anonymous.ki.wVk, VK_CONTROL);
            assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[1].Anonymous.ki.wVk, super::VK_V);
            assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(inputs[2].Anonymous.ki.wVk, super::VK_V);
            assert_eq!(inputs[2].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(inputs[3].Anonymous.ki.wVk, VK_CONTROL);
            assert_eq!(inputs[3].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }

    #[test]
    fn atomic_window_transition_degrades_safely_without_main_window_or_oversized_bounds() {
        reset_own_window_hwnd();
        // Without a live main window, beginning an atomic transition cleanly returns false.
        assert!(!begin_atomic_window_transition(100, 100, 328, 420, false));
        // Oversized capture bounds are rejected safely without allocating a giant DIB.
        assert!(!begin_atomic_window_transition(0, 0, 8192, 420, true));
        // Finishing / hiding when inactive is an idempotent no-op.
        finish_atomic_window_transition(false);
        hide_freeze_curtain();
    }

    #[test]
    fn freeze_curtain_window_supports_layered_dib_and_dwm_cloak_roundtrip() {
        let Some(curtain) = ensure_freeze_curtain_hwnd() else {
            return;
        };
        assert_eq!(
            WINDOW_ROLES.role_of(curtain.0 as isize),
            Some(WindowRole::FreezeCurtain)
        );

        // Verify the exact 32bpp top-down DIB + `UpdateLayeredWindow(ULW_ALPHA, AlphaFormat=0)`
        // + `DWMWA_CLOAK` roundtrip on the real Win32 desktop compositor while keeping the
        // curtain window hidden (`SW_HIDE`) so no visual artifact appears during test runs.
        // SAFETY: Operates strictly on our process-owned hidden `curtain` HWND and frees all GDI
        // handles before returning.
        unsafe {
            let screen_dc = GetDC(None);
            assert!(!screen_dc.is_invalid());
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            assert!(!mem_dc.is_invalid());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 16,
                    biHeight: -16,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbm = CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
            assert!(hbm.is_ok());
            if let Ok(hbm) = hbm {
                let old_obj = SelectObject(mem_dc, hbm.into());
                let pt_dst = POINT {
                    x: -32000,
                    y: -32000,
                };
                let pt_src = POINT { x: 0, y: 0 };
                let sz = SIZE { cx: 16, cy: 16 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: 0,
                };
                let layered = UpdateLayeredWindow(
                    curtain,
                    Some(screen_dc),
                    Some(&pt_dst),
                    Some(&sz),
                    Some(mem_dc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                assert!(layered.is_ok());
                let _ = SelectObject(mem_dc, old_obj);
                let _ = DeleteObject(hbm.into());
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }

        assert!(set_window_cloaked(curtain, true));
        assert!(set_window_cloaked(curtain, false));

        // Verify explicit topmost band promotion & demotion so unpinning the main window never
        // leaves the freeze curtain stuck in the `WS_EX_TOPMOST` band.
        sync_curtain_topmost_band(curtain, true);
        // SAFETY: Read-only extended style query on our process-owned hidden `curtain` HWND.
        let is_topmost_after_promote =
            unsafe { (GetWindowLongPtrW(curtain, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0 };
        assert!(is_topmost_after_promote);

        sync_curtain_topmost_band(curtain, false);
        // SAFETY: Read-only extended style query on our process-owned hidden `curtain` HWND.
        let is_topmost_after_demote =
            unsafe { (GetWindowLongPtrW(curtain, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0 };
        assert!(!is_topmost_after_demote);

        hide_freeze_curtain();
    }

    #[test]
    fn window_role_registry_enforces_mutual_exclusion_across_all_five_roles() {
        let reg = WindowRoleRegistry::new();
        reg.register_with_liveness(WindowRole::Main, 1001, |_| true);
        reg.register_with_liveness(WindowRole::HoverPreview, 2002, |_| true);
        reg.register_with_liveness(WindowRole::TrayMenu, 3003, |_| true);
        reg.register_with_liveness(WindowRole::FreezeCurtain, 4004, |_| true);
        reg.register_with_liveness(WindowRole::PinSticker, 5005, |_| true);
        reg.register_with_liveness(WindowRole::PinSticker, 5006, |_| true);

        assert_eq!(reg.role_of(1001), Some(WindowRole::Main));
        assert_eq!(reg.role_of(2002), Some(WindowRole::HoverPreview));
        assert_eq!(reg.role_of(3003), Some(WindowRole::TrayMenu));
        assert_eq!(reg.role_of(4004), Some(WindowRole::FreezeCurtain));
        assert_eq!(reg.role_of(5005), Some(WindowRole::PinSticker));
        assert_eq!(reg.role_of(5006), Some(WindowRole::PinSticker));
        assert_eq!(reg.role_of(9999), None);

        // Every other role must recognize handles reserved by any other role.
        assert!(reg.is_reserved_for_other_role(2002, WindowRole::Main));
        assert!(reg.is_reserved_for_other_role(3003, WindowRole::Main));
        assert!(reg.is_reserved_for_other_role(4004, WindowRole::Main));
        assert!(reg.is_reserved_for_other_role(5005, WindowRole::Main));
        assert!(!reg.is_reserved_for_other_role(1001, WindowRole::Main));
        assert!(!reg.is_reserved_for_other_role(9999, WindowRole::Main));

        // Re-registering an OS-recycled HWND into a new role automatically evicts the prior role.
        reg.register_with_liveness(WindowRole::TrayMenu, 5005, |_| true);
        assert_eq!(reg.role_of(5005), Some(WindowRole::TrayMenu));
        assert!(reg.is_reserved_for_other_role(5005, WindowRole::PinSticker));
        assert!(!reg.is_reserved_for_other_role(5005, WindowRole::TrayMenu));

        // Unregistering frees the handle cleanly.
        reg.unregister(WindowRole::TrayMenu);
        assert_eq!(reg.role_of(5005), None);
        assert!(!reg.is_reserved_for_other_role(5005, WindowRole::Main));

        // Prunes stale pin stickers when registering a new one.
        reg.register_with_liveness(WindowRole::PinSticker, 5007, |h| h != 5006);
        assert_eq!(reg.role_of(5006), None);
        assert_eq!(reg.role_of(5007), Some(WindowRole::PinSticker));
    }

    #[test]
    fn caret_rect_validator_filters_synthetic_zero_and_oversized_rects() {
        assert_eq!(validate_and_normalize_caret_rect(0, 0, 0, 0), None);
        assert_eq!(validate_and_normalize_caret_rect(50, 20, 40, 40), None);
        assert_eq!(validate_and_normalize_caret_rect(10, 20, 12, 20), None);
        assert_eq!(validate_and_normalize_caret_rect(0, 0, 800, 600), None);
        assert_eq!(validate_and_normalize_caret_rect(0, 0, 250, 20), None);

        // Zero-width vertical bar caret normalizes width to at least 1px.
        assert_eq!(
            validate_and_normalize_caret_rect(120, 44, 120, 62),
            Some((120, 44, 121, 62))
        );
        // Standard caret rectangle passes through untouched.
        assert_eq!(
            validate_and_normalize_caret_rect(120, 44, 122, 62),
            Some((120, 44, 122, 62))
        );
    }

    #[test]
    fn monitor_work_areas_and_point_lookup_agree_on_live_desktop() {
        let areas = all_monitor_work_areas();
        assert!(!areas.is_empty());
        for &(l, t, r, b) in &areas {
            assert!(r > l);
            assert!(b > t);
            let cx = l + (r - l) / 2;
            let cy = t + (b - t) / 2;
            assert_eq!(monitor_work_area_at(cx, cy), Some((l, t, r, b)));
        }
    }

    #[test]
    fn native_key_tap_input_batch_is_atomic_for_tab_and_enter() {
        for (key, expected_vk) in [
            (SimulatedKey::Tab, VK_TAB),
            (SimulatedKey::Enter, VK_RETURN),
        ] {
            let inputs = build_key_tap_inputs(key);
            assert_eq!(inputs.len(), 2);
            // SAFETY: `build_key_tap_inputs` initializes both entries as `INPUT_KEYBOARD` (`ki`).
            unsafe {
                assert_eq!(inputs[0].Anonymous.ki.wVk, expected_vk);
                assert_eq!(inputs[0].Anonymous.ki.dwFlags, KEYBD_EVENT_FLAGS(0));
                assert_eq!(inputs[1].Anonymous.ki.wVk, expected_vk);
                assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            }
        }
    }
}
