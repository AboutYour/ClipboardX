//! Dynamic X11 / XRandR / XTest / glibc symbol loader, persistent `SharedX11Conn`,
//! atom cache, non-fatal error handler, and safe property/FFI helpers for Linux.
//!
//! Dynamically loads `libX11.so.6`, optional `libXrandr.so.2`, and optional `libXtst.so.6`
//! via `dlopen`/`dlsym` so pure Wayland sessions without X11 libraries degrade cleanly
//! without startup link failures.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use clipboardx_platform_shared::{
    ScreenRect, is_linux_confidential_target_name, x11_keymap_has_keycode,
};

pub(crate) const RTLD_LAZY: c_int = 1;
pub(crate) const RTLD_LOCAL: c_int = 0;

pub(crate) const CURRENT_TIME: c_ulong = 0;
pub(crate) const NONE: c_ulong = 0;
pub(crate) const ANY_PROPERTY_TYPE: c_ulong = 0;
pub(crate) const PROP_MODE_REPLACE: c_int = 0;
pub(crate) const GRAB_MODE_ASYNC: c_int = 1;

pub(crate) const XA_ATOM: c_ulong = 4;
pub(crate) const XA_CARDINAL: c_ulong = 6;
pub(crate) const XA_WINDOW: c_ulong = 33;

pub(crate) const REVERT_TO_POINTER_ROOT: c_int = 1;

pub(crate) const BUTTON_PRESS: c_int = 4;
pub(crate) const BUTTON_RELEASE: c_int = 5;
pub(crate) const MOTION_NOTIFY: c_int = 6;
pub(crate) const SELECTION_REQUEST: c_int = 30;
pub(crate) const SELECTION_NOTIFY: c_int = 31;
pub(crate) const CLIENT_MESSAGE: c_int = 33;

pub(crate) const BUTTON_PRESS_MASK: c_long = 1 << 2;
pub(crate) const BUTTON_RELEASE_MASK: c_long = 1 << 3;
pub(crate) const POINTER_MOTION_MASK: c_long = 1 << 6;
pub(crate) const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;
pub(crate) const SUBSTRUCTURE_REDIRECT_MASK: c_long = 1 << 20;

pub(crate) const BUTTON1_MASK: c_uint = 1 << 8;
pub(crate) const BUTTON2_MASK: c_uint = 1 << 9;
pub(crate) const BUTTON3_MASK: c_uint = 1 << 10;

pub(crate) const NET_WM_MOVERESIZE_MOVE: c_long = 8;

/// Non-fatal X11 protocol error handler preventing stale `BadWindow` races from aborting the process.
type XErrorHandler = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

unsafe extern "C" fn x11_ignore_error(_dpy: *mut c_void, _err: *mut c_void) -> c_int {
    0
}

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// ABI-independent conversion helpers for `c_ulong` across 64-bit LP64 Linux (`u64`) and
/// 32-bit `c_ulong` environments without triggering `clippy::unnecessary_cast`.
trait X11ULongExt: Copy {
    fn to_u64(self) -> u64;
    fn from_u64(v: u64) -> Self;
    fn to_usize(self) -> usize;
    fn from_usize(v: usize) -> Self;
}

impl X11ULongExt for u64 {
    fn to_u64(self) -> u64 {
        self
    }

    fn from_u64(v: u64) -> Self {
        v
    }

    fn to_usize(self) -> usize {
        self as usize
    }

    fn from_usize(v: usize) -> Self {
        v as u64
    }
}

impl X11ULongExt for u32 {
    fn to_u64(self) -> u64 {
        u64::from(self)
    }

    fn from_u64(v: u64) -> Self {
        v as u32
    }

    fn to_usize(self) -> usize {
        self as usize
    }

    fn from_usize(v: usize) -> Self {
        v as u32
    }
}

/// ABI-independent conversion helpers for `c_long` across 64-bit LP64 Linux (`i64`) and
/// 32-bit `c_long` environments without triggering `clippy::unnecessary_cast`.
trait X11LongExt: Copy {
    fn to_i64(self) -> i64;
    fn from_i64(v: i64) -> Self;
    fn from_cint(v: c_int) -> Self;
    fn from_u32(v: u32) -> Self;
}

impl X11LongExt for i64 {
    fn to_i64(self) -> i64 {
        self
    }

    fn from_i64(v: i64) -> Self {
        v
    }

    fn from_cint(v: c_int) -> Self {
        i64::from(v)
    }

    fn from_u32(v: u32) -> Self {
        i64::from(v)
    }
}

impl X11LongExt for i32 {
    fn to_i64(self) -> i64 {
        i64::from(self)
    }

    fn from_i64(v: i64) -> Self {
        v as i32
    }

    fn from_cint(v: c_int) -> Self {
        v
    }

    fn from_u32(v: u32) -> Self {
        v as i32
    }
}

pub(crate) fn ulong_to_u64(v: c_ulong) -> u64 {
    X11ULongExt::to_u64(v)
}

pub(crate) fn u64_to_ulong(v: u64) -> c_ulong {
    X11ULongExt::from_u64(v)
}

pub(crate) fn ulong_to_usize(v: c_ulong) -> usize {
    X11ULongExt::to_usize(v)
}

pub(crate) fn usize_to_ulong(v: usize) -> c_ulong {
    X11ULongExt::from_usize(v)
}

pub(crate) fn i64_to_clong(v: i64) -> c_long {
    X11LongExt::from_i64(v)
}

pub(crate) fn cint_to_clong(v: c_int) -> c_long {
    X11LongExt::from_cint(v)
}

pub(crate) fn u32_to_clong(v: u32) -> c_long {
    X11LongExt::from_u32(v)
}

pub(crate) fn ulong_to_clong(v: c_ulong) -> c_long {
    i64_to_clong(ulong_to_u64(v) as i64)
}

pub(crate) fn clong_to_ulong(v: c_long) -> c_ulong {
    u64_to_ulong(X11LongExt::to_i64(v) as u64)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XClientMessageData {
    pub(crate) l: [c_long; 5],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XClientMessageEvent {
    pub(crate) event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _window: c_ulong,
    pub(crate) message_type: c_ulong,
    pub(crate) _format: c_int,
    pub(crate) data: XClientMessageData,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XButtonEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _window: c_ulong,
    pub(crate) _root: c_ulong,
    pub(crate) _subwindow: c_ulong,
    pub(crate) time: c_ulong,
    pub(crate) _x: c_int,
    pub(crate) _y: c_int,
    pub(crate) _x_root: c_int,
    pub(crate) _y_root: c_int,
    pub(crate) _state: c_uint,
    pub(crate) button: c_uint,
    pub(crate) _same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XMotionEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _window: c_ulong,
    pub(crate) _root: c_ulong,
    pub(crate) _subwindow: c_ulong,
    pub(crate) time: c_ulong,
    pub(crate) _x: c_int,
    pub(crate) _y: c_int,
    pub(crate) x_root: c_int,
    pub(crate) y_root: c_int,
    pub(crate) _state: c_uint,
    pub(crate) _is_hint: c_char,
    pub(crate) _same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XSelectionRequestEvent {
    pub(crate) _event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _owner: c_ulong,
    pub(crate) requestor: c_ulong,
    pub(crate) selection: c_ulong,
    pub(crate) target: c_ulong,
    pub(crate) property: c_ulong,
    pub(crate) time: c_ulong,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct XSelectionEvent {
    pub(crate) event_type: c_int,
    pub(crate) _serial: c_ulong,
    pub(crate) _send_event: c_int,
    pub(crate) _display: *mut c_void,
    pub(crate) _requestor: c_ulong,
    pub(crate) _selection: c_ulong,
    pub(crate) _target: c_ulong,
    pub(crate) property: c_ulong,
    pub(crate) _time: c_ulong,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union XEvent {
    pub(crate) event_type: c_int,
    pub(crate) button: XButtonEvent,
    pub(crate) motion: XMotionEvent,
    pub(crate) client: XClientMessageEvent,
    pub(crate) sel_req: XSelectionRequestEvent,
    pub(crate) sel_notify: XSelectionEvent,
    pub(crate) _pad: [c_long; 24],
}

#[repr(C)]
pub(crate) struct XrrMonitorInfo {
    _name: c_ulong,
    _primary: c_int,
    _automatic: c_int,
    _noutput: c_int,
    pub(crate) x: c_int,
    pub(crate) y: c_int,
    pub(crate) width: c_int,
    pub(crate) height: c_int,
    _mwidth: c_int,
    _mheight: c_int,
    _outputs: *mut c_ulong,
}

/// Dynamically resolved symbol table for `libX11.so.6`, optional `libXrandr.so.2`,
/// and optional `libXtst.so.6`.
pub(crate) struct X11Api {
    pub(crate) open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    pub(crate) close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
    set_error_handler: unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>,
    pub(crate) default_root_window: unsafe extern "C" fn(*mut c_void) -> c_ulong,
    pub(crate) default_screen: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(crate) display_width: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub(crate) display_height: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub(crate) intern_atom: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong,
    pub(crate) get_atom_name: unsafe extern "C" fn(*mut c_void, c_ulong) -> *mut c_char,
    pub(crate) get_selection_owner: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_ulong,
    pub(crate) set_selection_owner:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int,
    pub(crate) get_window_property: unsafe extern "C" fn(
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
    pub(crate) change_property: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        *const c_uchar,
        c_int,
    ) -> c_int,
    pub(crate) query_pointer: unsafe extern "C" fn(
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
    pub(crate) query_keymap: unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int,
    pub(crate) keysym_to_keycode: unsafe extern "C" fn(*mut c_void, c_ulong) -> u8,
    pub(crate) get_geometry: unsafe extern "C" fn(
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
    pub(crate) translate_coordinates: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        *mut c_int,
        *mut c_int,
        *mut c_ulong,
    ) -> c_int,
    pub(crate) move_window: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int) -> c_int,
    pub(crate) move_resize_window:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_int, c_uint, c_uint) -> c_int,
    pub(crate) raise_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) map_raised: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) unmap_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) set_input_focus: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_ulong) -> c_int,
    pub(crate) get_input_focus:
        unsafe extern "C" fn(*mut c_void, *mut c_ulong, *mut c_int) -> c_int,
    pub(crate) send_event:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_long, *mut XEvent) -> c_int,
    pub(crate) create_simple_window: unsafe extern "C" fn(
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
    pub(crate) destroy_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) convert_selection:
        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong, c_ulong, c_ulong) -> c_int,
    pub(crate) grab_pointer: unsafe extern "C" fn(
        *mut c_void,
        c_ulong,
        c_int,
        c_uint,
        c_int,
        c_int,
        c_ulong,
        c_ulong,
        c_ulong,
    ) -> c_int,
    pub(crate) ungrab_pointer: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
    pub(crate) pending: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(crate) next_event: unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int,
    pub(crate) flush: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(crate) sync: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub(crate) free: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub(crate) xrr_get_monitors: Option<
        unsafe extern "C" fn(*mut c_void, c_ulong, c_int, *mut c_int) -> *mut XrrMonitorInfo,
    >,
    pub(crate) xrr_free_monitors: Option<unsafe extern "C" fn(*mut XrrMonitorInfo)>,
    pub(crate) xtest_query_extension: Option<
        unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, *mut c_int, *mut c_int) -> c_int,
    >,
    pub(crate) xtest_fake_key_event:
        Option<unsafe extern "C" fn(*mut c_void, c_uint, c_int, c_ulong) -> c_int>,
}

// SAFETY: Resolved dynamic library function pointers remain valid and immutable for process lifetime.
unsafe impl Send for X11Api {}
// SAFETY: Shared `Display*` access is exclusively serialized behind `SHARED_SESSION`'s `Mutex`.
unsafe impl Sync for X11Api {}

/// Persistent process-wide X11 connection with atom cache and lazy XTEST extension probe.
pub(crate) struct SharedX11Conn {
    api: &'static X11Api,
    dpy: *mut c_void,
    atoms: HashMap<&'static str, c_ulong>,
    xtest_supported: Option<bool>,
}

// SAFETY: Exclusively owned inside `SHARED_SESSION: Mutex<Option<SharedX11Conn>>`,
// guaranteeing single-threaded Xlib access on `dpy`.
unsafe impl Send for SharedX11Conn {}

impl Drop for SharedX11Conn {
    fn drop(&mut self) {
        if !self.dpy.is_null() {
            // SAFETY: Closes the X11 Display opened in `with_x11`.
            unsafe {
                let _ = (self.api.close_display)(self.dpy);
            }
            self.dpy = null_mut();
        }
    }
}

static X11_API: OnceLock<Option<X11Api>> = OnceLock::new();
static SHARED_SESSION: Mutex<Option<SharedX11Conn>> = Mutex::new(None);

/// Returns `true` when `DISPLAY` is non-empty in the current process environment.
pub(crate) fn has_display_env() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

/// Loads (once) and returns the dynamically resolved X11 / XRandR / XTest function table.
pub(crate) fn x11() -> Option<&'static X11Api> {
    if !has_display_env() {
        return None;
    }
    X11_API
        .get_or_init(|| {
            // SAFETY: Dynamically resolves standard libX11, optional libXrandr, and optional libXtst
            // symbols once, then installs a non-fatal error handler so `BadWindow` races never abort.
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

                let xtst = dlopen(c"libXtst.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                let (xtest_query_extension, xtest_fake_key_event) = if !xtst.is_null() {
                    let q = dlsym(xtst, c"XTestQueryExtension".as_ptr());
                    let fk = dlsym(xtst, c"XTestFakeKeyEvent".as_ptr());
                    if !q.is_null() && !fk.is_null() {
                        (
                            Some(std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn(
                                    *mut c_void,
                                    *mut c_int,
                                    *mut c_int,
                                    *mut c_int,
                                    *mut c_int,
                                ) -> c_int,
                            >(q)),
                            Some(std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn(*mut c_void, c_uint, c_int, c_ulong) -> c_int,
                            >(fk)),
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
                    set_selection_owner: sym!(
                        c"XSetSelectionOwner",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int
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
                    change_property: sym!(
                        c"XChangeProperty",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                            c_int,
                            c_int,
                            *const c_uchar,
                            c_int,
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
                    grab_pointer: sym!(
                        c"XGrabPointer",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_uint,
                            c_int,
                            c_int,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                        ) -> c_int
                    ),
                    ungrab_pointer: sym!(
                        c"XUngrabPointer",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    pending: sym!(c"XPending", unsafe extern "C" fn(*mut c_void) -> c_int),
                    next_event: sym!(
                        c"XNextEvent",
                        unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int
                    ),
                    flush: sym!(c"XFlush", unsafe extern "C" fn(*mut c_void) -> c_int),
                    sync: sym!(c"XSync", unsafe extern "C" fn(*mut c_void, c_int) -> c_int),
                    free: sym!(c"XFree", unsafe extern "C" fn(*mut c_void) -> c_int),
                    xrr_get_monitors,
                    xrr_free_monitors,
                    xtest_query_extension,
                    xtest_fake_key_event,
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

/// Runs `f` against the persistent process-wide X11 connection, opening it lazily on first use.
pub(crate) fn with_x11<R>(f: impl FnOnce(&mut SharedX11Conn) -> R) -> Option<R> {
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
            atoms: HashMap::with_capacity(24),
            xtest_supported: None,
        });
    }
    guard.as_mut().map(f)
}

/// Reads a single 32-bit (`c_long`) X11 property on an arbitrary `Display*` via `read_unaligned`.
pub(crate) unsafe fn read_single_long_prop_raw(
    api: &X11Api,
    dpy: *mut c_void,
    win: c_ulong,
    prop: c_ulong,
    req_type: c_ulong,
) -> Option<c_long> {
    let mut actual_type: c_ulong = 0;
    let mut actual_format: c_int = 0;
    let mut nitems: c_ulong = 0;
    let mut bytes_after: c_ulong = 0;
    let mut data: *mut c_uchar = null_mut();
    // SAFETY: Queries 1-item format-32 property on `win` and immediately frees the Xlib buffer.
    let status = unsafe {
        (api.get_window_property)(
            dpy,
            win,
            prop,
            0,
            1,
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
        return None;
    }
    let val = if nitems >= 1 && actual_format == 32 {
        // SAFETY: `actual_format == 32` stores 1 `c_long`; `read_unaligned` avoids alignment UB.
        Some(unsafe { std::ptr::read_unaligned(data.cast::<c_long>()) })
    } else {
        None
    };
    // SAFETY: `data` was allocated by `XGetWindowProperty`.
    unsafe {
        let _ = (api.free)(data.cast());
    }
    val
}

impl SharedX11Conn {
    pub(crate) fn root(&self) -> c_ulong {
        // SAFETY: `self.dpy` is a valid open X11 Display.
        unsafe { (self.api.default_root_window)(self.dpy) }
    }

    pub(crate) fn atom(&mut self, name: &'static str) -> c_ulong {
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

    pub(crate) fn read_u64_prop(&self, win: c_ulong, prop: c_ulong, req_type: c_ulong) -> Vec<u64> {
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
            let count = ulong_to_usize(nitems);
            out.reserve(count);
            let step = std::mem::size_of::<c_ulong>();
            for i in 0..count {
                // SAFETY: Xlib stores format-32 properties as `count` packed `c_ulong` values;
                // `read_unaligned` avoids alignment UB regardless of allocator guarantees.
                let val = unsafe { std::ptr::read_unaligned(data.add(i * step).cast::<c_ulong>()) };
                out.push(ulong_to_u64(val));
            }
        }
        // SAFETY: Frees Xlib-allocated property buffer.
        unsafe {
            let _ = (self.api.free)(data.cast());
        }
        out
    }

    pub(crate) fn read_bytes_prop(&self, win: c_ulong, prop: c_ulong) -> Vec<u8> {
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
            unsafe { std::slice::from_raw_parts(data, ulong_to_usize(nitems)) }.to_vec()
        } else {
            Vec::new()
        };
        // SAFETY: Frees Xlib-allocated property buffer.
        unsafe {
            let _ = (self.api.free)(data.cast());
        }
        out
    }

    pub(crate) fn active_window(&mut self) -> Option<c_ulong> {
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

    pub(crate) fn window_pid(&mut self, win: c_ulong) -> Option<u32> {
        let atom = self.atom("_NET_WM_PID");
        self.read_u64_prop(win, atom, XA_CARDINAL)
            .first()
            .and_then(|&v| u32::try_from(v).ok())
            .filter(|&pid| pid > 0)
    }

    pub(crate) fn read_window_title(&mut self, win: c_ulong) -> Option<String> {
        let net_wm_name = self.atom("_NET_WM_NAME");
        let bytes = self.read_bytes_prop(win, net_wm_name);
        if !bytes.is_empty() {
            let text = String::from_utf8_lossy(&bytes);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        let wm_name = self.atom("WM_NAME");
        let fallback = self.read_bytes_prop(win, wm_name);
        if !fallback.is_empty() {
            let text = String::from_utf8_lossy(&fallback);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        None
    }

    pub(crate) fn window_has_net_wm_state(
        &mut self,
        win: c_ulong,
        state_name: &'static str,
    ) -> bool {
        let wm_state = self.atom("_NET_WM_STATE");
        let target_atom = self.atom(state_name);
        if wm_state == NONE || target_atom == NONE {
            return false;
        }
        let target_u64 = ulong_to_u64(target_atom);
        self.read_u64_prop(win, wm_state, XA_ATOM)
            .into_iter()
            .any(|atom| atom == target_u64)
    }

    pub(crate) fn window_rect(&self, win: c_ulong) -> Option<ScreenRect> {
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
        // SAFETY: `self.dpy` and `win` are valid; translates window origin to root space.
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

    pub(crate) fn send_root_client_msg(
        &self,
        target_win: c_ulong,
        msg_type: c_ulong,
        data: [c_long; 5],
    ) {
        let mut ev = XEvent {
            client: XClientMessageEvent {
                event_type: CLIENT_MESSAGE,
                _serial: 0,
                _send_event: 1,
                _display: self.dpy,
                _window: target_win,
                message_type: msg_type,
                _format: 32,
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

    pub(crate) fn query_pointer_root(&self) -> Option<(i32, i32, c_uint)> {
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

    pub(crate) fn read_keymap(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        // SAFETY: `XQueryKeymap` writes 32 raw key-bitmask bytes into `out`.
        unsafe {
            let _ = (self.api.query_keymap)(self.dpy, out.as_mut_ptr().cast::<c_char>());
        }
        out
    }

    pub(crate) fn keysym_to_keycode(&self, keysym: c_ulong) -> u8 {
        // SAFETY: `self.dpy` is valid; translates X11 KeySym to hardware keycode (`0` if unmapped).
        unsafe { (self.api.keysym_to_keycode)(self.dpy, keysym) }
    }

    pub(crate) fn keymap_is_any_sym_down(&self, keymap: &[u8; 32], syms: &[u64]) -> bool {
        syms.iter().any(|&sym| {
            let kc = self.keysym_to_keycode(u64_to_ulong(sym));
            x11_keymap_has_keycode(keymap, kc)
        })
    }

    pub(crate) fn set_window_above(&mut self, win: c_ulong, above: bool) {
        let wm_state = self.atom("_NET_WM_STATE");
        let state_above = self.atom("_NET_WM_STATE_ABOVE");
        let action: c_long = if above { 1 } else { 0 };
        self.send_root_client_msg(
            win,
            wm_state,
            [action, ulong_to_clong(state_above), 0, 1, 0],
        );
    }

    pub(crate) fn set_window_skip_taskbar_and_pager(&mut self, win: c_ulong) {
        let wm_state = self.atom("_NET_WM_STATE");
        let skip_taskbar = self.atom("_NET_WM_STATE_SKIP_TASKBAR");
        let skip_pager = self.atom("_NET_WM_STATE_SKIP_PAGER");
        self.send_root_client_msg(
            win,
            wm_state,
            [
                1,
                ulong_to_clong(skip_taskbar),
                ulong_to_clong(skip_pager),
                1,
                0,
            ],
        );
    }

    pub(crate) fn activate_window(&mut self, win: c_ulong) {
        let active_atom = self.atom("_NET_ACTIVE_WINDOW");
        self.send_root_client_msg(win, active_atom, [1, ulong_to_clong(CURRENT_TIME), 0, 0, 0]);
        // SAFETY: Maps/raises `win` and requests input focus on the active X11 connection.
        unsafe {
            let _ = (self.api.map_raised)(self.dpy, win);
            let _ = (self.api.raise_window)(self.dpy, win);
            let _ = (self.api.set_input_focus)(self.dpy, win, REVERT_TO_POINTER_ROOT, CURRENT_TIME);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn move_window(&self, win: c_ulong, x: i32, y: i32) {
        // SAFETY: Translates `win` without altering its size or focus.
        unsafe {
            let _ = (self.api.move_window)(self.dpy, win, x, y);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn move_resize_window(&self, win: c_ulong, x: i32, y: i32, w: i32, h: i32) {
        // SAFETY: Updates window position and size on the valid X11 Display.
        unsafe {
            let _ = (self.api.move_resize_window)(
                self.dpy,
                win,
                x,
                y,
                w.max(24) as c_uint,
                h.max(24) as c_uint,
            );
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn map_raised(&self, win: c_ulong) {
        // SAFETY: Maps and raises `win` on the valid X11 Display.
        unsafe {
            let _ = (self.api.map_raised)(self.dpy, win);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn unmap_window(&self, win: c_ulong) {
        // SAFETY: Unmaps `win` while preserving its underlying X11/GPU surface.
        unsafe {
            let _ = (self.api.unmap_window)(self.dpy, win);
            let _ = (self.api.flush)(self.dpy);
        }
    }

    pub(crate) fn query_xrandr_monitors(&self) -> Option<Vec<ScreenRect>> {
        let (get_mons, free_mons) = (self.api.xrr_get_monitors?, self.api.xrr_free_monitors?);
        let mut nmon: c_int = 0;
        // SAFETY: Enumerates active XRandR monitors and frees the returned array immediately.
        let ptr = unsafe { get_mons(self.dpy, self.root(), 1, &mut nmon) };
        if ptr.is_null() || nmon <= 0 {
            if !ptr.is_null() {
                // SAFETY: Frees non-null buffer returned by `XRRGetMonitors`.
                unsafe {
                    free_mons(ptr);
                }
            }
            return None;
        }
        // SAFETY: `ptr` is non-null and holds `nmon` initialized `XrrMonitorInfo` structs.
        let slice = unsafe { std::slice::from_raw_parts(ptr, nmon as usize) };
        let mut rects = Vec::with_capacity(slice.len());
        for mon in slice {
            if mon.width > 0 && mon.height > 0 {
                rects.push((
                    mon.x,
                    mon.y,
                    mon.x.saturating_add(mon.width),
                    mon.y.saturating_add(mon.height),
                ));
            }
        }
        // SAFETY: Balances `XRRGetMonitors` with `XRRFreeMonitors`.
        unsafe {
            free_mons(ptr);
        }
        if rects.is_empty() { None } else { Some(rects) }
    }

    pub(crate) fn default_screen_dimensions(&self) -> Option<(i32, i32)> {
        // SAFETY: Queries default X11 screen pixel dimensions.
        let (w, h) = unsafe {
            let scr = (self.api.default_screen)(self.dpy);
            (
                (self.api.display_width)(self.dpy, scr),
                (self.api.display_height)(self.dpy, scr),
            )
        };
        if w > 0 && h > 0 { Some((w, h)) } else { None }
    }

    pub(crate) fn selection_owner(&self, selection_atom: c_ulong) -> c_ulong {
        // SAFETY: Read-only `XGetSelectionOwner` query.
        unsafe { (self.api.get_selection_owner)(self.dpy, selection_atom) }
    }

    /// Probes and caches whether both `libXtst.so.6` and the server-side XTEST extension are available.
    pub(crate) fn xtest_supported(&mut self) -> bool {
        if let Some(cached) = self.xtest_supported {
            return cached;
        }
        let supported = match (
            self.api.xtest_query_extension,
            self.api.xtest_fake_key_event,
        ) {
            (Some(query_ext), Some(_)) => {
                let mut event_base: c_int = 0;
                let mut error_base: c_int = 0;
                let mut major: c_int = 0;
                let mut minor: c_int = 0;
                // SAFETY: `self.dpy` is valid; out pointers are stack-allocated `c_int`s.
                let ok = unsafe {
                    query_ext(
                        self.dpy,
                        &mut event_base,
                        &mut error_base,
                        &mut major,
                        &mut minor,
                    )
                };
                ok != 0
            }
            _ => false,
        };
        self.xtest_supported = Some(supported);
        supported
    }

    /// Dispatches a single synthetic hardware key press/release via `XTestFakeKeyEvent`.
    pub(crate) fn xtest_fake_key(&self, keycode: u8, is_press: bool) -> bool {
        let Some(fake_key) = self.api.xtest_fake_key_event else {
            return false;
        };
        if keycode == 0 {
            return false;
        }
        let press_flag: c_int = if is_press { 1 } else { 0 };
        // SAFETY: `self.dpy` is valid and `keycode` is a validated non-zero X11 keycode.
        let status = unsafe { fake_key(self.dpy, c_uint::from(keycode), press_flag, CURRENT_TIME) };
        status != 0
    }

    /// Flushes the X11 request queue and waits until the X server has processed all pending events.
    pub(crate) fn sync(&self) {
        // SAFETY: `self.dpy` is a valid open X11 Display.
        unsafe {
            let _ = (self.api.sync)(self.dpy, 0);
        }
    }
}

/// Checks whether an active X11 connection with working `libXtst` / XTEST extension is available.
pub(crate) fn probe_xtest_available() -> bool {
    with_x11(|conn| conn.xtest_supported()).unwrap_or(false)
}

/// Probes X11 `CLIPBOARD` `TARGETS` for password-manager confidentiality markers.
///
/// First checks `XGetSelectionOwner(CLIPBOARD)` on the shared connection to skip when
/// clipboard is empty or owned by ClipboardX itself, then uses an isolated transient Display
/// for the `SelectionNotify` round-trip (60ms ceiling) so selection events never interfere
/// with the shared query connection.
pub(crate) fn probe_clipboard_confidential_targets() -> bool {
    let external_owner = with_x11(|conn| {
        let clipboard_atom = conn.atom("CLIPBOARD");
        let owner = conn.selection_owner(clipboard_atom);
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
    // and destroys the probe window + closes the Display before returning.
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
                            for i in 0..ulong_to_usize(nitems) {
                                let atom_id =
                                    std::ptr::read_unaligned(data.add(i * step).cast::<c_ulong>());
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

/// Asks glibc `malloc_trim(0)` (when present) to return free heap pages back to the OS.
pub(crate) fn trim_glibc_heap() {
    static MALLOC_TRIM: OnceLock<Option<unsafe extern "C" fn(usize) -> c_int>> = OnceLock::new();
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

/// Attempts a kernel-atomic directory swap via Linux `renameat2(AT_FDCWD, a, AT_FDCWD, b, RENAME_EXCHANGE)`.
///
/// Returns `Ok(true)` if swapped atomically by the kernel, `Ok(false)` if `renameat2` is unavailable
/// or unsupported on the target filesystem so the caller should fall back to rollback-guarded rename,
/// or `Err(io::Error)` on hard I/O errors.
pub(crate) fn try_renameat2_exchange(a: &Path, b: &Path) -> io::Result<bool> {
    const AT_FDCWD: c_int = -100;
    const RENAME_EXCHANGE: c_uint = 2;

    type RenameAt2Fn =
        unsafe extern "C" fn(c_int, *const c_char, c_int, *const c_char, c_uint) -> c_int;
    static RENAMEAT2: OnceLock<Option<RenameAt2Fn>> = OnceLock::new();

    let Some(renameat2_fn) = *RENAMEAT2.get_or_init(|| {
        // SAFETY: Looks up optional glibc 2.28+ `renameat2` from `RTLD_DEFAULT`.
        unsafe {
            let sym = dlsym(null_mut(), c"renameat2".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, RenameAt2Fn>(sym))
            }
        }
    }) else {
        return Ok(false);
    };

    let Ok(a_cstr) = path_to_cstring(a) else {
        return Ok(false);
    };
    let Ok(b_cstr) = path_to_cstring(b) else {
        return Ok(false);
    };

    // SAFETY: Both `a_cstr` and `b_cstr` are valid NUL-terminated path strings.
    let rc = unsafe {
        renameat2_fn(
            AT_FDCWD,
            a_cstr.as_ptr(),
            AT_FDCWD,
            b_cstr.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        return Ok(true);
    }

    let err = io::Error::last_os_error();
    match err.kind() {
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput => Ok(false),
        _ => {
            // Also fall back gracefully when kernel/filesystem returns ENOSYS (38),
            // EINVAL (22), or EOPNOTSUPP (95) on Linux.
            if matches!(err.raw_os_error(), Some(22 | 38 | 95)) {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }
}

fn path_to_cstring(path: &Path) -> Result<CString, io::Error> {
    CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))
}
