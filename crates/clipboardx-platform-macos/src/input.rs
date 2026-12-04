//! macOS CoreGraphics physical keyboard/mouse polling, Accessibility trust checks, and
//! thread-safe native key-event injection (`InputBackend`).
//!
//! Uses `CGEventSourceCreate` + `CGEventCreateKeyboardEvent` + `CGEventPost` and
//! `CGEventSource*State` directly with zero `enigo` dependency.

/// CoreGraphics generic Command modifier mask (`kCGEventFlagMaskCommand` / `NX_COMMANDMASK`).
pub const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

/// Device-dependent Left Command modifier bit (`NX_DEVICELCMDKEYMASK`).
///
/// Remote Desktop clients (Microsoft Remote Desktop, Parallels, VMware, Citrix) inspect
/// device-level left/right modifier bits alongside `kCGEventFlagMaskCommand`; omitting this
/// bit causes synthetic `Cmd+V` to arrive as a bare `'v'` (Maccy #365/#970).
pub const K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND: u64 = 0x0000_0008;

/// CoreGraphics local-event filter bit permitting local mouse events during suppression.
pub const K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS: u32 = 0x0000_0001;

/// CoreGraphics local-event filter bit permitting local keyboard events during suppression.
pub const K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_KEYBOARD_EVENTS: u32 = 0x0000_0002;

/// CoreGraphics local-event filter bit permitting system-defined events during suppression.
pub const K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS: u32 = 0x0000_0004;

/// CoreGraphics suppression state covering the post-event suppression interval (`0`).
pub const K_CG_EVENT_SUPPRESSION_STATE_SUPPRESSION_INTERVAL: u32 = 0;

/// CoreGraphics suppression state active during remote mouse drag (`1`).
pub const K_CG_EVENT_SUPPRESSION_STATE_REMOTE_MOUSE_DRAG: u32 = 1;

/// Returns the CoreGraphics modifier flags for synthetic `Cmd+V` pasting.
///
/// Combines `kCGEventFlagMaskCommand` with `NX_DEVICELCMDKEYMASK` (`0x0000_0008`) so both
/// native macOS apps and RDP/VM clients recognize the Command chord reliably.
pub const fn paste_command_event_flags() -> u64 {
    K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND
}

/// Returns the CoreGraphics local-event filter mask applied while posting synthetic paste events.
///
/// Permits local mouse and system-defined events while deliberately excluding local keyboard
/// events (`K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_KEYBOARD_EVENTS`) to prevent physical key or
/// RDP input crosstalk during synthetic `Cmd+V` injection.
pub const fn paste_local_events_filter_mask() -> u32 {
    K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS
        | K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ptr::null;

    use clipboardx_model::{PlatformError, SimulatedKey};
    use clipboardx_platform_shared::keymap::{MACOS_VK_ANSI_V, MACOS_VK_RETURN, MACOS_VK_TAB};
    use clipboardx_platform_shared::{
        InputBackend, PasteShortcut, macos_virtual_keycode, parse_hotkey_spec,
    };

    use super::{
        K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_SUPPRESSION_STATE_REMOTE_MOUSE_DRAG,
        K_CG_EVENT_SUPPRESSION_STATE_SUPPRESSION_INTERVAL, paste_command_event_flags,
        paste_local_events_filter_mask,
    };
    use crate::MacOsBackend;
    use crate::objc_bridge::{
        AXIsProcessTrusted, CGEventCreateKeyboardEvent, CGEventPost, CGEventSetFlags,
        CGEventSourceButtonState, CGEventSourceCreate, CGEventSourceFlagsState,
        CGEventSourceKeyState, CGEventSourceSetLocalEventsFilterDuringSuppressionState, CfGuard,
        K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_CONTROL, K_CG_EVENT_FLAG_MASK_SHIFT,
        K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, K_CG_HID_EVENT_TAP,
    };

    fn post_key_event(keycode: u16, flags: u64) -> Result<(), PlatformError> {
        // SAFETY: Creates an owned `CGEventSourceRef` (if available) and paired owned
        // `CGEventRef`s for key-down and key-up; every handle is immediately wrapped in
        // `CfGuard` so `CFRelease` runs unconditionally on all exit paths.
        unsafe {
            let source_raw = CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION);
            let source = CfGuard::from_owned(source_raw);
            let source_ptr = if let Some(ref src) = source {
                let filter = paste_local_events_filter_mask();
                CGEventSourceSetLocalEventsFilterDuringSuppressionState(
                    src.as_ptr(),
                    filter,
                    K_CG_EVENT_SUPPRESSION_STATE_SUPPRESSION_INTERVAL,
                );
                CGEventSourceSetLocalEventsFilterDuringSuppressionState(
                    src.as_ptr(),
                    filter,
                    K_CG_EVENT_SUPPRESSION_STATE_REMOTE_MOUSE_DRAG,
                );
                src.as_ptr()
            } else {
                null()
            };

            let down_raw = CGEventCreateKeyboardEvent(source_ptr, keycode, true);
            let down = CfGuard::from_owned(down_raw.cast());
            let up_raw = CGEventCreateKeyboardEvent(source_ptr, keycode, false);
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
            let flags =
                unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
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
            let flags =
                unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION) };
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
            Some(post_key_event(MACOS_VK_ANSI_V, paste_command_event_flags()))
        }

        fn send_native_paste_with_shortcut(
            _shortcut: PasteShortcut,
        ) -> Option<Result<(), PlatformError>> {
            // macOS uses Cmd+V universally, including inside terminal emulators.
            Self::send_native_paste()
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_command_flags_include_command_and_device_left_command_bit_for_rdp() {
        let flags = paste_command_event_flags();
        assert_eq!(K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND, 0x0000_0008);
        assert_ne!(
            flags & K_CG_EVENT_FLAG_MASK_COMMAND,
            0,
            "paste flags must carry kCGEventFlagMaskCommand"
        );
        assert_ne!(
            flags & K_CG_EVENT_FLAG_DEVICE_LEFT_COMMAND,
            0,
            "paste flags must carry NX_DEVICELCMDKEYMASK (0x000008) for RDP/VM clients"
        );
        assert_eq!(flags, 0x0010_0008);
    }

    #[test]
    fn paste_local_events_filter_suppresses_local_keyboard_while_permitting_mouse_and_system() {
        let filter = paste_local_events_filter_mask();
        assert_eq!(
            filter & K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_KEYBOARD_EVENTS,
            0,
            "local keyboard events must be suppressed during synthetic paste"
        );
        assert_ne!(
            filter & K_CG_EVENT_FILTER_MASK_PERMIT_LOCAL_MOUSE_EVENTS,
            0,
            "local mouse events should remain permitted during synthetic paste"
        );
        assert_ne!(
            filter & K_CG_EVENT_FILTER_MASK_PERMIT_SYSTEM_DEFINED_EVENTS,
            0,
            "system-defined events should remain permitted during synthetic paste"
        );
        assert_eq!(K_CG_EVENT_SUPPRESSION_STATE_SUPPRESSION_INTERVAL, 0);
        assert_eq!(K_CG_EVENT_SUPPRESSION_STATE_REMOTE_MOUSE_DRAG, 1);
    }
}
