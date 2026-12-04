//! Linux X11 / Wayland [`InputBackend`] implementation.
//!
//! Polls physical keyboard and mouse button states via `XQueryKeymap` / `XQueryPointer` and
//! injects synthetic paste (`Control_L + v`) and control-key taps (`Tab` / `Return`) directly
//! through dynamically loaded `libXtst.so.6` (`XTestFakeKeyEvent` + `XKeysymToKeycode`),
//! completely eliminating any `enigo` dependency while degrading cleanly to
//! [`PlatformError::Unsupported`] under Wayland or when `libXtst` is absent.

use clipboardx_model::{PlatformError, SimulatedKey};
use clipboardx_platform_shared::InputBackend;

use crate::LinuxBackend;

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use clipboardx_model::{PlatformError, SimulatedKey};
    use clipboardx_platform_shared::keymap::{
        XK_ALT_L, XK_ALT_R, XK_CONTROL_L, XK_CONTROL_R, XK_SHIFT_L, XK_SHIFT_R, XK_SUPER_L,
        XK_SUPER_R,
    };
    use clipboardx_platform_shared::{
        CanonicalKey, is_wayland_env_from_process, parse_hotkey_spec, x11_keysym_for_key,
    };

    use crate::x11_dl::{BUTTON1_MASK, BUTTON2_MASK, BUTTON3_MASK, u64_to_ulong, with_x11};

    pub(super) fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let mods = parsed.modifiers;
        if mods.is_empty() {
            return false;
        }
        with_x11(|conn| {
            let km = conn.read_keymap();
            (!mods.ctrl || conn.keymap_is_any_sym_down(&km, &[XK_CONTROL_L, XK_CONTROL_R]))
                && (!mods.alt || conn.keymap_is_any_sym_down(&km, &[XK_ALT_L, XK_ALT_R]))
                && (!mods.shift || conn.keymap_is_any_sym_down(&km, &[XK_SHIFT_L, XK_SHIFT_R]))
                && (!mods.meta || conn.keymap_is_any_sym_down(&km, &[XK_SUPER_L, XK_SUPER_R]))
        })
        .unwrap_or(false)
    }

    pub(super) fn is_hotkey_main_key_held(hotkey_spec: &str) -> bool {
        let Some(parsed) = parse_hotkey_spec(hotkey_spec) else {
            return false;
        };
        let Some(sym) = x11_keysym_for_key(parsed.key) else {
            return false;
        };
        with_x11(|conn| {
            let km = conn.read_keymap();
            conn.keymap_is_any_sym_down(&km, &[sym])
        })
        .unwrap_or(false)
    }

    pub(super) fn are_any_modifiers_held() -> bool {
        with_x11(|conn| {
            let km = conn.read_keymap();
            conn.keymap_is_any_sym_down(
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

    pub(super) fn send_native_paste() -> Option<Result<(), PlatformError>> {
        if is_wayland_env_from_process() {
            return Some(Err(PlatformError::Unsupported(
                "Wayland session blocks XTest synthetic paste".to_owned(),
            )));
        }

        let res = with_x11(|conn| {
            if !conn.xtest_supported() {
                return Err(PlatformError::Unsupported(
                    "libXtst.so.6 or XTEST extension is unavailable".to_owned(),
                ));
            }

            let ctrl_kc = match conn.keysym_to_keycode(u64_to_ulong(XK_CONTROL_L)) {
                0 => conn.keysym_to_keycode(u64_to_ulong(XK_CONTROL_R)),
                kc => kc,
            };
            if ctrl_kc == 0 {
                return Err(PlatformError::InputSimulation(
                    "failed to resolve X11 keycode for Control modifier".to_owned(),
                ));
            }

            let Some(v_sym) = x11_keysym_for_key(CanonicalKey::KeyV) else {
                return Err(PlatformError::InputSimulation(
                    "missing X11 keysym mapping for KeyV".to_owned(),
                ));
            };
            let v_kc = conn.keysym_to_keycode(u64_to_ulong(v_sym));
            if v_kc == 0 {
                return Err(PlatformError::InputSimulation(
                    "failed to resolve X11 keycode for key 'v'".to_owned(),
                ));
            }

            if !conn.xtest_fake_key(ctrl_kc, true) {
                return Err(PlatformError::InputSimulation(
                    "XTestFakeKeyEvent press Control failed".to_owned(),
                ));
            }
            let v_down = conn.xtest_fake_key(v_kc, true);
            let v_up = if v_down {
                conn.xtest_fake_key(v_kc, false)
            } else {
                false
            };
            // Always release Control even if 'v' injection failed so modifiers never stick.
            let ctrl_up = conn.xtest_fake_key(ctrl_kc, false);
            conn.sync();

            if v_down && v_up && ctrl_up {
                Ok(())
            } else {
                Err(PlatformError::InputSimulation(
                    "XTestFakeKeyEvent Ctrl+V sequence failed".to_owned(),
                ))
            }
        });

        Some(res.unwrap_or_else(|| {
            Err(PlatformError::Unsupported(
                "X11 display unavailable for synthetic paste".to_owned(),
            ))
        }))
    }

    pub(super) fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        if is_wayland_env_from_process() {
            return Some(Err(PlatformError::Unsupported(
                "Wayland session blocks XTest synthetic key taps".to_owned(),
            )));
        }

        let canonical = match key {
            SimulatedKey::Tab => CanonicalKey::Tab,
            SimulatedKey::Enter => CanonicalKey::Enter,
        };

        let res = with_x11(|conn| {
            if !conn.xtest_supported() {
                return Err(PlatformError::Unsupported(
                    "libXtst.so.6 or XTEST extension is unavailable".to_owned(),
                ));
            }

            let Some(sym) = x11_keysym_for_key(canonical) else {
                return Err(PlatformError::InputSimulation(
                    "missing X11 keysym mapping for simulated key".to_owned(),
                ));
            };
            let kc = conn.keysym_to_keycode(u64_to_ulong(sym));
            if kc == 0 {
                return Err(PlatformError::InputSimulation(
                    "failed to resolve X11 keycode for simulated key".to_owned(),
                ));
            }

            if !conn.xtest_fake_key(kc, true) {
                return Err(PlatformError::InputSimulation(
                    "XTestFakeKeyEvent key press failed".to_owned(),
                ));
            }
            let released = conn.xtest_fake_key(kc, false);
            conn.sync();

            if released {
                Ok(())
            } else {
                Err(PlatformError::InputSimulation(
                    "XTestFakeKeyEvent key release failed".to_owned(),
                ))
            }
        });

        Some(res.unwrap_or_else(|| {
            Err(PlatformError::Unsupported(
                "X11 display unavailable for synthetic key tap".to_owned(),
            ))
        }))
    }
}

impl InputBackend for LinuxBackend {
    fn is_hotkey_modifier_held(hotkey_spec: &str) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_hotkey_modifier_held(hotkey_spec)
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
            imp::is_hotkey_main_key_held(hotkey_spec)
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
            imp::are_any_modifiers_held()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn is_left_mouse_button_down() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_left_mouse_button_down()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            true
        }
    }

    fn is_any_mouse_button_down() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::is_any_mouse_button_down()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn is_accessibility_trusted() -> bool {
        true
    }

    fn send_native_paste() -> Option<Result<(), PlatformError>> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::send_native_paste()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            Some(Err(PlatformError::Unsupported(
                "Linux XTest backend unavailable on non-Linux target".to_owned(),
            )))
        }
    }

    fn send_native_key_tap(key: SimulatedKey) -> Option<Result<(), PlatformError>> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::send_native_key_tap(key)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = key;
            Some(Err(PlatformError::Unsupported(
                "Linux XTest backend unavailable on non-Linux target".to_owned(),
            )))
        }
    }
}
