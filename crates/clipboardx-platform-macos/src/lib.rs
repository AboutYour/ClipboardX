//! macOS AppKit / CoreGraphics / CoreFoundation / Accessibility platform backend for ClipboardX.
//!
//! Physically isolates all macOS Objective-C runtime, CoreGraphics, CoreFoundation, and
//! Accessibility FFI calls behind the six orthogonal compile-time traits defined in
//! `clipboardx-platform-shared`.

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod display;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod drag_cocoa;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod focus;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod input;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod objc_bridge;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod system;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod window;

/// macOS platform backend implementing all six orthogonal OS traits from
/// `clipboardx_platform_shared`.
#[cfg(target_os = "macos")]
pub struct MacOsBackend;

#[cfg(target_os = "macos")]
pub use system::SingleInstanceHandle;

#[cfg(target_os = "macos")]
const _: fn() = clipboardx_platform_shared::assert_platform_backend_contract::<MacOsBackend>;

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use clipboardx_platform_shared::assert_platform_backend_contract;

    use crate::MacOsBackend;

    #[test]
    fn macos_backend_satisfies_platform_backend_contract() {
        assert_platform_backend_contract::<MacOsBackend>();
    }
}
