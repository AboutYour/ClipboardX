//! macOS system capabilities, pasteboard confidentiality & change-count probes,
//! file-backed single-instance locking, atomic APFS/HFS+ directory swap (`renamex_np`),
//! native `CFUserNotificationDisplayAlert` prompts, and `open` shell integration (`SystemBackend`).

use std::ffi::{CString, c_char};
use std::io;
use std::path::Path;
use std::process::Command;
use std::ptr::null;

use clipboardx_model::{PlatformCapabilities, PlatformError};
use clipboardx_platform_shared::{
    FileSingleInstanceLock, InputBackend, SystemBackend, is_macos_confidential_pasteboard_type,
    query_unix_utc_offset_seconds,
};

use crate::MacOsBackend;
use crate::objc_bridge::{
    AutoreleasePool, CFUserNotificationDisplayAlert, cf_str, cls, msg_isize0, msg_ptr0,
    msg_ptr1_usize, msg_usize0, nsstring_to_rust, sel,
};

/// Process-lifetime single-instance lock handle for macOS backed by [`FileSingleInstanceLock`].
#[derive(Debug)]
pub struct SingleInstanceHandle(FileSingleInstanceLock);

unsafe extern "C" {
    fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
}

fn open_directory_in_finder(dir: &Path) -> Result<(), PlatformError> {
    Command::new("open")
        .arg(dir)
        .spawn()
        .map_err(|err| PlatformError::Unsupported(format!("open directory failed: {err}")))?;
    Ok(())
}

impl SystemBackend for MacOsBackend {
    type SingleInstanceHandle = SingleInstanceHandle;

    fn detect_capabilities() -> PlatformCapabilities {
        PlatformCapabilities::macos_cocoa(Self::is_accessibility_trusted())
    }

    fn has_confidential_clipboard_marker() -> bool {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `[NSPasteboard generalPasteboard].types` and inspects UTI strings
        // against `MACOS_CONFIDENTIAL_PASTEBOARD_TYPES`.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return false;
            }
            let types = msg_ptr0(pb, sel(c"types"));
            let count = msg_usize0(types, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            for i in 0..count {
                let item = msg_ptr1_usize(types, obj_at, i);
                if let Some(name) = nsstring_to_rust(item)
                    && is_macos_confidential_pasteboard_type(&name)
                {
                    return true;
                }
            }
            false
        }
    }

    fn clipboard_sequence_number() -> Option<u64> {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `[[NSPasteboard generalPasteboard] changeCount]` (`NSInteger`).
        let count = unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return None;
            }
            msg_isize0(pb, sel(c"changeCount"))
        };
        u64::try_from(count).ok()
    }

    fn local_utc_offset_seconds() -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn trim_process_working_set() {}

    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle> {
        FileSingleInstanceLock::try_acquire_default().map(SingleInstanceHandle)
    }

    fn release_single_instance(handle: &mut Self::SingleInstanceHandle) {
        handle.0.release();
    }

    fn atomic_swap_directories(a: &Path, b: &Path) -> io::Result<()> {
        const RENAME_SWAP: u32 = 0x0000_0002;
        // On Unix/macOS, `OsStr::as_encoded_bytes()` returns the exact raw path bytes.
        let from = CString::new(a.as_os_str().as_encoded_bytes())?;
        let to = CString::new(b.as_os_str().as_encoded_bytes())?;
        // SAFETY: Both `from` and `to` are NUL-terminated C strings valid across `renamex_np`.
        if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_SWAP) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn show_native_confirm_dialog(
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        const CAUTION_ALERT_LEVEL: usize = 2;
        const RESPONSE_MASK: usize = 3;
        const ALTERNATE_RESPONSE: usize = 1;

        let (Some(title), Some(message), Some(confirm)) =
            (cf_str(title), cf_str(message), cf_str(confirm_label))
        else {
            return Err(io::Error::other("could not create native macOS alert text"));
        };

        let mut response: usize = 0;
        // SAFETY: The three owned `CFStringRef`s and writable `response` out-parameter remain
        // valid throughout the synchronous `CFUserNotificationDisplayAlert` call.
        let status = unsafe {
            CFUserNotificationDisplayAlert(
                0.0,
                CAUTION_ALERT_LEVEL,
                null(),
                null(),
                null(),
                title.as_ptr(),
                message.as_ptr(),
                null(),
                confirm.as_ptr(),
                null(),
                &mut response,
            )
        };
        if status == 0 {
            Ok((response & RESPONSE_MASK) == ALTERNATE_RESPONSE)
        } else {
            Err(io::Error::other(format!(
                "native macOS confirm dialog failed (OSStatus {status})"
            )))
        }
    }

    fn open_external_url(url: &str) -> Result<(), PlatformError> {
        let trimmed = url.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return Err(PlatformError::Unsupported(
                "only http and https URLs can be opened externally".to_owned(),
            ));
        }
        Command::new("open")
            .arg(trimmed)
            .spawn()
            .map_err(|err| PlatformError::Unsupported(format!("open browser failed: {err}")))?;
        Ok(())
    }

    fn reveal_file_in_os(raw_path: &str) -> Result<(), PlatformError> {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Err(PlatformError::Unsupported("empty file path".to_owned()));
        }
        let target = Path::new(trimmed);
        if !target.exists() {
            if let Some(parent) = target.parent().filter(|p| p.exists()) {
                return open_directory_in_finder(parent);
            }
            return Err(PlatformError::Unsupported(
                "target file or directory does not exist".to_owned(),
            ));
        }
        if target.is_dir() {
            return open_directory_in_finder(target);
        }
        Command::new("open")
            .args(["-R", trimmed])
            .spawn()
            .map_err(|err| PlatformError::Unsupported(format!("reveal file failed: {err}")))?;
        Ok(())
    }
}
