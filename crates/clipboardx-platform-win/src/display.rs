//! Windows multi-monitor HiDPI display work-area and global pointer geometry queries.

#![allow(unsafe_code)]

use clipboardx_platform_shared::{DisplayBackend, ScreenPoint, ScreenRect};
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::BOOL;

use crate::WindowsBackend;
use crate::window::resolve_own_hwnd;

impl DisplayBackend for WindowsBackend {
    fn cursor_screen_pos() -> Option<ScreenPoint> {
        cursor_screen_pos()
    }

    fn cursor_screen_y() -> Option<i32> {
        cursor_screen_y()
    }

    fn own_window_monitor_work_area() -> Option<ScreenRect> {
        own_window_monitor_work_area()
    }

    fn cursor_monitor_work_area() -> Option<ScreenRect> {
        cursor_monitor_work_area()
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        monitor_work_area_at(phys_x, phys_y)
    }

    fn all_monitor_work_areas() -> Vec<ScreenRect> {
        all_monitor_work_areas()
    }
}

pub(crate) fn cursor_screen_y() -> Option<i32> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes physical screen coordinates into a stack `POINT`.
    if unsafe { GetCursorPos(&mut pt).is_ok() } {
        Some(pt.y)
    } else {
        None
    }
}

pub(crate) fn cursor_screen_pos() -> Option<ScreenPoint> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes physical screen cursor coordinates into a stack `POINT`.
    if unsafe { GetCursorPos(&mut pt).is_ok() } {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

pub(crate) fn own_window_monitor_work_area() -> Option<ScreenRect> {
    let hwnd = resolve_own_hwnd()?;
    // SAFETY: Read-only Win32 monitor query for the validated live `hwnd`.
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

pub(crate) fn cursor_monitor_work_area() -> Option<ScreenRect> {
    let (cx, cy) = cursor_screen_pos()?;
    monitor_work_area_at(cx, cy)
}

pub(crate) fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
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

pub(crate) fn all_monitor_work_areas() -> Vec<ScreenRect> {
    unsafe extern "system" fn enum_monitors_cb(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` points to the stack-pinned `Vec` for the duration of `EnumDisplayMonitors`.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<ScreenRect>) };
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

    let mut areas: Vec<ScreenRect> = Vec::new();
    // SAFETY: `enum_monitors_cb` runs synchronously while `areas` stays pinned on stack.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_cb),
            LPARAM(&mut areas as *mut Vec<ScreenRect> as isize),
        )
    };
    areas
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
