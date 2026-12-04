//! macOS external foreground window tracking, focus restoration, exact PID verification,
//! running desktop application enumeration, and Accessibility caret location (`FocusBackend`).

use std::collections::BTreeSet;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;

use clipboardx_model::{ForegroundWindowToken, PlatformError};
use clipboardx_platform_shared::{
    ActiveWindowInfo, FocusBackend, InputBackend, ScreenRect, rect_covers_display,
};

use crate::MacOsBackend;
use crate::display::{snapshot_display_space, top_left_pts_rect_to_phys};
use crate::objc_bridge::{
    AXUIElementCopyAttributeValue, AXUIElementCopyParameterizedAttributeValue,
    AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXValueGetValue, AutoreleasePool,
    CFBooleanGetTypeID, CFBooleanGetValue, CFGetTypeID, CFStringGetCString, CFStringGetLength,
    CFStringGetTypeID, CfGuard, CgPoint, CgRect, CgSize, K_AX_VALUE_TYPE_CGPOINT,
    K_AX_VALUE_TYPE_CGRECT, K_AX_VALUE_TYPE_CGSIZE, K_CF_STRING_ENCODING_UTF8,
    NS_APPLICATION_ACTIVATE_IGNORING_OTHER_APPS, NS_APPLICATION_ACTIVATION_POLICY_REGULAR, cf_str,
    cls, msg_bool1_usize, msg_i32_0, msg_isize0, msg_ptr0, msg_ptr1_i32, msg_ptr1_usize,
    msg_usize0, nsstring_to_rust, sel, shared_workspace,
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

fn copy_focused_ax_window(pid: i32) -> Option<CfGuard> {
    if pid <= 0 || !MacOsBackend::is_accessibility_trusted() {
        return None;
    }
    let attr_focused_window = cf_str("AXFocusedWindow")?;
    // SAFETY: Creates an owned `AXUIElementRef` for `pid`, queries `AXFocusedWindow`, and wraps
    // both CoreFoundation references in `CfGuard` for deterministic `CFRelease`.
    unsafe {
        let app_ax = AXUIElementCreateApplication(pid);
        let app_guard = CfGuard::from_owned(app_ax.cast())?;
        let mut win_raw: *mut c_void = null_mut();
        if AXUIElementCopyAttributeValue(
            app_guard.as_ptr().cast_mut(),
            attr_focused_window.as_ptr(),
            &mut win_raw,
        ) != 0
        {
            return None;
        }
        CfGuard::from_owned(win_raw.cast())
    }
}

fn cfstring_to_rust(cf: *const c_void) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies `cf` has `CFString` type ID before reading UTF-8 bytes into a fixed stack buffer.
    unsafe {
        if CFGetTypeID(cf) != CFStringGetTypeID() {
            return None;
        }
        if CFStringGetLength(cf) <= 0 {
            return None;
        }
        const BUF_LEN: usize = 1024;
        let mut buf = [0u8; BUF_LEN];
        if !CFStringGetCString(
            cf,
            buf.as_mut_ptr().cast::<c_char>(),
            BUF_LEN as isize,
            K_CF_STRING_ENCODING_UTF8,
        ) {
            return None;
        }
        let s = CStr::from_ptr(buf.as_ptr().cast::<c_char>())
            .to_string_lossy()
            .trim()
            .to_owned();
        if s.is_empty() { None } else { Some(s) }
    }
}

fn query_focused_window_title(pid: i32) -> Option<String> {
    let win_guard = copy_focused_ax_window(pid)?;
    let attr_title = cf_str("AXTitle")?;
    // SAFETY: Queries owned `AXTitle` on `win_guard` and immediately releases it via `CfGuard`.
    unsafe {
        let mut title_raw: *mut c_void = null_mut();
        if AXUIElementCopyAttributeValue(
            win_guard.as_ptr().cast_mut(),
            attr_title.as_ptr(),
            &mut title_raw,
        ) != 0
        {
            return None;
        }
        let title_guard = CfGuard::from_owned(title_raw.cast())?;
        cfstring_to_rust(title_guard.as_ptr())
    }
}

fn query_focused_window_fullscreen(pid: i32) -> bool {
    let Some(win_guard) = copy_focused_ax_window(pid) else {
        return false;
    };
    if let Some(attr_fs) = cf_str("AXFullScreen") {
        // SAFETY: Queries optional `AXFullScreen` boolean attribute on the focused window.
        let is_fs = unsafe {
            let mut fs_raw: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(
                win_guard.as_ptr().cast_mut(),
                attr_fs.as_ptr(),
                &mut fs_raw,
            ) == 0
                && let Some(fs_guard) = CfGuard::from_owned(fs_raw.cast())
                && CFGetTypeID(fs_guard.as_ptr()) == CFBooleanGetTypeID()
            {
                CFBooleanGetValue(fs_guard.as_ptr())
            } else {
                false
            }
        };
        if is_fs {
            return true;
        }
    }

    let (Some(attr_pos), Some(attr_size)) = (cf_str("AXPosition"), cf_str("AXSize")) else {
        return false;
    };
    // SAFETY: Reads `AXPosition` (`CGPoint`) and `AXSize` (`CGSize`) of `win_guard` into stack structs.
    let rect_pts = unsafe {
        let mut pos_raw: *mut c_void = null_mut();
        let mut size_raw: *mut c_void = null_mut();
        if AXUIElementCopyAttributeValue(
            win_guard.as_ptr().cast_mut(),
            attr_pos.as_ptr(),
            &mut pos_raw,
        ) != 0
            || AXUIElementCopyAttributeValue(
                win_guard.as_ptr().cast_mut(),
                attr_size.as_ptr(),
                &mut size_raw,
            ) != 0
        {
            return false;
        }
        let (Some(pos_guard), Some(size_guard)) = (
            CfGuard::from_owned(pos_raw.cast()),
            CfGuard::from_owned(size_raw.cast()),
        ) else {
            return false;
        };
        let mut pos = CgPoint::default();
        let mut size = CgSize::default();
        if !AXValueGetValue(
            pos_guard.as_ptr(),
            K_AX_VALUE_TYPE_CGPOINT,
            (&mut pos as *mut CgPoint).cast(),
        ) || !AXValueGetValue(
            size_guard.as_ptr(),
            K_AX_VALUE_TYPE_CGSIZE,
            (&mut size as *mut CgSize).cast(),
        ) {
            return false;
        }
        let left = pos.x.round() as i32;
        let top = pos.y.round() as i32;
        let right = (pos.x + size.width).round() as i32;
        let bottom = (pos.y + size.height).round() as i32;
        (left, top, right, bottom)
    };

    let (_, space) = snapshot_display_space();
    space
        .all_frames_pts()
        .into_iter()
        .any(|frame| rect_covers_display(rect_pts, frame, 2))
}

impl FocusBackend for MacOsBackend {
    fn query_active_window_info() -> ActiveWindowInfo {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `frontmostApplication` metadata from `NSWorkspace`.
        let (app_name, app_id, pid) = unsafe {
            let ws = shared_workspace();
            let app = msg_ptr0(ws, sel(c"frontmostApplication"));
            if app.is_null() {
                return ActiveWindowInfo::default();
            }
            let app_name = nsstring_to_rust(msg_ptr0(app, sel(c"localizedName")));
            let app_id = nsstring_to_rust(msg_ptr0(app, sel(c"bundleIdentifier")));
            let pid = msg_i32_0(app, sel(c"processIdentifier"));
            (app_name, app_id, pid)
        };
        let window_title = query_focused_window_title(pid);
        ActiveWindowInfo {
            app_name,
            app_id,
            window_title,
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

    fn is_fullscreen_app_active() -> bool {
        let self_pid = std::process::id() as i32;
        let Some(pid) = frontmost_application_pid() else {
            return false;
        };
        if pid == self_pid {
            return false;
        }
        query_focused_window_fullscreen(pid)
    }
}
