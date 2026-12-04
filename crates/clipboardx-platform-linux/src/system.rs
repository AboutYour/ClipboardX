//! Linux X11 / Wayland [`SystemBackend`] implementation.
//!
//! Provides exact desktop capability classification (`LinuxX11`, `LinuxWaylandWithXWayland`,
//! `LinuxWaylandPure`), X11 `CLIPBOARD` `TARGETS` confidential-marker scanning, file-backed
//! single-instance locking, glibc `malloc_trim` heap reclamation, atomic/rollback-guarded
//! directory swapping, graceful native confirm dialogs (`zenity` / `kdialog`), `xdg-open`
//! URL/file shell integration, and local Unix timezone offset queries.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clipboardx_model::{
    ClipboardWatchMode, PlatformCapabilities, PlatformError, SecretStorePolicy,
};
use clipboardx_platform_shared::{
    FileSingleInstanceLock, SystemBackend, is_http_url, is_wayland_env_from_process,
    query_unix_utc_offset_seconds,
};

use crate::{LinuxBackend, LinuxSingleInstanceHandle};

/// Maps Linux D-Bus session-bus availability to the SSOT [`SecretStorePolicy`].
pub(crate) const fn linux_secret_store_policy(has_secret_service_bus: bool) -> SecretStorePolicy {
    if has_secret_service_bus {
        SecretStorePolicy::OsKeyring
    } else {
        SecretStorePolicy::LocalProtectedFileWithKeyringMigration
    }
}

/// Lightweight, non-blocking probe checking whether a D-Bus session bus socket is reachable
/// for Linux Secret Service (`org.freedesktop.secrets`).
///
/// Inspects `DBUS_SESSION_BUS_ADDRESS` first (verifying `unix:path=...` targets exist on disk,
/// recognizing `unix:abstract=...` and `unix:runtime=yes`), and falls back to
/// `$XDG_RUNTIME_DIR/bus` when `DBUS_SESSION_BUS_ADDRESS` is unset or empty.
pub(crate) fn has_dbus_secret_service_bus_with<F>(
    dbus_addr: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    mut path_exists: F,
) -> bool
where
    F: FnMut(&Path) -> bool,
{
    let check_xdg_bus = |xdg: Option<&str>, exists: &mut F| -> bool {
        xdg.map(str::trim)
            .filter(|dir| !dir.is_empty())
            .is_some_and(|dir| exists(&Path::new(dir).join("bus")))
    };

    let trimmed_addr = dbus_addr.map(str::trim).filter(|s| !s.is_empty());
    let Some(addr) = trimmed_addr else {
        return check_xdg_bus(xdg_runtime_dir, &mut path_exists);
    };

    for entry in addr.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(params) = entry.strip_prefix("unix:") {
            for param in params.split(',') {
                if let Some(sock_path) = param.strip_prefix("path=") {
                    if !sock_path.is_empty() && path_exists(Path::new(sock_path)) {
                        return true;
                    }
                } else if let Some(abstract_name) = param.strip_prefix("abstract=") {
                    if !abstract_name.is_empty() {
                        return true;
                    }
                } else if param == "runtime=yes" && check_xdg_bus(xdg_runtime_dir, &mut path_exists)
                {
                    return true;
                }
            }
        }
    }

    false
}

fn probe_dbus_secret_service_bus() -> bool {
    let dbus_addr = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    has_dbus_secret_service_bus_with(dbus_addr.as_deref(), xdg_runtime_dir.as_deref(), |path| {
        path.exists()
    })
}

/// Pure capability classifier distinguishing native X11, Wayland+XWayland, and pure Wayland
/// sessions while accurately reflecting live XTest availability for synthetic paste and
/// D-Bus Secret Service availability for credential storage.
pub(crate) const fn classify_linux_capabilities(
    is_wayland: bool,
    has_wayland_display: bool,
    has_x11_bridge: bool,
    has_xtest: bool,
    has_secret_service_bus: bool,
) -> PlatformCapabilities {
    let secret_policy = linux_secret_store_policy(has_secret_service_bus);
    if is_wayland {
        let watch_mode = if has_wayland_display {
            ClipboardWatchMode::WaylandDataControlPolling
        } else {
            ClipboardWatchMode::Unavailable
        };
        PlatformCapabilities::linux_wayland(has_x11_bridge, watch_mode)
            .with_secret_store_policy(secret_policy)
    } else {
        let mut caps = PlatformCapabilities::linux_x11().with_secret_store_policy(secret_policy);
        caps.auto_paste = has_x11_bridge && has_xtest;
        caps.foreground_window_capture = has_x11_bridge;
        caps.confidential_marker_probe = has_x11_bridge;
        caps.global_hotkey_supported = has_x11_bridge;
        caps.native_drag_out = has_x11_bridge;
        caps.absolute_screen_coords = has_x11_bridge;
        caps
    }
}

fn build_swap_backup_path(a: &Path) -> io::Result<PathBuf> {
    static NEXT_SWAP_SEQ: AtomicU64 = AtomicU64::new(1);

    let parent = a.parent().unwrap_or_else(|| Path::new("."));
    let base_name = a.file_name().and_then(|n| n.to_str()).unwrap_or("dir");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    for _ in 0..16 {
        let seq = NEXT_SWAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.cbx-swap-{pid}-{nanos}-{seq}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary directory swap path",
    ))
}

/// Exchanges two existing directories with rollback protection on the same filesystem.
pub(crate) fn swap_directories_with_rollback(a: &Path, b: &Path) -> io::Result<()> {
    if !a.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("source directory does not exist: {}", a.display()),
        ));
    }
    if !b.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("target directory does not exist: {}", b.display()),
        ));
    }
    if !a.is_dir() || !b.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic_swap_directories requires both paths to be directories",
        ));
    }
    if a == b {
        return Ok(());
    }

    let backup = build_swap_backup_path(a)?;
    std::fs::rename(a, &backup)?;

    if let Err(err) = std::fs::rename(b, a) {
        if let Err(rollback_err) = std::fs::rename(&backup, a) {
            tracing::error!(
                error = %rollback_err,
                "failed to roll back directory swap step 1"
            );
        }
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&backup, b) {
        // Best-effort full rollback: move `a` back to `b`, then restore `backup` back to `a`.
        if let Err(rb_b) = std::fs::rename(a, b) {
            tracing::error!(
                error = %rb_b,
                "failed to roll back directory swap step 2 (restore b)"
            );
        } else if let Err(rb_a) = std::fs::rename(&backup, a) {
            tracing::error!(
                error = %rb_a,
                "failed to roll back directory swap step 2 (restore a)"
            );
        }
        return Err(err);
    }

    Ok(())
}

fn open_directory_with_xdg(dir: &Path) -> Result<(), PlatformError> {
    let target = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    Command::new("xdg-open")
        .arg(target)
        .spawn()
        .map_err(|err| PlatformError::Unsupported(format!("open directory failed: {err}")))?;
    Ok(())
}

fn show_confirm_via_desktop_tools(
    title: &str,
    message: &str,
    confirm_label: &str,
) -> io::Result<bool> {
    // Prefer GNOME/GTK `zenity` with `=`-bound options so leading dashes in text are never parsed as flags.
    let mut zenity = Command::new("zenity");
    zenity
        .arg("--question")
        .arg(format!("--title={title}"))
        .arg(format!("--text={message}"))
        .arg(format!("--ok-label={confirm_label}"));
    match zenity.status() {
        Ok(status) => return Ok(status.success()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::debug!(error = %err, "zenity confirm dialog failed; trying kdialog");
        }
    }

    // Fallback to KDE `kdialog`.
    let mut kdialog = Command::new("kdialog");
    kdialog
        .arg("--title")
        .arg(title)
        .arg("--yes-label")
        .arg(confirm_label)
        .arg("--yesno")
        .arg(message);
    match kdialog.status() {
        Ok(status) => return Ok(status.success()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::debug!(error = %err, "kdialog confirm dialog failed; degrading gracefully");
        }
    }

    tracing::warn!(
        title,
        "neither zenity nor kdialog is available for native Linux confirmation dialog; degrading to false"
    );
    Ok(false)
}

impl SystemBackend for LinuxBackend {
    type SingleInstanceHandle = LinuxSingleInstanceHandle;

    fn detect_capabilities() -> PlatformCapabilities {
        let is_wayland = is_wayland_env_from_process();
        let has_wayland_display =
            std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());

        #[cfg(all(unix, not(target_os = "macos")))]
        let (has_x11_bridge, has_xtest) = {
            let has_bridge = crate::x11_dl::has_display_env() && crate::x11_dl::x11().is_some();
            let xtest = if has_bridge && !is_wayland {
                crate::x11_dl::probe_xtest_available()
            } else {
                false
            };
            (has_bridge, xtest)
        };
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let (has_x11_bridge, has_xtest) = (
            std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
            false,
        );

        let has_secret_service_bus = probe_dbus_secret_service_bus();
        classify_linux_capabilities(
            is_wayland,
            has_wayland_display,
            has_x11_bridge,
            has_xtest,
            has_secret_service_bus,
        )
    }

    fn has_confidential_clipboard_marker() -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            crate::x11_dl::probe_clipboard_confidential_targets()
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
    }

    fn is_secure_event_input_enabled() -> bool {
        false
    }

    fn clipboard_sequence_number() -> Option<u64> {
        None
    }

    fn local_utc_offset_seconds() -> i32 {
        query_unix_utc_offset_seconds()
    }

    fn trim_process_working_set() {
        #[cfg(all(unix, not(target_os = "macos")))]
        crate::x11_dl::trim_glibc_heap();
    }

    fn try_acquire_single_instance() -> Option<Self::SingleInstanceHandle> {
        FileSingleInstanceLock::try_acquire_default().map(LinuxSingleInstanceHandle)
    }

    fn release_single_instance(handle: &mut Self::SingleInstanceHandle) {
        handle.0.release();
    }

    fn atomic_swap_directories(a: &Path, b: &Path) -> io::Result<()> {
        if !a.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("source directory does not exist: {}", a.display()),
            ));
        }
        if !b.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("target directory does not exist: {}", b.display()),
            ));
        }
        if !a.is_dir() || !b.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "atomic_swap_directories requires both paths to be directories",
            ));
        }
        if a == b {
            return Ok(());
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        if crate::x11_dl::try_renameat2_exchange(a, b)? {
            return Ok(());
        }

        swap_directories_with_rollback(a, b)
    }

    fn show_native_confirm_dialog(
        title: &str,
        message: &str,
        confirm_label: &str,
    ) -> io::Result<bool> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            show_confirm_via_desktop_tools(title, message, confirm_label)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = (
                title,
                message,
                confirm_label,
                show_confirm_via_desktop_tools,
            );
            Ok(false)
        }
    }

    fn open_external_url(url: &str) -> Result<(), PlatformError> {
        let trimmed = url.trim();
        if !is_http_url(trimmed) {
            return Err(PlatformError::Unsupported(
                "only http and https URLs can be opened externally".to_owned(),
            ));
        }
        Command::new("xdg-open")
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
                return open_directory_with_xdg(parent);
            }
            return Err(PlatformError::Unsupported(
                "target file or directory does not exist".to_owned(),
            ));
        }
        if target.is_dir() {
            return open_directory_with_xdg(target);
        }
        let dir = target.parent().unwrap_or(target);
        open_directory_with_xdg(dir)
    }
}

#[cfg(test)]
mod tests {
    use clipboardx_model::ForegroundWindowToken;
    use clipboardx_platform_shared::{FocusBackend, WindowBackend};

    use super::*;

    #[test]
    fn linux_capabilities_and_degraded_probes_match_semantic_contract() {
        for caps in [
            classify_linux_capabilities(false, false, true, true, true),
            classify_linux_capabilities(true, true, true, false, true),
            classify_linux_capabilities(true, false, false, false, false),
        ] {
            assert!(!caps.capture_protection_supported);
            assert!(!caps.strict_os_foreground_focus);
            assert!(!caps.remember_window_on_launch);
            assert!(!caps.primary_modifier_is_command);
            assert!(caps.uses_native_tray_menu);
            assert!(!caps.prefer_semibold_for_ui_bold);
        }

        assert!(!LinuxBackend::is_foreground_target_elevated(
            ForegroundWindowToken(1)
        ));
        assert!(!LinuxBackend::set_own_window_capture_protection(true));
        assert!(!LinuxBackend::set_own_window_capture_protection(false));
    }
}
