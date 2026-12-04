//! macOS Cocoa / CoreGraphics / Accessibility implementation of [`super::PlatformFfi`].
//!
//! Uses direct stable C ABI links against macOS system frameworks (`ApplicationServices`,
//! `CoreFoundation`, `CoreGraphics`, and `libobjc`) with zero extra third-party dependencies.
//! Every `unsafe` block is narrowly scoped with an explicit `// SAFETY:` invariant comment,
//! and all coordinate math stays unified in physical pixels (scaled by `backingScaleFactor`)
//! to match Windows and Linux HiDPI contracts.

#![allow(unsafe_code)]

use std::collections::BTreeSet;
use std::ffi::{CStr, CString, c_char, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use clipboardx_model::{ForegroundWindowToken, PlatformError, SimulatedKey};

use super::shared::{
    FileSingleInstanceLock, SharedWindowRole, SharedWindowRoleRegistry, clamp_origin_in_work_area,
    cocoa_rect_to_top_left, compute_hover_popup_layout, compute_transient_popup_origin,
    is_macos_confidential_pasteboard_type, macos_virtual_keycode, point_in_rect,
    select_work_area_for_point, top_left_to_cocoa_origin,
};
use super::{
    ActiveWindowInfo, HoverPopupPlacement, PlatformFfi, WindowResizeEdge,
    query_unix_utc_offset_seconds,
};
use crate::hotkey::parse_hotkey_spec;

pub(super) struct MacOsFfi;

pub(super) struct SingleInstanceHandle(FileSingleInstanceLock);

unsafe extern "C" {
    fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
}

/// Atomically exchanges two application directories on the same macOS volume.
pub fn swap_app_bundles(installed: &Path, staged: &Path) -> io::Result<()> {
    const RENAME_SWAP: u32 = 0x0000_0002;
    let from = CString::new(installed.as_os_str().as_bytes())?;
    let to = CString::new(staged.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and remain valid for this synchronous call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

static WINDOW_ROLES: SharedWindowRoleRegistry = SharedWindowRoleRegistry::new();
static HOVER_CARD_RECT_PHYS: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_AX_VALUE_TYPE_CGRECT: u32 = 3;
const K_VK_ANSI_V: u16 = 0x09;
const K_VK_RETURN: u16 = 0x24;
const K_VK_TAB: u16 = 0x30;
const NS_NORMAL_WINDOW_LEVEL: isize = 0;
const NS_FLOATING_WINDOW_LEVEL: isize = 3;
const NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES: usize = 1 << 0;
const NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY: usize = 1 << 8;
const NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateSystemWide() -> *mut c_void;
    fn AXUIElementCopyAttributeValue(
        element: *mut c_void,
        attribute: *const c_void,
        value: *mut *mut c_void,
    ) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: *mut c_void,
        attribute: *const c_void,
        parameter: *const c_void,
        result: *mut *mut c_void,
    ) -> i32;
    fn AXValueGetValue(value: *const c_void, value_type: u32, value_ptr: *mut c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFUserNotificationDisplayAlert(
        timeout: f64,
        flags: usize,
        icon_url: *const c_void,
        sound_url: *const c_void,
        localization_url: *const c_void,
        title: *const c_void,
        message: *const c_void,
        default_button: *const c_void,
        alternate_button: *const c_void,
        other_button: *const c_void,
        response: *mut usize,
    ) -> i32;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *const c_void) -> CgPoint;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CgRect;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    fn objc_msgSend();
    #[cfg(target_arch = "x86_64")]
    fn objc_msgSend_stret();
}

struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: Pairs `objc_autoreleasePoolPush` with `objc_autoreleasePoolPop` on drop.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases the pool created on this thread in `AutoreleasePool::new`.
            unsafe {
                objc_autoreleasePoolPop(self.0);
            }
            self.0 = null_mut();
        }
    }
}

struct CfGuard(*const c_void);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases a CoreFoundation object owned by this guard.
            unsafe {
                CFRelease(self.0);
            }
            self.0 = null();
        }
    }
}

unsafe fn cls(name: &CStr) -> *mut c_void {
    // SAFETY: `name` is a guaranteed NUL-terminated static CStr literal.
    unsafe { objc_getClass(name.as_ptr()) }
}

unsafe fn sel(name: &CStr) -> *mut c_void {
    // SAFETY: `name` is a guaranteed NUL-terminated static CStr literal.
    unsafe { sel_registerName(name.as_ptr()) }
}

unsafe fn msg_ptr0(obj: *mut c_void, s: *mut c_void) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Casts `objc_msgSend` to exact non-variadic 0-arg signature.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_ptr1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic ObjC message send taking one `usize`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_ptr1_i32(obj: *mut c_void, s: *mut c_void, a1: i32) -> *mut c_void {
    if obj.is_null() {
        return null_mut();
    }
    // SAFETY: Exact non-variadic ObjC message send taking one `i32` (`pid_t`).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_usize0(obj: *mut c_void, s: *mut c_void) -> usize {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic ObjC message send returning `NSUInteger`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_i32_0(obj: *mut c_void, s: *mut c_void) -> i32 {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic ObjC message send returning `i32` (`pid_t`).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_isize0(obj: *mut c_void, s: *mut c_void) -> isize {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: Exact non-variadic ObjC message send returning `NSInteger`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_f64_0(obj: *mut c_void, s: *mut c_void) -> f64 {
    if obj.is_null() {
        return 1.0;
    }
    // SAFETY: Exact non-variadic ObjC message send returning `CGFloat` (`f64` on 64-bit macOS).
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64 =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_bool0(obj: *mut c_void, s: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Exact non-variadic ObjC message send returning `BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s) }
}

unsafe fn msg_bool1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Exact non-variadic ObjC message send `(usize) -> BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn msg_void1_ptr(obj: *mut c_void, s: *mut c_void, a1: *mut c_void) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic ObjC message send `(id) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) };
}

unsafe fn msg_void1_isize(obj: *mut c_void, s: *mut c_void, a1: isize) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic ObjC message send `(NSInteger) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) };
}

unsafe fn msg_void1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic ObjC message send `(NSUInteger) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) };
}

unsafe fn msg_void1_bool(obj: *mut c_void, s: *mut c_void, a1: bool) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic ObjC message send `(BOOL) -> void`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, bool) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) };
}

unsafe fn msg_void_set_frame(obj: *mut c_void, frame: CgRect, display: bool, animate: bool) {
    if obj.is_null() {
        return;
    }
    // SAFETY: Exact non-variadic ObjC message send for `setFrame:display:animate:`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, CgRect, bool, bool) =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe {
        f(
            obj,
            sel(c"setFrame:display:animate:"),
            frame,
            display,
            animate,
        );
    }
}

unsafe fn msg_rect0(obj: *mut c_void, s: *mut c_void) -> CgRect {
    if obj.is_null() {
        return CgRect::default();
    }
    #[cfg(target_arch = "x86_64")]
    {
        let mut out = CgRect::default();
        // SAFETY: On x86_64 macOS, 32-byte `NSRect` struct returns use `objc_msgSend_stret`.
        let f: unsafe extern "C" fn(*mut CgRect, *mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(objc_msgSend_stret as *const c_void) };
        unsafe { f(&mut out, obj, s) };
        out
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        // SAFETY: On aarch64 macOS, all struct returns use `objc_msgSend`.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CgRect =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s) }
    }
}

unsafe fn nsstring_to_rust(ns_str: *mut c_void) -> Option<String> {
    if ns_str.is_null() {
        return None;
    }
    // SAFETY: `UTF8String` returns a NUL-terminated UTF-8 C string owned by the autorelease pool.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    let ptr = unsafe { f(ns_str, sel(c"UTF8String")) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a valid NUL-terminated UTF-8 pointer from `NSString::UTF8String`.
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .trim()
        .to_owned();
    if s.is_empty() { None } else { Some(s) }
}

unsafe fn msg_bool1_isize(obj: *mut c_void, s: *mut c_void, a1: isize) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: Exact non-variadic ObjC message send `(NSInteger) -> BOOL`.
    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) -> bool =
        unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
    unsafe { f(obj, s, a1) }
}

unsafe fn shared_application() -> *mut c_void {
    // SAFETY: Queries `[NSApplication sharedApplication]`.
    unsafe { msg_ptr0(cls(c"NSApplication"), sel(c"sharedApplication")) }
}

/// Keeps ClipboardX in `NSApplicationActivationPolicyAccessory` (`1`) so it lives cleanly
/// in the macOS menu bar without leaving an unresponsive Dock icon when windows hide.
unsafe fn ensure_accessory_activation_policy() {
    const NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY: isize = 1;
    // SAFETY: Queries and updates `NSApplication.activationPolicy` on the running app instance.
    unsafe {
        let app = shared_application();
        if !app.is_null()
            && msg_isize0(app, sel(c"activationPolicy"))
                != NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY
        {
            let _ = msg_bool1_isize(
                app,
                sel(c"setActivationPolicy:"),
                NS_APPLICATION_ACTIVATION_POLICY_ACCESSORY,
            );
        }
    }
}

unsafe fn shared_workspace() -> *mut c_void {
    // SAFETY: Queries `[NSWorkspace sharedWorkspace]`.
    unsafe { msg_ptr0(cls(c"NSWorkspace"), sel(c"sharedWorkspace")) }
}

fn primary_display_height_pts() -> f64 {
    // SAFETY: `CGMainDisplayID` and `CGDisplayBounds` are read-only CoreGraphics C queries.
    let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    if bounds.size.height > 1.0 {
        bounds.size.height
    } else {
        1080.0
    }
}

fn cursor_location_pts() -> Option<CgPoint> {
    // SAFETY: `CGEventCreate(NULL)` returns a temporary event holding global cursor location.
    let ev = unsafe { CGEventCreate(null()) };
    if ev.is_null() {
        return None;
    }
    let loc = unsafe { CGEventGetLocation(ev) };
    unsafe {
        CFRelease(ev);
    }
    Some(loc)
}

/// Returns a globally consistent backing scale factor matching the active display:
/// 1) the registered live main `NSWindow`'s `backingScaleFactor` (matches GPUI `window.scale_factor()`
///    exactly on heterogeneous Retina 2x + external 1x setups),
/// 2) otherwise the `NSScreen` containing the current global pointer,
/// 3) finally falling back to the primary screen (`[NSScreen screens][0]`).
fn active_coord_scale() -> f64 {
    let _pool = AutoreleasePool::new();
    // SAFETY: Reads `backingScaleFactor` from validated live `NSWindow` / `NSScreen` instances.
    unsafe {
        let cached_main = WINDOW_ROLES.get(SharedWindowRole::Main) as *mut c_void;
        if !cached_main.is_null() && is_nswindow_live(cached_main) {
            let scale = msg_f64_0(cached_main, sel(c"backingScaleFactor"));
            if scale.is_finite() && (1.0..=4.0).contains(&scale) {
                return scale;
            }
        }
        let screens = msg_ptr0(cls(c"NSScreen"), sel(c"screens"));
        let count = msg_usize0(screens, sel(c"count"));
        if count > 0 {
            let obj_at = sel(c"objectAtIndex:");
            let frame_sel = sel(c"frame");
            let scale_sel = sel(c"backingScaleFactor");
            if let Some(cur) = cursor_location_pts() {
                let primary_h = primary_display_height_pts();
                let cur_x = cur.x.round() as i32;
                let cur_y = cur.y.round() as i32;
                for i in 0..count {
                    let scr = msg_ptr1_usize(screens, obj_at, i);
                    if scr.is_null() {
                        continue;
                    }
                    let frame = msg_rect0(scr, frame_sel);
                    let rect = cocoa_rect_to_top_left(
                        primary_h,
                        frame.origin.x,
                        frame.origin.y,
                        frame.size.width,
                        frame.size.height,
                    );
                    if point_in_rect(rect, cur_x, cur_y) {
                        let scale = msg_f64_0(scr, scale_sel);
                        if scale.is_finite() && (1.0..=4.0).contains(&scale) {
                            return scale;
                        }
                    }
                }
            }
            let first = msg_ptr1_usize(screens, obj_at, 0);
            let scale = msg_f64_0(first, scale_sel);
            if scale.is_finite() && (1.0..=4.0).contains(&scale) {
                return scale;
            }
        }
    }
    1.0
}

fn scale_pts_to_phys_rect(rect_pts: (i32, i32, i32, i32), scale: f64) -> (i32, i32, i32, i32) {
    (
        (f64::from(rect_pts.0) * scale).round() as i32,
        (f64::from(rect_pts.1) * scale).round() as i32,
        (f64::from(rect_pts.2) * scale).round() as i32,
        (f64::from(rect_pts.3) * scale).round() as i32,
    )
}

unsafe fn is_nswindow_live(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    // SAFETY: Verifies `ptr` is still present in `[NSApp windows]` before sending any messages.
    unsafe {
        let app = shared_application();
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        for i in 0..count {
            if msg_ptr1_usize(windows, obj_at, i) == ptr {
                return true;
            }
        }
        false
    }
}

unsafe fn resolve_role_window(role: SharedWindowRole) -> Option<*mut c_void> {
    let cached = WINDOW_ROLES.get(role) as *mut c_void;
    if !cached.is_null() && unsafe { is_nswindow_live(cached) } {
        return Some(cached);
    }
    if role != SharedWindowRole::Main {
        return None;
    }
    // SAFETY: Falls back to key/main/visible `NSWindow` not reserved for another ClipboardX role.
    unsafe {
        let app = shared_application();
        let key = msg_ptr0(app, sel(c"keyWindow"));
        if !key.is_null() && !WINDOW_ROLES.is_reserved_for_other_role(key as usize, role) {
            WINDOW_ROLES.register(role, key as usize);
            return Some(key);
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let is_visible = sel(c"isVisible");
        for i in 0..count {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if !win.is_null()
                && !WINDOW_ROLES.is_reserved_for_other_role(win as usize, role)
                && msg_bool0(win, is_visible)
            {
                WINDOW_ROLES.register(role, win as usize);
                return Some(win);
            }
        }
        None
    }
}

unsafe fn capture_active_window_for_role(role: SharedWindowRole) {
    let _pool = AutoreleasePool::new();
    // SAFETY: Captures the currently key or most recently added visible unreserved `NSWindow`.
    unsafe {
        let app = shared_application();
        let key = msg_ptr0(app, sel(c"keyWindow"));
        if !key.is_null() && !WINDOW_ROLES.is_reserved_for_other_role(key as usize, role) {
            WINDOW_ROLES.register(role, key as usize);
            return;
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let is_visible = sel(c"isVisible");
        for i in (0..count).rev() {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if !win.is_null()
                && !WINDOW_ROLES.is_reserved_for_other_role(win as usize, role)
                && msg_bool0(win, is_visible)
            {
                WINDOW_ROLES.register(role, win as usize);
                return;
            }
        }
    }
}

unsafe fn window_visual_rect_phys(win: *mut c_void) -> (i32, i32, i32, i32) {
    let scale = active_coord_scale();
    let primary_h = primary_display_height_pts();
    // SAFETY: `win` was verified live via `is_nswindow_live`.
    let frame = unsafe { msg_rect0(win, sel(c"frame")) };
    let pts = cocoa_rect_to_top_left(
        primary_h,
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    scale_pts_to_phys_rect(pts, scale)
}

unsafe fn set_window_bounds_phys(win: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
    let scale = active_coord_scale();
    let primary_h = primary_display_height_pts();
    let x_pts = (f64::from(x) / scale).round() as i32;
    let y_pts = (f64::from(y) / scale).round() as i32;
    let w_pts = (f64::from(w.max(24)) / scale).round().max(24.0);
    let h_pts = (f64::from(h.max(24)) / scale).round().max(24.0);
    let (cx, cy) = top_left_to_cocoa_origin(primary_h, x_pts, y_pts, h_pts as i32);
    let rect = CgRect {
        origin: CgPoint { x: cx, y: cy },
        size: CgSize {
            width: w_pts,
            height: h_pts,
        },
    };
    // SAFETY: `win` is a verified live `NSWindow*`.
    unsafe {
        msg_void_set_frame(win, rect, true, false);
    }
}

fn post_key_event(keycode: u16, flags: u64) -> Result<(), PlatformError> {
    // SAFETY: Posts paired key-down and key-up CoreGraphics keyboard events and releases both refs.
    unsafe {
        let down = CGEventCreateKeyboardEvent(null(), keycode, true);
        let up = CGEventCreateKeyboardEvent(null(), keycode, false);
        if down.is_null() || up.is_null() {
            if !down.is_null() {
                CFRelease(down);
            }
            if !up.is_null() {
                CFRelease(up);
            }
            return Err(PlatformError::InputSimulation(
                "CGEventCreateKeyboardEvent returned null".to_owned(),
            ));
        }
        CGEventSetFlags(down, flags);
        CGEventSetFlags(up, flags);
        CGEventPost(K_CG_HID_EVENT_TAP, down);
        CGEventPost(K_CG_HID_EVENT_TAP, up);
        CFRelease(down);
        CFRelease(up);
    }
    Ok(())
}

fn cf_str(text: &str) -> Option<CfGuard> {
    let cstr = CString::new(text).ok()?;
    // SAFETY: Creates an owned `CFStringRef` from valid UTF-8 C string; released by `CfGuard`.
    let raw =
        unsafe { CFStringCreateWithCString(null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8) };
    if raw.is_null() {
        None
    } else {
        Some(CfGuard(raw))
    }
}

/// Displays a recovery dialog from the installer, which has no application window of its own.
/// Returns true when the user chooses to reveal the retained bundle.
pub fn show_update_recovery_alert(title: &str, message: &str, reveal: &str) -> io::Result<bool> {
    const CAUTION_ALERT_LEVEL: usize = 2;
    const RESPONSE_MASK: usize = 3;
    const ALTERNATE_RESPONSE: usize = 1;
    let (Some(title), Some(message), Some(reveal)) =
        (cf_str(title), cf_str(message), cf_str(reveal))
    else {
        return Err(io::Error::other(
            "could not create update recovery dialog text",
        ));
    };
    let mut response = 0;
    // SAFETY: the three owned CFStrings and writable response out-parameter live throughout the
    // synchronous call. Null is allowed for optional URLs and button titles.
    let status = unsafe {
        CFUserNotificationDisplayAlert(
            0.0,
            CAUTION_ALERT_LEVEL,
            null(),
            null(),
            null(),
            title.0,
            message.0,
            null(),
            reveal.0,
            null(),
            &mut response,
        )
    };
    if status == 0 {
        Ok(response & RESPONSE_MASK == ALTERNATE_RESPONSE)
    } else {
        Err(io::Error::other(format!(
            "update recovery dialog failed (OSStatus {status})"
        )))
    }
}

impl PlatformFfi for MacOsFfi {
    type SingleInstanceHandle = SingleInstanceHandle;

    fn has_confidential_clipboard_marker() -> bool {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `[NSPasteboard generalPasteboard].types` and inspects UTI strings.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            let types = msg_ptr0(pb, sel(c"types"));
            let count = msg_usize0(types, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            for i in 0..count {
                let item = msg_ptr1_usize(types, obj_at, i);
                if let Some(name) = nsstring_to_rust(item)
                    && is_macos_confidential_pasteboard_type(&name)
                {
                    return true;
                }
            }
            false
        }
    }

    fn query_active_window_info() -> ActiveWindowInfo {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `frontmostApplication` metadata from `NSWorkspace`.
        unsafe {
            let ws = shared_workspace();
            let app = msg_ptr0(ws, sel(c"frontmostApplication"));
            if app.is_null() {
                return ActiveWindowInfo {
                    app_name: None,
                    app_id: None,
                };
            }
            let app_name = nsstring_to_rust(msg_ptr0(app, sel(c"localizedName")));
            let app_id = nsstring_to_rust(msg_ptr0(app, sel(c"bundleIdentifier")));
            ActiveWindowInfo { app_name, app_id }
        }
    }

    fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        let _pool = AutoreleasePool::new();
        let self_pid = std::process::id() as i32;
        // SAFETY: Queries `frontmostApplication.processIdentifier` via `NSWorkspace`.
        let pid = unsafe {
            let ws = shared_workspace();
            let app = msg_ptr0(ws, sel(c"frontmostApplication"));
            if app.is_null() {
                return None;
            }
            msg_i32_0(app, sel(c"processIdentifier"))
        };
        if pid <= 0 || pid == self_pid {
            None
        } else {
            Some(ForegroundWindowToken(pid as isize))
        }
    }

    fn restore_foreground_window(token: ForegroundWindowToken) -> Result<(), PlatformError> {
        let Ok(pid) = i32::try_from(token.0) else {
            return Ok(());
        };
        if pid <= 0 {
            return Ok(());
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Activates the target application by PID using `NSRunningApplication`.
        unsafe {
            let app = msg_ptr1_i32(
                cls(c"NSRunningApplication"),
                sel(c"runningApplicationWithProcessIdentifier:"),
                pid,
            );
            if !app.is_null() {
                let _ = msg_bool1_usize(
                    app,
                    sel(c"activateWithOptions:"),
                    NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS,
                );
            }
        }
        Ok(())
    }

    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        let Ok(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let mods = parsed.modifiers;
        if !(mods.ctrl || mods.alt || mods.shift || mods.win) {
            return false;
        }
        // SAFETY: `CGEventSourceFlagsState` is a read-only CoreGraphics state query.
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
        (!mods.ctrl || (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0)
            && (!mods.alt || (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0)
            && (!mods.shift || (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0)
            && (!mods.win || (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0)
    }

    fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        let Ok(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let Some(keycode) = macos_virtual_keycode(parsed.code) else {
            return false;
        };
        // SAFETY: `CGEventSourceKeyState` is a read-only CoreGraphics key query.
        unsafe { CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, keycode) }
    }

    fn are_any_modifiers_held() -> bool {
        // SAFETY: `CGEventSourceFlagsState` is a read-only CoreGraphics state query.
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
        let mask = K_CG_EVENT_FLAG_MASK_SHIFT
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_COMMAND;
        (flags & mask) != 0
    }

    fn is_restricted_wayland() -> bool {
        false
    }

    fn begin_native_window_drag() {
        let _pool = AutoreleasePool::new();
        // SAFETY: Starts an AppKit window drag using the current mouse event when available.
        unsafe {
            let app = shared_application();
            let event = msg_ptr0(app, sel(c"currentEvent"));
            if let Some(win) = resolve_role_window(SharedWindowRole::Main)
                && !event.is_null()
            {
                msg_void1_ptr(win, sel(c"performWindowDragWithEvent:"), event);
            }
        }
    }

    fn begin_native_window_resize(edge: WindowResizeEdge) {
        let _ = edge;
    }

    fn remember_own_window_hwnd() {
        let _pool = AutoreleasePool::new();
        // SAFETY: Enforces menu-bar-only Accessory policy and captures active main `NSWindow*`.
        unsafe {
            ensure_accessory_activation_policy();
            capture_active_window_for_role(SharedWindowRole::Main);
        }
    }

    fn reset_own_window_hwnd() {
        WINDOW_ROLES.unregister(SharedWindowRole::Main);
        let _pool = AutoreleasePool::new();
        // SAFETY: Re-asserts Accessory policy when the panel hides so no dead Dock icon remains.
        unsafe {
            ensure_accessory_activation_policy();
        }
    }

    fn register_hover_preview_hwnd() {
        // SAFETY: Captures newly created hover preview `NSWindow*` into `WINDOW_ROLES`.
        unsafe {
            capture_active_window_for_role(SharedWindowRole::HoverPreview);
        }
    }

    fn register_tray_popup_hwnd() {
        // SAFETY: Captures newly created tray menu `NSWindow*` into `WINDOW_ROLES`.
        unsafe {
            capture_active_window_for_role(SharedWindowRole::TrayMenu);
        }
    }

    fn is_own_process_foreground() -> bool {
        let _pool = AutoreleasePool::new();
        let self_pid = std::process::id() as i32;
        // SAFETY: Compares frontmost application PID against current process PID.
        unsafe {
            let ws = shared_workspace();
            let app = msg_ptr0(ws, sel(c"frontmostApplication"));
            !app.is_null() && msg_i32_0(app, sel(c"processIdentifier")) == self_pid
        }
    }

    fn is_cursor_over_own_window() -> Option<bool> {
        let rect = Self::own_window_visual_rect()?;
        let (cx, cy) = Self::cursor_screen_pos()?;
        Some(point_in_rect(rect, cx, cy))
    }

    fn set_own_window_topmost(topmost: bool) {
        let _pool = AutoreleasePool::new();
        // SAFETY: Updates `NSWindow` level and multi-Space collection behavior.
        unsafe {
            if let Some(win) = resolve_role_window(SharedWindowRole::Main) {
                let level = if topmost {
                    NS_FLOATING_WINDOW_LEVEL
                } else {
                    NS_NORMAL_WINDOW_LEVEL
                };
                msg_void1_isize(win, sel(c"setLevel:"), level);
                msg_void1_usize(
                    win,
                    sel(c"setCollectionBehavior:"),
                    NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
                        | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
                );
            }
        }
    }

    fn bring_own_window_to_front(keep_topmost: bool) {
        Self::set_own_window_topmost(keep_topmost);
        let _pool = AutoreleasePool::new();
        // SAFETY: Keeps menu-bar Accessory policy, activates ClipboardX, and raises its main `NSWindow`.
        unsafe {
            ensure_accessory_activation_policy();
            let app = shared_application();
            msg_void1_bool(app, sel(c"activateIgnoringOtherApps:"), true);
            if let Some(win) = resolve_role_window(SharedWindowRole::Main) {
                msg_void1_ptr(win, sel(c"makeKeyAndOrderFront:"), null_mut());
            }
        }
    }

    fn reset_transient_popup_hwnd() {
        WINDOW_ROLES.unregister(SharedWindowRole::TrayMenu);
    }

    fn configure_custom_shadow_window(phys_shadow_margin: i32, phys_corner_radius: i32) {
        let _ = (phys_shadow_margin, phys_corner_radius);
        let _pool = AutoreleasePool::new();
        // SAFETY: Keeps Accessory policy and ensures borderless transparency & multi-Space behavior.
        unsafe {
            ensure_accessory_activation_policy();
            if let Some(win) = resolve_role_window(SharedWindowRole::Main) {
                msg_void1_bool(win, sel(c"setOpaque:"), false);
                msg_void1_usize(
                    win,
                    sel(c"setCollectionBehavior:"),
                    NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
                        | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
                );
            }
        }
    }

    fn configure_transient_popup_window(
        phys_anchor_x: i32,
        phys_anchor_y: i32,
        phys_visual_w: i32,
        phys_visual_h: i32,
        phys_shadow_margin: i32,
    ) {
        let _pool = AutoreleasePool::new();
        let Some(work) = Self::monitor_work_area_at(phys_anchor_x, phys_anchor_y)
            .or_else(Self::cursor_monitor_work_area)
        else {
            return;
        };
        let (x, y) = compute_transient_popup_origin(
            phys_anchor_x,
            phys_anchor_y,
            phys_visual_w,
            phys_visual_h,
            work,
            phys_shadow_margin.max(8),
        );
        // SAFETY: Positions the registered tray menu `NSWindow` floating beside the tray anchor.
        unsafe {
            if let Some(win) = resolve_role_window(SharedWindowRole::TrayMenu) {
                msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL + 1);
                set_window_bounds_phys(win, x, y, phys_visual_w, phys_visual_h);
                msg_void1_ptr(win, sel(c"makeKeyAndOrderFront:"), null_mut());
            }
        }
    }

    fn configure_pin_sticker_window() {
        let _pool = AutoreleasePool::new();
        // SAFETY: Marks the active pin-sticker `NSWindow` as floating across Spaces.
        unsafe {
            capture_active_window_for_role(SharedWindowRole::PinSticker);
            if let Some(win) = resolve_role_window(SharedWindowRole::PinSticker) {
                msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL);
                msg_void1_usize(
                    win,
                    sel(c"setCollectionBehavior:"),
                    NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
                        | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
                );
            }
        }
    }

    fn own_window_visual_rect() -> Option<(i32, i32, i32, i32)> {
        let _pool = AutoreleasePool::new();
        // SAFETY: Queries validated main `NSWindow` frame in physical pixels.
        unsafe {
            let win = resolve_role_window(SharedWindowRole::Main)?;
            Some(window_visual_rect_phys(win))
        }
    }

    fn cursor_screen_y() -> Option<i32> {
        Self::cursor_screen_pos().map(|(_, y)| y)
    }

    fn cursor_screen_pos() -> Option<(i32, i32)> {
        let loc = cursor_location_pts()?;
        let scale = active_coord_scale();
        Some((
            (loc.x * scale).round() as i32,
            (loc.y * scale).round() as i32,
        ))
    }

    fn is_left_mouse_button_down() -> bool {
        // SAFETY: Read-only CoreGraphics button query (`0` = primary left button).
        unsafe { CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0) }
    }

    fn is_any_mouse_button_down() -> bool {
        // SAFETY: Read-only CoreGraphics queries for left (`0`), right (`1`), and middle (`2`).
        unsafe {
            CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0)
                || CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 1)
                || CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 2)
        }
    }

    fn move_own_window_visual_to(phys_visual_x: i32, phys_visual_y: i32) -> bool {
        let _pool = AutoreleasePool::new();
        // SAFETY: Translates main `NSWindow` while preserving its current size.
        unsafe {
            let Some(win) = resolve_role_window(SharedWindowRole::Main) else {
                return false;
            };
            let (l, t, r, b) = window_visual_rect_phys(win);
            set_window_bounds_phys(
                win,
                phys_visual_x,
                phys_visual_y,
                (r - l).max(24),
                (b - t).max(24),
            );
            true
        }
    }

    fn own_window_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        let (l, t, r, b) = Self::own_window_visual_rect()?;
        Self::monitor_work_area_at(l + (r - l) / 2, t + (b - t) / 2)
    }

    fn cursor_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        let (cx, cy) = Self::cursor_screen_pos()?;
        Self::monitor_work_area_at(cx, cy)
    }

    fn foreground_caret_screen_rect() -> Option<(i32, i32, i32, i32)> {
        if !Self::is_accessibility_trusted() {
            return None;
        }
        let attr_focused = cf_str("AXFocusedUIElement")?;
        let attr_range = cf_str("AXSelectedTextRange")?;
        let attr_bounds = cf_str("AXBoundsForRange")?;

        // SAFETY: Queries Accessibility system-wide focused element's caret bounds via C API.
        unsafe {
            let sys = AXUIElementCreateSystemWide();
            if sys.is_null() {
                return None;
            }
            let _sys_guard = CfGuard(sys);

            let mut focused: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(sys, attr_focused.0, &mut focused) != 0
                || focused.is_null()
            {
                return None;
            }
            let _focused_guard = CfGuard(focused);

            let mut range_val: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(focused, attr_range.0, &mut range_val) != 0
                || range_val.is_null()
            {
                return None;
            }
            let _range_guard = CfGuard(range_val);

            let mut bounds_val: *mut c_void = null_mut();
            if AXUIElementCopyParameterizedAttributeValue(
                focused,
                attr_bounds.0,
                range_val,
                &mut bounds_val,
            ) != 0
                || bounds_val.is_null()
            {
                return None;
            }
            let _bounds_guard = CfGuard(bounds_val);

            let mut rect = CgRect::default();
            if !AXValueGetValue(
                bounds_val,
                K_AX_VALUE_TYPE_CGRECT,
                (&mut rect as *mut CgRect).cast(),
            ) {
                return None;
            }
            if rect.size.height <= 0.0 || rect.size.height > 400.0 || rect.size.width > 200.0 {
                return None;
            }
            let scale = active_coord_scale();
            let l = (rect.origin.x * scale).round() as i32;
            let t = (rect.origin.y * scale).round() as i32;
            let r = ((rect.origin.x + rect.size.width.max(1.0)) * scale).round() as i32;
            let b = ((rect.origin.y + rect.size.height) * scale).round() as i32;
            Some((l, t, r.max(l + 1), b))
        }
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<(i32, i32, i32, i32)> {
        let areas = Self::all_monitor_work_areas();
        select_work_area_for_point(&areas, phys_x, phys_y)
    }

    fn all_monitor_work_areas() -> Vec<(i32, i32, i32, i32)> {
        let _pool = AutoreleasePool::new();
        let primary_h = primary_display_height_pts();
        let scale = active_coord_scale();
        let mut out = Vec::new();
        // SAFETY: Enumerates `[NSScreen screens]` and converts each `visibleFrame` to physical px.
        unsafe {
            let screens = msg_ptr0(cls(c"NSScreen"), sel(c"screens"));
            let count = msg_usize0(screens, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            let vis_sel = sel(c"visibleFrame");
            for i in 0..count {
                let scr = msg_ptr1_usize(screens, obj_at, i);
                if scr.is_null() {
                    continue;
                }
                let vf = msg_rect0(scr, vis_sel);
                if vf.size.width > 1.0 && vf.size.height > 1.0 {
                    let pts = cocoa_rect_to_top_left(
                        primary_h,
                        vf.origin.x,
                        vf.origin.y,
                        vf.size.width,
                        vf.size.height,
                    );
                    out.push(scale_pts_to_phys_rect(pts, scale));
                }
            }
        }
        out
    }

    fn apply_own_window_visual_bounds(
        phys_vis_x: i32,
        phys_vis_y: i32,
        phys_vis_w: i32,
        phys_vis_h: i32,
        topmost: Option<bool>,
    ) -> bool {
        if let Some(top) = topmost {
            Self::set_own_window_topmost(top);
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Atomically repositions and resizes the main `NSWindow`.
        unsafe {
            let Some(win) = resolve_role_window(SharedWindowRole::Main) else {
                return false;
            };
            set_window_bounds_phys(win, phys_vis_x, phys_vis_y, phys_vis_w, phys_vis_h);
            true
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
        let Some(main_rect) = Self::own_window_visual_rect() else {
            return true;
        };
        let work = Self::own_window_monitor_work_area().unwrap_or((0, 0, 1920, 1080));
        let ((canvas_x, canvas_y), on_left, card_rect) =
            compute_hover_popup_layout(main_rect, work, placement);
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = Some(card_rect);
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Positions and displays the hover preview `NSWindow` without stealing focus.
        unsafe {
            if let Some(win) = resolve_role_window(SharedWindowRole::HoverPreview) {
                msg_void1_isize(win, sel(c"setLevel:"), NS_FLOATING_WINDOW_LEVEL + 1);
                msg_void1_usize(
                    win,
                    sel(c"setCollectionBehavior:"),
                    NS_WINDOW_COLLECTION_BEHAVIOR_CAN_JOIN_ALL_SPACES
                        | NS_WINDOW_COLLECTION_BEHAVIOR_FULL_SCREEN_AUXILIARY,
                );
                set_window_bounds_phys(
                    win,
                    canvas_x,
                    canvas_y,
                    placement.phys_canvas_w,
                    placement.phys_canvas_h,
                );
                msg_void1_ptr(win, sel(c"orderFrontRegardless"), null_mut());
            }
        }
        on_left
    }

    fn is_cursor_over_hover_preview() -> Option<bool> {
        let (cx, cy) = Self::cursor_screen_pos()?;
        let cached_card = HOVER_CARD_RECT_PHYS.lock().ok().and_then(|g| *g);
        if let Some(rect) = cached_card {
            return Some(point_in_rect(rect, cx, cy));
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Queries validated hover preview `NSWindow` frame when cached card rect is absent.
        unsafe {
            let win = resolve_role_window(SharedWindowRole::HoverPreview)?;
            if !msg_bool0(win, sel(c"isVisible")) {
                return Some(false);
            }
            let rect = window_visual_rect_phys(win);
            Some(point_in_rect(rect, cx, cy))
        }
    }

    fn local_utc_offset_seconds() -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn hide_hover_preview_popup() {
        Self::restore_main_window_focus_from_hover_preview();
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = None;
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Orders out the cached hover preview `NSWindow` without destroying it.
        unsafe {
            if let Some(win) = resolve_role_window(SharedWindowRole::HoverPreview) {
                msg_void1_ptr(win, sel(c"orderOut:"), null_mut());
            }
        }
    }

    fn activate_hover_preview_popup() {
        if !Self::is_own_process_foreground() {
            return;
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: Makes the visible hover preview `NSWindow` key in-place for immediate text selection.
        unsafe {
            if let Some(win) = resolve_role_window(SharedWindowRole::HoverPreview)
                && msg_bool0(win, sel(c"isVisible"))
            {
                msg_void1_ptr(win, sel(c"makeKeyAndOrderFront:"), null_mut());
            }
        }
    }

    fn restore_main_window_focus_from_hover_preview() {
        let _pool = AutoreleasePool::new();
        // SAFETY: Returns key status to the main `NSWindow` only if hover preview currently holds it.
        unsafe {
            let app = shared_application();
            let key = msg_ptr0(app, sel(c"keyWindow"));
            let preview = WINDOW_ROLES.get(SharedWindowRole::HoverPreview) as *mut c_void;
            if !preview.is_null()
                && key == preview
                && let Some(main) = resolve_role_window(SharedWindowRole::Main)
                && msg_bool0(main, sel(c"isVisible"))
            {
                msg_void1_ptr(main, sel(c"makeKeyAndOrderFront:"), null_mut());
            }
        }
    }

    fn reset_hover_preview_popup_hwnd() {
        WINDOW_ROLES.unregister(SharedWindowRole::HoverPreview);
        if let Ok(mut guard) = HOVER_CARD_RECT_PHYS.lock() {
            *guard = None;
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
        let preferred = preferred_visual_origin.or_else(Self::own_window_visual_origin)?;
        let work = Self::monitor_work_area_at(preferred.0, preferred.1)
            .or_else(Self::own_window_monitor_work_area)
            .or_else(Self::cursor_monitor_work_area)?;
        Some(clamp_origin_in_work_area(
            work,
            phys_visual_width,
            phys_visual_height,
            preferred,
            phys_edge_margin,
        ))
    }

    fn resize_own_window_clamped(
        phys_visual_width: i32,
        phys_visual_height: i32,
        preferred_visual_origin: Option<(i32, i32)>,
        phys_edge_margin: i32,
    ) -> Option<(i32, i32)> {
        let origin = Self::predict_clamped_visual_origin(
            phys_visual_width,
            phys_visual_height,
            preferred_visual_origin,
            phys_edge_margin,
        )?;
        if Self::apply_own_window_visual_bounds(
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

    fn list_running_desktop_apps() -> Vec<String> {
        let _pool = AutoreleasePool::new();
        let mut names = BTreeSet::new();
        // SAFETY: Enumerates regular desktop applications from `[NSWorkspace sharedWorkspace].runningApplications`.
        unsafe {
            let ws = shared_workspace();
            let apps = msg_ptr0(ws, sel(c"runningApplications"));
            let count = msg_usize0(apps, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            let policy_sel = sel(c"activationPolicy");
            let name_sel = sel(c"localizedName");
            for i in 0..count {
                let app = msg_ptr1_usize(apps, obj_at, i);
                if app.is_null() {
                    continue;
                }
                // `NSApplicationActivationPolicyRegular == 0`
                if msg_isize0(app, policy_sel) == 0
                    && let Some(name) = nsstring_to_rust(msg_ptr0(app, name_sel))
                    && !name.eq_ignore_ascii_case("ClipboardX")
                {
                    names.insert(name);
                }
            }
        }
        names.into_iter().collect()
    }

    fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` takes no arguments and returns a C boolean
        // indicating whether the current process has macOS Accessibility trust.
        unsafe { AXIsProcessTrusted() }
    }

    fn trim_process_working_set() {}

    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle> {
        FileSingleInstanceLock::try_acquire_default().map(SingleInstanceHandle)
    }

    fn release_single_instance(handle: &mut Self::SingleInstanceHandle) {
        handle.0.release();
    }

    fn send_native_paste() -> Option<Result<(), PlatformError>> {
        if !Self::is_accessibility_trusted() {
            return Some(Err(PlatformError::Unsupported(
                "macOS Accessibility permission required for auto-paste".to_owned(),
            )));
        }
        Some(post_key_event(K_VK_ANSI_V, K_CG_EVENT_FLAG_MASK_COMMAND))
    }

    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        if !Self::is_accessibility_trusted() {
            return Some(Err(PlatformError::Unsupported(
                "macOS Accessibility permission required for synthetic key taps".to_owned(),
            )));
        }
        let code = match key {
            SimulatedKey::Tab => K_VK_TAB,
            SimulatedKey::Enter => K_VK_RETURN,
        };
        Some(post_key_event(code, 0))
    }
}
