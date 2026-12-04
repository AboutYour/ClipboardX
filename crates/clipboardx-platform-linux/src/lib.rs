//! Linux X11 (`dlopen`) and Wayland desktop OS backend for ClipboardX.
//!
//! Dynamically loads `libX11.so.6`, optional `libXrandr.so.2`, and optional `libXtst.so.6`
//! with zero `enigo` dependency, implementing all six orthogonal traits from
//! `clipboardx-platform-shared` on [`LinuxBackend`].

#![deny(unsafe_op_in_unsafe_fn)]

mod display;
mod drag_xdnd;
mod focus;
mod input;
mod system;
mod window;
#[cfg(all(unix, not(target_os = "macos")))]
mod x11_dl;

use clipboardx_platform_shared::FileSingleInstanceLock;

pub use drag_xdnd::{XDND_DROP_FINISH_TIMEOUT, pack_xdnd_position_xy};
pub use input::{EVDEV_FALLBACK_V_KEYCODE, plan_x11_paste_sequence, resolve_v_keycode};

/// Unified Linux X11 + Wayland implementation of all six orthogonal ClipboardX platform traits.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxBackend;

/// Kernel-enforced per-user single-instance handle for Linux backed by [`FileSingleInstanceLock`].
#[derive(Debug)]
pub struct LinuxSingleInstanceHandle(pub(crate) FileSingleInstanceLock);

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use clipboardx_model::{
        ClipboardWatchMode, DisplaySession, ForegroundWindowToken, PlatformError,
        SecretStorePolicy, SimulatedKey,
    };
    use clipboardx_platform_shared::{
        DisplayBackend, DragBackend, FocusBackend, HoverPopupPlacement, InputBackend,
        NativeDragData, NativeDragOutcome, SystemBackend, WindowBackend,
        assert_platform_backend_contract,
    };

    use crate::LinuxBackend;
    use crate::system::{
        classify_linux_capabilities, has_dbus_secret_service_bus_with,
        swap_directories_with_rollback,
    };

    #[test]
    fn linux_backend_satisfies_full_platform_contract() {
        assert_platform_backend_contract::<LinuxBackend>();
    }

    #[test]
    fn capability_classifier_distinguishes_x11_xwayland_and_pure_wayland() {
        let x11_full = classify_linux_capabilities(false, false, true, true, true);
        assert_eq!(x11_full.session, DisplaySession::LinuxX11);
        assert_eq!(
            x11_full.clipboard_watch_mode,
            ClipboardWatchMode::EventDriven
        );
        assert!(x11_full.auto_paste);
        assert!(x11_full.foreground_window_capture);
        assert!(x11_full.confidential_marker_probe);
        assert!(x11_full.global_hotkey_supported);
        assert!(x11_full.native_drag_out);
        assert!(x11_full.absolute_screen_coords);
        assert_eq!(x11_full.secret_store_policy, SecretStorePolicy::OsKeyring);
        assert!(x11_full.supports_trusted_vault_keyring());
        assert!(!x11_full.is_restricted_wayland());

        let x11_no_xtst = classify_linux_capabilities(false, false, true, false, false);
        assert_eq!(x11_no_xtst.session, DisplaySession::LinuxX11);
        assert!(!x11_no_xtst.auto_paste);
        assert!(x11_no_xtst.native_drag_out);
        assert_eq!(
            x11_no_xtst.secret_store_policy,
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert!(!x11_no_xtst.supports_trusted_vault_keyring());

        let xwayland = classify_linux_capabilities(true, true, true, true, true);
        assert_eq!(xwayland.session, DisplaySession::LinuxWaylandWithXWayland);
        assert_eq!(
            xwayland.clipboard_watch_mode,
            ClipboardWatchMode::WaylandDataControlPolling
        );
        assert!(!xwayland.auto_paste);
        assert!(xwayland.is_restricted_wayland());
        assert!(xwayland.confidential_marker_probe);
        assert!(xwayland.native_drag_out);
        assert!(xwayland.absolute_screen_coords);
        assert_eq!(xwayland.secret_store_policy, SecretStorePolicy::OsKeyring);

        let pure_wayland = classify_linux_capabilities(true, true, false, false, false);
        assert_eq!(pure_wayland.session, DisplaySession::LinuxWaylandPure);
        assert_eq!(
            pure_wayland.clipboard_watch_mode,
            ClipboardWatchMode::WaylandDataControlPolling
        );
        assert!(!pure_wayland.auto_paste);
        assert!(!pure_wayland.confidential_marker_probe);
        assert!(!pure_wayland.native_drag_out);
        assert!(!pure_wayland.absolute_screen_coords);
        assert_eq!(
            pure_wayland.secret_store_policy,
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );

        let headless_wayland = classify_linux_capabilities(true, false, false, false, false);
        assert_eq!(headless_wayland.session, DisplaySession::LinuxWaylandPure);
        assert_eq!(
            headless_wayland.clipboard_watch_mode,
            ClipboardWatchMode::Unavailable
        );
    }

    #[test]
    fn dbus_secret_service_probe_handles_socket_abstract_runtime_and_missing_env() {
        let valid_bus = std::path::Path::new("/run/user/1000/bus");
        assert!(has_dbus_secret_service_bus_with(
            Some("unix:path=/run/user/1000/bus,guid=1234"),
            None,
            |p| p == valid_bus,
        ));
        assert!(!has_dbus_secret_service_bus_with(
            Some("unix:path=/run/user/1000/missing"),
            Some("/run/user/1000"),
            |p| p == valid_bus,
        ));
        assert!(has_dbus_secret_service_bus_with(
            Some("unix:path=/missing;unix:path=/run/user/1000/bus"),
            None,
            |p| p == valid_bus,
        ));
        assert!(has_dbus_secret_service_bus_with(
            Some("unix:abstract=/tmp/dbus-session-xyz"),
            None,
            |_| false,
        ));
        assert!(has_dbus_secret_service_bus_with(
            Some("unix:runtime=yes"),
            Some("/run/user/1000"),
            |p| p == valid_bus,
        ));
        assert!(has_dbus_secret_service_bus_with(
            None,
            Some("/run/user/1000"),
            |p| p == valid_bus,
        ));
        assert!(!has_dbus_secret_service_bus_with(
            None,
            Some("/run/user/1000"),
            |_| false,
        ));
        assert!(!has_dbus_secret_service_bus_with(None, None, |_| true));
    }

    #[test]
    fn fallback_and_validation_invariants_behave_safely() {
        assert!(LinuxBackend::is_accessibility_trusted());
        assert_eq!(LinuxBackend::clipboard_sequence_number(), None);
        assert_eq!(LinuxBackend::foreground_caret_screen_rect(), None);
        assert!(!LinuxBackend::is_foreground_window(ForegroundWindowToken(
            0
        )));
        assert_eq!(
            LinuxBackend::start_native_drag(&NativeDragData::Text(String::new())),
            NativeDragOutcome::Cancelled
        );
        assert_eq!(
            LinuxBackend::start_native_drag(&NativeDragData::Files(Vec::new())),
            NativeDragOutcome::Cancelled
        );
        assert!(matches!(
            LinuxBackend::open_external_url("javascript:alert(1)"),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            LinuxBackend::open_external_url("file:///etc/passwd"),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            LinuxBackend::reveal_file_in_os("   "),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(LinuxBackend::position_hover_preview_popup(
            HoverPopupPlacement {
                phys_canvas_w: 320,
                phys_canvas_h: 240,
                phys_card_w: 300,
                phys_card_h: 220,
                phys_card_radius: 10,
                phys_shadow_margin: 12,
                phys_row_center_y: 120,
                gap_phys: 8,
            }
        ));
        assert_eq!(LinuxBackend::cursor_screen_y(), None);
        assert!(LinuxBackend::send_native_paste().is_some());
        assert!(LinuxBackend::send_native_key_tap(SimulatedKey::Tab).is_some());
        assert!(LinuxBackend::send_native_key_tap(SimulatedKey::Enter).is_some());
    }

    #[test]
    fn swap_directories_with_rollback_exchanges_contents_cleanly() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "clipboardx-linux-swap-test-{}-{nanos}",
            std::process::id()
        ));
        let dir_a = root.join("dir_a");
        let dir_b = root.join("dir_b");
        assert!(std::fs::create_dir_all(&dir_a).is_ok());
        assert!(std::fs::create_dir_all(&dir_b).is_ok());
        assert!(std::fs::write(dir_a.join("marker.txt"), b"from_a").is_ok());
        assert!(std::fs::write(dir_b.join("marker.txt"), b"from_b").is_ok());

        assert!(swap_directories_with_rollback(&dir_a, &dir_b).is_ok());
        assert_eq!(
            std::fs::read(dir_a.join("marker.txt")).ok().as_deref(),
            Some(b"from_b".as_slice())
        );
        assert_eq!(
            std::fs::read(dir_b.join("marker.txt")).ok().as_deref(),
            Some(b"from_a".as_slice())
        );

        // Swapping identical path is a harmless no-op.
        assert!(swap_directories_with_rollback(&dir_a, &dir_a).is_ok());

        // Missing directory fails cleanly with NotFound.
        let missing = root.join("does_not_exist");
        assert!(swap_directories_with_rollback(&dir_a, &missing).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn single_instance_handle_acquires_and_releases_cleanly() {
        let handle = LinuxBackend::try_acquire_single_instance();
        assert!(handle.is_some());
        if let Some(mut guard) = handle {
            LinuxBackend::release_single_instance(&mut guard);
        }
    }
}
