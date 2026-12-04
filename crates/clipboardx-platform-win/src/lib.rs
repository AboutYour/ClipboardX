//! Windows Win32 / DWM / OLE / `WH_KEYBOARD_LL` desktop backend for ClipboardX.
//!
//! All `unsafe` Win32 FFI calls are strictly isolated inside target-gated Windows modules with
//! explicit `// SAFETY:` invariants. On non-Windows targets this crate compiles cleanly as an
//! empty shell with zero warnings.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "windows")]
mod display;
#[cfg(target_os = "windows")]
mod drag_ole;
#[cfg(target_os = "windows")]
mod focus;
#[cfg(target_os = "windows")]
pub mod hotkey_hook;
#[cfg(target_os = "windows")]
mod input;
#[cfg(target_os = "windows")]
mod system;
#[cfg(target_os = "windows")]
mod transition;
#[cfg(target_os = "windows")]
mod window;

/// Aggregate Windows OS backend satisfying all six orthogonal traits in
/// [`clipboardx_platform_shared::PlatformBackend`].
#[cfg(target_os = "windows")]
pub struct WindowsBackend;

#[cfg(target_os = "windows")]
pub use system::SingleInstanceHandle;

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use clipboardx_model::DisplaySession;
    use clipboardx_platform_shared::{SystemBackend, assert_platform_backend_contract};

    use super::WindowsBackend;

    #[test]
    fn windows_backend_satisfies_full_platform_backend_contract() {
        assert_platform_backend_contract::<WindowsBackend>();

        let caps = WindowsBackend::detect_capabilities();
        assert_eq!(caps.session, DisplaySession::WindowsWin32);
        assert!(caps.auto_paste);
        assert!(caps.global_hotkey_capture_hook);
        assert!(caps.atomic_window_transition);
        assert!(caps.native_drag_out);
    }
}
