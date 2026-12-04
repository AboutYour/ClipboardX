//! macOS system capabilities, pasteboard confidentiality & change-count probes,
//! Microsoft Word deferred link-object detection, file-backed single-instance locking,
//! atomic APFS/HFS+ directory swap (`renamex_np`), native `CFUserNotificationDisplayAlert`
//! prompts, and `open` shell integration (`SystemBackend`).

#[cfg(any(target_os = "macos", test))]
use clipboardx_model::SecretStorePolicy;

/// macOS Microsoft Word pasteboard type advertised for bookmarked / cross-referenced selections.
pub const MICROSOFT_WORD_LINK_SOURCE_TYPE: &str = "com.microsoft.Link-Source";

/// macOS Microsoft Word companion pasteboard type paired with [`MICROSOFT_WORD_LINK_SOURCE_TYPE`]
/// on deferred image/PDF promises that can hang Word when materialized eagerly (Maccy #613/#770).
pub const MICROSOFT_WORD_OBJECT_LINK_TYPE: &str = "com.microsoft.ObjectLink";

/// Classifies the macOS secret store policy from the binary's `TeamIdentifier`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn classify_macos_secret_store_policy(
    team_identifier: Option<&str>,
) -> SecretStorePolicy {
    match team_identifier.map(str::trim) {
        Some(id) if !id.is_empty() => SecretStorePolicy::OsKeyring,
        _ => SecretStorePolicy::LocalProtectedFileWithKeyringMigration,
    }
}

/// Returns `true` when `types` contains **both** `com.microsoft.Link-Source` and
/// `com.microsoft.ObjectLink` (Maccy #613/#770).
///
/// Downstream clipboard ingestion uses this signal to skip eager image/PDF materialization that
/// would otherwise trigger Microsoft Word's synchronous deferred-rendering hang.
pub fn has_deferred_word_link_object_types(types: &[&str]) -> bool {
    let mut has_link_source = false;
    let mut has_object_link = false;
    for raw in types {
        let ty = raw.trim();
        if ty == MICROSOFT_WORD_LINK_SOURCE_TYPE {
            has_link_source = true;
        } else if ty == MICROSOFT_WORD_OBJECT_LINK_TYPE {
            has_object_link = true;
        }
        if has_link_source && has_object_link {
            return true;
        }
    }
    false
}

#[cfg(target_os = "macos")]
pub use macos_impl::{SingleInstanceHandle, has_deferred_word_link_object};

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::io;
    use std::path::Path;
    use std::process::Command;
    use std::ptr::null;
    use std::sync::OnceLock;

    use clipboardx_model::{PlatformCapabilities, PlatformError, SecretStorePolicy};
    use clipboardx_platform_shared::{
        FileSingleInstanceLock, InputBackend, SystemBackend, is_macos_confidential_pasteboard_type,
        query_unix_utc_offset_seconds,
    };

    use super::{classify_macos_secret_store_policy, has_deferred_word_link_object_types};
    use crate::MacOsBackend;
    use crate::objc_bridge::{
        AutoreleasePool, CFDictionaryGetValue, CFGetTypeID, CFStringGetCString, CFStringGetLength,
        CFStringGetTypeID, CFUserNotificationDisplayAlert, CfGuard, ERR_SEC_SUCCESS,
        IsSecureEventInputEnabled, K_CF_STRING_ENCODING_UTF8, K_SEC_CS_DEFAULT_FLAGS,
        K_SEC_CS_SIGNING_INFORMATION, SecCodeCopySelf, SecCodeCopySigningInformation,
        SecCodeCopyStaticCode, cf_str, cls, kSecCodeInfoTeamIdentifier, msg_isize0, msg_ptr0,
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

    /// Queries the current process's macOS code signing dictionary for `kSecCodeInfoTeamIdentifier`.
    ///
    /// Official Apple Developer ID signed builds carry a stable `TeamIdentifier`, allowing macOS
    /// Keychain ACLs to survive upgrades cleanly. Ad-hoc or unsigned builds lack a `TeamIdentifier`
    /// and change `cdhash` on every rebuild/upgrade, so this returns `None`.
    fn query_process_team_identifier() -> Option<String> {
        let mut code_raw: *const c_void = null();
        // SAFETY: `SecCodeCopySelf` writes an owned `SecCodeRef` into `code_raw` on `errSecSuccess`,
        // which is immediately transferred into `CfGuard` for unconditional `CFRelease`.
        let status = unsafe { SecCodeCopySelf(K_SEC_CS_DEFAULT_FLAGS, &mut code_raw) };
        if status != ERR_SEC_SUCCESS {
            return None;
        }
        // SAFETY: `code_raw` was created by `SecCodeCopySelf` under the CoreFoundation Copy Rule.
        let code = unsafe { CfGuard::from_owned(code_raw) }?;

        let mut static_code_raw: *const c_void = null();
        // SAFETY: `code` is a valid live `SecCodeRef`; on `errSecSuccess`, `static_code_raw` is an
        // owned `SecStaticCodeRef` immediately wrapped in `CfGuard`.
        let static_status = unsafe {
            SecCodeCopyStaticCode(code.as_ptr(), K_SEC_CS_DEFAULT_FLAGS, &mut static_code_raw)
        };
        if static_status != ERR_SEC_SUCCESS {
            return None;
        }
        // SAFETY: `static_code_raw` was created by `SecCodeCopyStaticCode` under the Copy Rule.
        let static_code = unsafe { CfGuard::from_owned(static_code_raw) }?;

        let mut info_raw: *const c_void = null();
        // SAFETY: `static_code` is a valid live `SecStaticCodeRef`; `K_SEC_CS_SIGNING_INFORMATION`
        // populates `kSecCodeInfoTeamIdentifier` into an owned `CFDictionaryRef` wrapped in `CfGuard`.
        let info_status = unsafe {
            SecCodeCopySigningInformation(
                static_code.as_ptr(),
                K_SEC_CS_SIGNING_INFORMATION,
                &mut info_raw,
            )
        };
        if info_status != ERR_SEC_SUCCESS {
            return None;
        }
        // SAFETY: `info_raw` was created by `SecCodeCopySigningInformation` under the Copy Rule.
        let info = unsafe { CfGuard::from_owned(info_raw) }?;

        // SAFETY: `kSecCodeInfoTeamIdentifier` is an immutable exported `CFStringRef` symbol from
        // `Security.framework`. `CFDictionaryGetValue` follows the Get Rule (borrowed, not released).
        let team_val = unsafe {
            let key = kSecCodeInfoTeamIdentifier;
            if key.is_null() {
                return None;
            }
            CFDictionaryGetValue(info.as_ptr(), key)
        };
        if team_val.is_null() {
            return None;
        }

        // SAFETY: `team_val` is a non-null CoreFoundation object borrowed from `info`, which stays
        // alive until the end of this function. We verify its type ID is `CFString` before reading.
        unsafe {
            if CFGetTypeID(team_val) != CFStringGetTypeID() {
                return None;
            }
            if CFStringGetLength(team_val) <= 0 {
                return None;
            }
            const BUF_LEN: usize = 128;
            let mut buf = [0u8; BUF_LEN];
            let ok = CFStringGetCString(
                team_val,
                buf.as_mut_ptr().cast::<c_char>(),
                128,
                K_CF_STRING_ENCODING_UTF8,
            );
            if !ok {
                return None;
            }
            let cstr = CStr::from_ptr(buf.as_ptr().cast::<c_char>());
            let trimmed = cstr.to_str().ok()?.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    }

    fn detect_macos_secret_store_policy() -> SecretStorePolicy {
        static POLICY: OnceLock<SecretStorePolicy> = OnceLock::new();
        *POLICY.get_or_init(|| {
            let team_id = query_process_team_identifier();
            let policy = classify_macos_secret_store_policy(team_id.as_deref());
            tracing::debug!(
                has_team_identifier = team_id.is_some(),
                ?policy,
                "resolved macOS secret store policy from code signing identity"
            );
            policy
        })
    }

    fn read_general_pasteboard_types() -> Vec<String> {
        let _pool = AutoreleasePool::new();
        // SAFETY: Reads `[NSPasteboard generalPasteboard].types` and converts each `NSString*`
        // element inside the active autorelease pool.
        unsafe {
            let pb = msg_ptr0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
            if pb.is_null() {
                return Vec::new();
            }
            let types = msg_ptr0(pb, sel(c"types"));
            let count = msg_usize0(types, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let item = msg_ptr1_usize(types, obj_at, i);
                if let Some(name) = nsstring_to_rust(item) {
                    out.push(name);
                }
            }
            out
        }
    }

    /// Inspects `[NSPasteboard generalPasteboard].types` and returns `true` when both
    /// `com.microsoft.Link-Source` and `com.microsoft.ObjectLink` are present.
    pub fn has_deferred_word_link_object() -> bool {
        let owned = read_general_pasteboard_types();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        has_deferred_word_link_object_types(&refs)
    }

    impl SystemBackend for MacOsBackend {
        type SingleInstanceHandle = SingleInstanceHandle;

        fn detect_capabilities() -> PlatformCapabilities {
            PlatformCapabilities::macos_cocoa(Self::is_accessibility_trusted())
                .with_secret_store_policy(detect_macos_secret_store_policy())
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

        fn has_deferred_word_link_object() -> bool {
            has_deferred_word_link_object()
        }

        fn is_secure_event_input_enabled() -> bool {
            // SAFETY: `IsSecureEventInputEnabled` is a thread-safe, read-only Carbon query
            // returning C `Boolean` (`0` = disabled, non-zero = active).
            unsafe { IsSecureEventInputEnabled() != 0 }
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
}

#[cfg(test)]
mod tests {
    use clipboardx_model::PlatformCapabilities;

    use super::*;

    #[test]
    fn team_identifier_selects_stable_keyring_and_adhoc_selects_local_file() {
        assert_eq!(
            classify_macos_secret_store_policy(Some("ABCDE12345")),
            SecretStorePolicy::OsKeyring
        );
        assert_eq!(
            classify_macos_secret_store_policy(Some("  TEAM99  ")),
            SecretStorePolicy::OsKeyring
        );
        assert_eq!(
            classify_macos_secret_store_policy(Some("")),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert_eq!(
            classify_macos_secret_store_policy(Some("   ")),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
        assert_eq!(
            classify_macos_secret_store_policy(None),
            SecretStorePolicy::LocalProtectedFileWithKeyringMigration
        );
    }

    #[test]
    fn macos_capabilities_expose_semantic_policy_flags() {
        let caps = PlatformCapabilities::macos_cocoa(true)
            .with_secret_store_policy(SecretStorePolicy::OsKeyring);
        assert!(caps.capture_protection_supported);
        assert!(!caps.strict_os_foreground_focus);
        assert!(caps.remember_window_on_launch);
        assert!(caps.primary_modifier_is_command);
        assert!(!caps.uses_native_tray_menu);
        assert!(!caps.prefer_semibold_for_ui_bold);
    }

    #[test]
    fn deferred_word_link_object_detection_requires_both_microsoft_types() {
        assert!(!has_deferred_word_link_object_types(&[]));
        assert!(!has_deferred_word_link_object_types(&[
            "public.utf8-plain-text",
            "public.rtf",
            "public.png",
        ]));
        assert!(!has_deferred_word_link_object_types(&[
            MICROSOFT_WORD_LINK_SOURCE_TYPE,
            "public.utf8-plain-text",
        ]));
        assert!(!has_deferred_word_link_object_types(&[
            MICROSOFT_WORD_OBJECT_LINK_TYPE,
            "com.adobe.pdf",
        ]));
        assert!(!has_deferred_word_link_object_types(&[
            "com.microsoft.Link-Source",
            "com.microsoft.Link-Source",
        ]));
        assert!(has_deferred_word_link_object_types(&[
            "public.utf8-plain-text",
            MICROSOFT_WORD_LINK_SOURCE_TYPE,
            "com.adobe.pdf",
            MICROSOFT_WORD_OBJECT_LINK_TYPE,
        ]));
        assert!(has_deferred_word_link_object_types(&[
            " com.microsoft.ObjectLink ",
            "com.microsoft.Link-Source",
        ]));
    }
}
