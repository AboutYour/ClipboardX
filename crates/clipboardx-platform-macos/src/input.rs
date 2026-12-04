//! macOS CoreGraphics physical keyboard/mouse polling, Accessibility trust checks, and
//! thread-safe native key-event injection (`InputBackend`).
//!
//! Uses `CGEventCreateKeyboardEvent` + `CGEventPost` and `CGEventSource*State` directly with
//! zero `enigo` dependency.

use std::ptr::null;

use clipboardx_model::{PlatformError, SimulatedKey};
use clipboardx_platform_shared::keymap::{MACOS_VK_ANSI_V, MACOS_VK_RETURN, MACOS_VK_TAB};
use clipboardx_platform_shared::{InputBackend, macos_virtual_keycode, parse_hotkey_spec};

use crate::MacOsBackend;
use crate::objc_bridge::{
    AXIsProcessTrusted, CGEventCreateKeyboardEvent, CGEventPost, CGEventSetFlags,
    CGEventSourceButtonState, CGEventSourceFlagsState, CGEventSourceKeyState, CfGuard,
    K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
    K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, K_CG_HID_EVENT_TAP,
};

fn post_key_event(keycode: u16, flags: u64) -> Result<(), PlatformError> {
    // SAFETY: Creates paired owned `CGEventRef`s for key-down and key-up; both are immediately
    // wrapped in `CfGuard` so they are always released on every return path.
    unsafe {
        let down_raw = CGEventCreateKeyboardEvent(null(), keycode, true);
        let down = CfGuard::from_owned(down_raw.cast());
        let up_raw = CGEventCreateKeyboardEvent(null(), keycode, false);
        let up = CfGuard::from_owned(up_raw.cast());

        let (Some(down), Some(up)) = (down, up) else {
            return Err(PlatformError::InputSimulation(
                "CGEventCreateKeyboardEvent returned null".to_owned(),
            ));
        };

        CGEventSetFlags(down.as_ptr().cast_mut(), flags);
        CGEventSetFlags(up.as_ptr().cast_mut(), flags);
        CGEventPost(K_CG_HID_EVENT_TAP, down.as_ptr().cast_mut());
        CGEventPost(K_CG_HID_EVENT_TAP, up.as_ptr().cast_mut());
    }
    Ok(())
}

impl InputBackend for MacOsBackend {
    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let mods = parsed.modifiers;
        if mods.is_empty() {
            return false;
        }
        // SAFETY: `CGEventSourceFlagsState` is a thread-safe read-only CoreGraphics query.
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
        (!mods.ctrl || (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0)
            && (!mods.alt || (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0)
            && (!mods.shift || (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0)
            && (!mods.meta || (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0)
    }

    fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let Some(keycode) = macos_virtual_keycode(parsed.key) else {
            return false;
        };
        // SAFETY: `CGEventSourceKeyState` is a thread-safe read-only CoreGraphics query.
        unsafe { CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, keycode) }
    }

    fn are_any_modifiers_held() -> bool {
        // SAFETY: `CGEventSourceFlagsState` is a thread-safe read-only CoreGraphics query.
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
        let mask = K_CG_EVENT_FLAG_MASK_SHIFT
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_COMMAND;
        (flags & mask) != 0
    }

    fn is_left_mouse_button_down() -> bool {
        // SAFETY: Read-only CoreGraphics primary mouse button query (`0` = left button).
        unsafe { CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0) }
    }

    fn is_any_mouse_button_down() -> bool {
        // SAFETY: Read-only CoreGraphics button queries for left (`0`), right (`1`), and middle (`2`).
        unsafe {
            CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0)
                || CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 1)
                || CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 2)
        }
    }

    fn is_accessibility_trusted() -> bool {
        // SAFETY: `AXIsProcessTrusted` takes no arguments and returns macOS Accessibility status.
        unsafe { AXIsProcessTrusted() }
    }

    fn send_native_paste() -> Option<Result<(), PlatformError>> {
        if !Self::is_accessibility_trusted() {
            return Some(Err(PlatformError::Unsupported(
                "macOS Accessibility permission required for auto-paste".to_owned(),
            )));
        }
        Some(post_key_event(
            MACOS_VK_ANSI_V,
            K_CG_EVENT_FLAG_MASK_COMMAND,
        ))
    }

    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        if !Self::is_accessibility_trusted() {
            return Some(Err(PlatformError::Unsupported(
                "macOS Accessibility permission required for synthetic key taps".to_owned(),
            )));
        }
        let code = match key {
            SimulatedKey::Tab => MACOS_VK_TAB,
            SimulatedKey::Enter => MACOS_VK_RETURN,
        };
        Some(post_key_event(code, 0))
    }
}
