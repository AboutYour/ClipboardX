//! macOS external foreground window tracking, focus restoration, exact PID verification,
//! running desktop application enumeration, and Accessibility caret location (`FocusBackend`).

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::ptr::null_mut;

use clipboardx_model::{ForegroundWindowToken, PlatformError};
use clipboardx_platform_shared::{ActiveWindowInfo, FocusBackend, InputBackend, ScreenRect};

use crate::MacOsBackend;
use crate::display::top_left_pts_rect_to_phys;
use crate::objc_bridge::{
    AXUIElementCopyAttributeValue, AXUIElementCopyParameterizedAttributeValue,
    AXUIElementCreateSystemWide, AXValueGetValue, AutoreleasePool, CfGuard, CgRect,
    K_AX_VALUE_TYPE_CGRECT, NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS,
    NS_APPLICATION_ACTIVATION_POLICY_REGULAR, cf_str, cls, msg_bool1_usize, msg_i32_0, msg_isize0,
    msg_ptr0, msg_ptr1_i32, msg_ptr1_usize, msg_usize0, nsstring_to_rust, sel, shared_workspace,
};

fn frontmost_application_pid() -> Option<i32> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Queries `[NSWorkspace sharedWorkspace].frontmostApplication.processIdentifier`.
    let pid = unsafe {
        let ws = shared_workspace();
        let app = msg_ptr0(ws, sel(c"frontmostApplication"));
        if app.is_null() {
            return None;
        }
        msg_i32_0(app, sel(c"processIdentifier"))
    };
    if pid > 0 { Some(pid) } else { None }
}

impl FocusBackend for MacOsBackend {
    fn query_active_window_info() -> ActiveWindowInfo {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `frontmostApplication` metadata from `NSWorkspace`.
        unsafe {
            let ws = shared_workspace();
            let app = msg_ptr0(ws, sel(c"frontmostApplication"));
            if app.is_null() {
                return ActiveWindowInfo::default();
            }
            let app_name = nsstring_to_rust(msg_ptr0(app, sel(c"localizedName")));
            let app_id = nsstring_to_rust(msg_ptr0(app, sel(c"bundleIdentifier")));
            ActiveWindowInfo { app_name, app_id }
        }
    }

    fn capture_foreground_window() -> Option<ForegroundWindowToken> {
        let self_pid = std::process::id() as i32;
        let pid = frontmost_application_pid()?;
        if pid == self_pid {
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
        // SAFETY: Activates the target application by PID via `NSRunningApplication`.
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

    fn is_foreground_window(token: ForegroundWindowToken) -> bool {
        let Ok(target_pid) = i32::try_from(token.0) else {
            return false;
        };
        if target_pid <= 0 {
            return false;
        }
        frontmost_application_pid() == Some(target_pid)
    }

    fn is_foreground_target_elevated(_token: ForegroundWindowToken) -> bool {
        false
    }

    fn is_own_process_foreground() -> bool {
        let self_pid = std::process::id() as i32;
        frontmost_application_pid() == Some(self_pid)
    }

    fn list_running_desktop_apps() -> Vec<String> {
        let _pool = AutoreleasePool::new();
        let mut names = BTreeSet::new();
        // SAFETY: Enumerates regular desktop applications from
        // `[NSWorkspace sharedWorkspace].runningApplications`.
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
                if msg_isize0(app, policy_sel) == NS_APPLICATION_ACTIVATION_POLICY_REGULAR
                    && let Some(name) = nsstring_to_rust(msg_ptr0(app, name_sel))
                    && !name.eq_ignore_ascii_case("ClipboardX")
                {
                    names.insert(name);
                }
            }
        }
        names.into_iter().collect()
    }

    fn foreground_caret_screen_rect() -> Option<ScreenRect> {
        if !Self::is_accessibility_trusted() {
            return None;
        }
        let attr_focused = cf_str("AXFocusedUIElement")?;
        let attr_range = cf_str("AXSelectedTextRange")?;
        let attr_bounds = cf_str("AXBoundsForRange")?;

        // SAFETY: Queries the system-wide focused AX element's caret bounds; every returned
        // CoreFoundation object is owned and released via `CfGuard`.
        let rect = unsafe {
            let sys = AXUIElementCreateSystemWide();
            let sys_guard = CfGuard::from_owned(sys.cast())?;

            let mut focused: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                sys_guard.as_ptr().cast_mut(),
                attr_focused.as_ptr(),
                &mut focused,
            ) != 0
            {
                return None;
            }
            let focused_guard = CfGuard::from_owned(focused.cast())?;

            let mut range_val: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                focused_guard.as_ptr().cast_mut(),
                attr_range.as_ptr(),
                &mut range_val,
            ) != 0
            {
                return None;
            }
            let range_guard = CfGuard::from_owned(range_val.cast())?;

            let mut bounds_val: *mut c_void = null_mut();
            if AXUIElementCopyParameterizedAttributeValue(
                focused_guard.as_ptr().cast_mut(),
                attr_bounds.as_ptr(),
                range_guard.as_ptr(),
                &mut bounds_val,
            ) != 0
            {
                return None;
            }
            let bounds_guard = CfGuard::from_owned(bounds_val.cast())?;

            let mut rect = CgRect::default();
            if !AXValueGetValue(
                bounds_guard.as_ptr(),
                K_AX_VALUE_TYPE_CGRECT,
                (&mut rect as *mut CgRect).cast(),
            ) {
                return None;
            }
            rect
        };

        if rect.size.height <= 0.0 || rect.size.height > 400.0 || rect.size.width > 200.0 {
            return None;
        }
        Some(top_left_pts_rect_to_phys(
            rect.origin.x,
            rect.origin.y,
            rect.size.width.max(1.0),
            rect.size.height,
        ))
    }
}
