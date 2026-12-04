//! Unconditional, zero-`#[cfg]` cross-platform update lifecycle facade.
//!
//! Coordinates strategy detection, detached helper CLI dispatch, startup transaction
//! confirmation / recovery notice handoff, and atomic update application across Windows,
//! macOS `.app` bundles, Linux AppImage, and read-only/sandboxed installations.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clipboardx_model::{SelfUpdateStrategy, UpdaterError};
use serde::{Deserialize, Serialize};

#[cfg(not(target_os = "macos"))]
use crate::installer::cleanup_stale_backup;
use crate::installer::{StagedUpdate, apply_atomic_binary_replacement, is_directory_writable};
use crate::macos_bundle;

const RECOVERY_NOTICE_FILE: &str = "update-recovery.json";

/// Standardized cross-platform outcome returned by [`apply_staged_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateApplyOutcome {
    /// New executable or AppImage replaced atomically and relaunched; current process should exit.
    Relaunched,
    /// New executable or AppImage replaced atomically, but spawning the new process failed;
    /// UI should prompt the user to reopen ClipboardX manually.
    AppliedManualRestartRequired,
    /// Handed off to a detached installer helper (macOS `.app` bundle transaction or Windows MSI);
    /// current process should exit immediately to release the single-instance lock.
    HandoffToHelper,
    /// Current environment is read-only or sandboxed (`SelfUpdateStrategy::ExternalManual`);
    /// opened the official release page in the OS browser for manual update.
    OpenedExternalDownload { release_url: String },
}

impl UpdateApplyOutcome {
    /// Returns `true` when the current process should initiate a graceful exit so the
    /// replacement binary or detached installer helper can take over.
    pub const fn should_exit_current_process(&self) -> bool {
        matches!(self, Self::Relaunched | Self::HandoffToHelper)
    }
}

/// Persistent recovery notice recorded when a failed update could not safely roll back
/// because the new version had already started opening user databases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRecoveryNotice {
    pub error_message: String,
    pub retained_previous_path: PathBuf,
}

impl UpdateRecoveryNotice {
    /// Reveals the retained previous application copy inside the OS file manager.
    pub fn reveal_retained_backup(&self) -> Result<(), UpdaterError> {
        clipboardx_platform::reveal_file_in_os(&self.retained_previous_path.to_string_lossy())
            .map_err(|err| UpdaterError::Install(err.to_string()))
    }
}

/// Detects the active self-update installation strategy for the currently running executable.
pub fn detect_self_update_strategy() -> SelfUpdateStrategy {
    let Ok(current_exe) = std::env::current_exe() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    detect_self_update_strategy_for(&current_exe)
}

/// Detects the self-update installation strategy for a specific executable path.
pub fn detect_self_update_strategy_for(exe_path: &Path) -> SelfUpdateStrategy {
    #[cfg(target_os = "windows")]
    {
        detect_windows_strategy(exe_path)
    }
    #[cfg(target_os = "macos")]
    {
        detect_macos_strategy(exe_path)
    }
    #[cfg(target_os = "linux")]
    {
        let flatpak_info_exists = Path::new("/.flatpak-info").exists();
        let flatpak_id = std::env::var_os("FLATPAK_ID");
        let snap = std::env::var_os("SNAP");
        let appimage = std::env::var_os("APPIMAGE").map(PathBuf::from);
        detect_linux_strategy(
            exe_path,
            flatpak_info_exists,
            flatpak_id.as_deref(),
            snap.as_deref(),
            appimage.as_deref(),
        )
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = exe_path;
        SelfUpdateStrategy::ExternalManual
    }
}

#[cfg(any(target_os = "windows", test))]
fn detect_windows_strategy(exe_path: &Path) -> SelfUpdateStrategy {
    let Some(parent) = exe_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_directory_writable(parent) {
        SelfUpdateStrategy::AtomicBinarySwap
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_strategy(exe_path: &Path) -> SelfUpdateStrategy {
    if macos_bundle::is_app_translocated(exe_path) {
        return SelfUpdateStrategy::ExternalManual;
    }
    let Ok(bundle) = macos_bundle::installed_bundle(exe_path) else {
        return SelfUpdateStrategy::ExternalManual;
    };
    detect_macos_bundle_strategy(&bundle)
}

#[cfg(any(target_os = "macos", test))]
fn detect_macos_bundle_strategy(bundle_path: &Path) -> SelfUpdateStrategy {
    if macos_bundle::is_app_translocated(bundle_path) {
        return SelfUpdateStrategy::ExternalManual;
    }
    let Some(parent) = bundle_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_directory_writable(parent) {
        SelfUpdateStrategy::MacOsAppBundleTransaction
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

#[cfg(any(target_os = "linux", test))]
fn detect_linux_strategy(
    exe_path: &Path,
    flatpak_info_exists: bool,
    flatpak_id: Option<&std::ffi::OsStr>,
    snap: Option<&std::ffi::OsStr>,
    appimage: Option<&Path>,
) -> SelfUpdateStrategy {
    let has_non_empty = |val: Option<&std::ffi::OsStr>| val.is_some_and(|v| !v.is_empty());
    if flatpak_info_exists || has_non_empty(flatpak_id) || has_non_empty(snap) {
        return SelfUpdateStrategy::ExternalManual;
    }

    if let Some(appimage_path) = appimage.filter(|p| !p.as_os_str().is_empty()) {
        return if is_writable_appimage_target(appimage_path) {
            SelfUpdateStrategy::LinuxAppImageSwap
        } else {
            SelfUpdateStrategy::ExternalManual
        };
    }

    // Never attempt to overwrite an extracted binary inside a read-only AppImage FUSE mount.
    if exe_path.to_string_lossy().contains("/.mount_") {
        return SelfUpdateStrategy::ExternalManual;
    }

    let Some(parent) = exe_path.parent() else {
        return SelfUpdateStrategy::ExternalManual;
    };
    if is_directory_writable(parent) {
        SelfUpdateStrategy::AtomicBinarySwap
    } else {
        SelfUpdateStrategy::ExternalManual
    }
}

#[cfg(any(target_os = "linux", test))]
fn is_writable_appimage_target(appimage_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(appimage_path) else {
        return false;
    };
    if !meta.is_file() || meta.permissions().readonly() {
        return false;
    }
    appimage_path.parent().is_some_and(is_directory_writable)
}

/// Intercepts internal updater helper CLI arguments (such as macOS `--install-macos-update`)
/// before single-instance lock acquisition.
///
/// - Returns `Some(exit_code)` if the current process was spawned as an internal update helper;
///   the caller must exit immediately with that code.
/// - Returns `None` for normal application launches.
pub fn handle_updater_cli_args(args: &[String]) -> Option<ExitCode> {
    let parsed = macos_bundle::parse_install_cli_args(args)?;

    #[cfg(target_os = "macos")]
    {
        let staged = parsed.staged.as_deref().map(std::ffi::OsStr::new);
        let version = parsed.version.as_deref().map(std::ffi::OsStr::new);
        let locale = parsed.locale.as_deref().map(std::ffi::OsStr::new);
        match macos_bundle::run_installer(staged, version, locale, parsed.data_dir.as_deref()) {
            Ok(()) => Some(ExitCode::SUCCESS),
            Err(err) => {
                tracing::error!(error = %err, "ClipboardX application update failed");
                Some(ExitCode::FAILURE)
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = parsed;
        tracing::error!("macOS bundle installer helper invoked on non-macOS platform");
        Some(ExitCode::FAILURE)
    }
}

/// Cross-platform RAII startup session guard returned by [`begin_startup_session`].
///
/// Manages post-update backup cleanup, macOS startup-confirmation handoff (`OpeningData` ->
/// `Ready` / `FailedBeforeData`), crash-recovery notices, and safe abort signaling without
/// exposing any `#[cfg(target_os)]` branches to callers.
pub struct UpdateStartupGuard {
    data_dir: PathBuf,
    recovery_notice: Option<UpdateRecoveryNotice>,
    abort_startup: bool,
    finalized: bool,
    #[cfg(target_os = "macos")]
    previous_bundle: Option<PathBuf>,
}

impl UpdateStartupGuard {
    /// Returns `true` when the process was invoked with a forged or mismatched update startup
    /// handoff argument and must abort startup immediately.
    pub const fn should_abort_startup(&self) -> bool {
        self.abort_startup
    }

    /// Marks the boundary right before opening encrypted databases and running schema migrations.
    ///
    /// On macOS this transitions the active update transaction to `StartupState::OpeningData`,
    /// preventing automatic rollback after database migrations have started.
    pub fn mark_opening_data(&mut self) -> Result<(), UpdaterError> {
        if self.abort_startup {
            return Err(UpdaterError::Install(
                "invalid ClipboardX update startup request".to_owned(),
            ));
        }
        #[cfg(target_os = "macos")]
        if let Some(previous) = self.previous_bundle.as_deref() {
            macos_bundle::set_startup_state(previous, macos_bundle::StartupState::OpeningData)?;
        }
        Ok(())
    }

    /// Confirms that the desktop UI and core runtime finished initializing cleanly.
    ///
    /// On macOS this writes `StartupState::Ready` so the detached installer helper can finish
    /// cleanup and exit cleanly.
    pub fn confirm_startup_ready(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        #[cfg(target_os = "macos")]
        if let Some(previous) = self.previous_bundle.as_deref()
            && let Err(err) =
                macos_bundle::set_startup_state(previous, macos_bundle::StartupState::Ready)
        {
            tracing::error!(error = %err, "could not confirm ClipboardX upgrade startup");
        }
    }

    /// Reports a fatal startup error so an active macOS update transaction can either roll back
    /// safely (if databases have not yet been opened) or retain the recovery copy with diagnostics.
    pub fn mark_startup_failed(&mut self, reason: &str) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        #[cfg(target_os = "macos")]
        if let Some(previous) = self.previous_bundle.as_deref() {
            if let Err(err) = macos_bundle::record_startup_error(previous, reason) {
                tracing::warn!(error = %err, "could not record ClipboardX startup error");
            }
            if matches!(
                macos_bundle::startup_state(previous),
                Ok(macos_bundle::StartupState::Waiting)
            ) && let Err(err) = macos_bundle::set_startup_state(
                previous,
                macos_bundle::StartupState::FailedBeforeData,
            ) {
                tracing::error!(error = %err, "could not report ClipboardX startup failure");
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
        }
    }

    /// Consumes any pending crash-recovery notice recorded by a previous failed update,
    /// clearing the persisted marker file so it is shown only once.
    pub fn take_recovery_notice(&mut self) -> Option<UpdateRecoveryNotice> {
        let notice = self.recovery_notice.take()?;
        let _ = fs::remove_file(recovery_notice_path(&self.data_dir));
        Some(notice)
    }
}

impl Drop for UpdateStartupGuard {
    fn drop(&mut self) {
        if !self.finalized && !self.abort_startup {
            self.mark_startup_failed("ClipboardX exited unexpectedly before confirming startup");
        }
    }
}

/// Initializes the updater startup session right after single-instance lock acquisition:
///
/// - Windows / Linux: cleans up leftover `.old` executable and AppImage backups.
/// - macOS: reclaims abandoned download stages and dangling `active` symlinks, discovers any
///   in-flight bundle replacement transaction, and validates `--start-macos-update` arguments.
/// - All platforms: loads any persisted crash-recovery notice from `data_dir`.
pub fn begin_startup_session(data_dir: &Path) -> UpdateStartupGuard {
    let recovery_notice = load_recovery_notice(data_dir);

    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(current_exe) = std::env::current_exe() {
            cleanup_stale_backup(&current_exe);
        }
        #[cfg(target_os = "linux")]
        if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) {
            cleanup_stale_backup(Path::new(&appimage));
        }

        UpdateStartupGuard {
            data_dir: data_dir.to_path_buf(),
            recovery_notice,
            abort_startup: false,
            finalized: false,
        }
    }

    #[cfg(target_os = "macos")]
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        let requested_stage = macos_bundle::parse_start_cli_arg(&args);

        let installed = std::env::current_exe()
            .ok()
            .and_then(|exe| macos_bundle::installed_bundle(&exe).ok());

        if let Some(installed) = installed.as_deref()
            && let Err(err) = macos_bundle::discard_abandoned_downloads(installed)
        {
            tracing::warn!(error = %err, "could not check for abandoned ClipboardX updates");
        }

        let previous_bundle = installed.as_deref().and_then(|installed| {
            match macos_bundle::active_staged_bundle(installed) {
                Ok(staged) => staged.filter(|staged| {
                    matches!(
                        macos_bundle::startup_state(staged),
                        Ok(macos_bundle::StartupState::Waiting
                            | macos_bundle::StartupState::OpeningData
                            | macos_bundle::StartupState::FailedBeforeData)
                    )
                }),
                Err(err) => {
                    tracing::warn!(error = %err, "could not locate the active ClipboardX update");
                    None
                }
            }
        });

        let abort_startup = requested_stage.is_some() && requested_stage != previous_bundle;
        if abort_startup {
            tracing::error!("invalid ClipboardX update startup request");
        }

        UpdateStartupGuard {
            data_dir: data_dir.to_path_buf(),
            recovery_notice,
            abort_startup,
            finalized: false,
            previous_bundle,
        }
    }
}

/// Applies an opaque, verified [`StagedUpdate`] using the detected cross-platform strategy:
///
/// - Windows: launches `.msi` installers or atomically swaps the portable executable and relaunches.
/// - macOS: hands off to the detached `.app` bundle transaction helper.
/// - Linux AppImage: atomically swaps `$APPIMAGE` (preserving executable permissions) and relaunches.
/// - Linux user-writable binary: atomically swaps the current executable and relaunches.
/// - Read-only / sandboxed (`ExternalManual`): opens the release webpage for manual download.
pub fn apply_staged_update(
    staged: StagedUpdate,
    data_dir: &Path,
) -> Result<UpdateApplyOutcome, UpdaterError> {
    let current_exe =
        std::env::current_exe().map_err(|err| UpdaterError::Install(err.to_string()))?;
    let strategy = detect_self_update_strategy_for(&current_exe);
    let appimage_override = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    apply_staged_update_with(
        staged,
        data_dir,
        &current_exe,
        strategy,
        appimage_override.as_deref(),
        spawn_relaunch_process,
        |url| {
            clipboardx_platform::open_external_url(url)
                .map_err(|err| UpdaterError::Install(err.to_string()))
        },
    )
}

fn apply_staged_update_with(
    staged: StagedUpdate,
    data_dir: &Path,
    current_exe: &Path,
    strategy: SelfUpdateStrategy,
    appimage_path: Option<&Path>,
    relaunch: impl Fn(&Path) -> bool,
    open_url: impl Fn(&str) -> Result<(), UpdaterError>,
) -> Result<UpdateApplyOutcome, UpdaterError> {
    match strategy {
        SelfUpdateStrategy::ExternalManual => {
            let release_url = staged.release_url().trim().to_owned();
            if release_url.is_empty() {
                return Err(UpdaterError::Install(
                    "current installation is read-only and no release URL is available".to_owned(),
                ));
            }
            open_url(&release_url)?;
            Ok(UpdateApplyOutcome::OpenedExternalDownload { release_url })
        }
        SelfUpdateStrategy::MacOsAppBundleTransaction => {
            #[cfg(target_os = "macos")]
            {
                let bundle = staged.macos_bundle().ok_or_else(|| {
                    UpdaterError::Install(
                        "staged update does not contain a macOS .app bundle".to_owned(),
                    )
                })?;
                let locale = staged.locale().unwrap_or("en-US");
                macos_bundle::handoff(
                    current_exe,
                    bundle.path(),
                    staged.version(),
                    locale,
                    Some(data_dir),
                )?;
                Ok(UpdateApplyOutcome::HandoffToHelper)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (staged, data_dir, current_exe);
                Err(UpdaterError::Install(
                    "macOS bundle update transaction is only supported on macOS".to_owned(),
                ))
            }
        }
        SelfUpdateStrategy::LinuxAppImageSwap => {
            let target_appimage = appimage_path
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| {
                    UpdaterError::Install(
                        "APPIMAGE environment variable is missing for AppImage update".to_owned(),
                    )
                })?;
            let staged_binary = staged.executable_path().ok_or_else(|| {
                UpdaterError::Install("staged update is missing AppImage binary payload".to_owned())
            })?;
            apply_atomic_binary_replacement(staged_binary, target_appimage)?;
            if relaunch(target_appimage) {
                Ok(UpdateApplyOutcome::Relaunched)
            } else {
                Ok(UpdateApplyOutcome::AppliedManualRestartRequired)
            }
        }
        SelfUpdateStrategy::AtomicBinarySwap => {
            let _ = data_dir;
            let staged_binary = staged.executable_path().ok_or_else(|| {
                UpdaterError::Install("staged update is missing executable payload".to_owned())
            })?;
            #[cfg(target_os = "windows")]
            if is_windows_msi_installer(staged_binary) {
                launch_windows_msi_installer(staged_binary)?;
                return Ok(UpdateApplyOutcome::HandoffToHelper);
            }
            apply_atomic_binary_replacement(staged_binary, current_exe)?;
            if relaunch(current_exe) {
                Ok(UpdateApplyOutcome::Relaunched)
            } else {
                Ok(UpdateApplyOutcome::AppliedManualRestartRequired)
            }
        }
    }
}

fn spawn_relaunch_process(target: &Path) -> bool {
    Command::new(target).spawn().is_ok()
}

#[cfg(target_os = "windows")]
fn is_windows_msi_installer(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
}

#[cfg(target_os = "windows")]
fn launch_windows_msi_installer(msi_path: &Path) -> Result<(), UpdaterError> {
    Command::new("msiexec")
        .arg("/i")
        .arg(msi_path)
        .spawn()
        .map_err(|err| UpdaterError::Install(format!("failed to launch MSI installer: {err}")))?;
    Ok(())
}

fn recovery_notice_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RECOVERY_NOTICE_FILE)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn persist_recovery_notice(data_dir: &Path, error_message: &str, previous_path: &Path) {
    if let Err(err) = fs::create_dir_all(data_dir) {
        tracing::warn!(error = %err, "could not create data directory for update recovery notice");
        return;
    }
    let notice = UpdateRecoveryNotice {
        error_message: error_message.to_owned(),
        retained_previous_path: previous_path.to_path_buf(),
    };
    let Ok(json) = serde_json::to_vec_pretty(&notice) else {
        return;
    };
    if let Err(err) = fs::write(recovery_notice_path(data_dir), json) {
        tracing::warn!(error = %err, "could not persist update recovery notice");
    }
}

fn load_recovery_notice(data_dir: &Path) -> Option<UpdateRecoveryNotice> {
    let path = recovery_notice_path(data_dir);
    let raw = fs::read(&path).ok()?;
    match serde_json::from_slice::<UpdateRecoveryNotice>(&raw) {
        Ok(notice) => Some(notice),
        Err(err) => {
            tracing::warn!(error = %err, "discarding malformed update recovery notice");
            let _ = fs::remove_file(path);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "clipboardx-lifecycle-{tag}-{}-{stamp}-{id}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn detects_linux_sandbox_appimage_and_writable_strategies() {
        let root = temp_test_dir("linux-strategy");
        let appimage = root.join("ClipboardX.AppImage");
        let exe = root.join("clipboardx-app");
        let _ = fs::write(&appimage, b"appimage");
        let _ = fs::write(&exe, b"bin");

        // Flatpak file or env -> ExternalManual.
        assert_eq!(
            detect_linux_strategy(&exe, true, None, None, Some(&appimage)),
            SelfUpdateStrategy::ExternalManual
        );
        assert_eq!(
            detect_linux_strategy(
                &exe,
                false,
                Some(OsStr::new("dev.clipboardx.app")),
                None,
                Some(&appimage)
            ),
            SelfUpdateStrategy::ExternalManual
        );
        // Snap env -> ExternalManual.
        assert_eq!(
            detect_linux_strategy(
                &exe,
                false,
                None,
                Some(OsStr::new("/snap/clipboardx/current")),
                Some(&appimage)
            ),
            SelfUpdateStrategy::ExternalManual
        );
        // Writable AppImage -> LinuxAppImageSwap.
        assert_eq!(
            detect_linux_strategy(&exe, false, None, None, Some(&appimage)),
            SelfUpdateStrategy::LinuxAppImageSwap
        );
        // Missing/nonexistent AppImage target -> ExternalManual.
        let missing_appimage = root.join("missing.AppImage");
        assert_eq!(
            detect_linux_strategy(&exe, false, None, None, Some(&missing_appimage)),
            SelfUpdateStrategy::ExternalManual
        );
        // Mounted AppImage without APPIMAGE env -> ExternalManual.
        assert_eq!(
            detect_linux_strategy(
                Path::new("/tmp/.mount_Clipbo1234/usr/bin/clipboardx-app"),
                false,
                None,
                None,
                None
            ),
            SelfUpdateStrategy::ExternalManual
        );
        // Normal writable user binary -> AtomicBinarySwap.
        assert_eq!(
            detect_linux_strategy(&exe, false, None, None, None),
            SelfUpdateStrategy::AtomicBinarySwap
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_macos_translocation_and_windows_writable_strategies() {
        let root = temp_test_dir("macos-win-strategy");
        let bundle = root.join("ClipboardX.app");
        let _ = fs::create_dir_all(&bundle);

        assert_eq!(
            detect_macos_bundle_strategy(&bundle),
            SelfUpdateStrategy::MacOsAppBundleTransaction
        );
        assert_eq!(
            detect_macos_bundle_strategy(Path::new(
                "/private/var/folders/aa/bb/T/AppTranslocation/UUID/d/ClipboardX.app"
            )),
            SelfUpdateStrategy::ExternalManual
        );

        let exe = root.join("ClipboardX.exe");
        let _ = fs::write(&exe, b"exe");
        assert_eq!(
            detect_windows_strategy(&exe),
            SelfUpdateStrategy::AtomicBinarySwap
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_session_loads_and_consumes_recovery_notice_once() {
        let data_dir = temp_test_dir("recovery");
        let retained = data_dir.join("PreviousClipboardX.app");
        persist_recovery_notice(&data_dir, "migration failed", &retained);

        let mut guard = begin_startup_session(&data_dir);
        assert!(!guard.should_abort_startup());
        assert!(guard.mark_opening_data().is_ok());

        let notice = guard.take_recovery_notice();
        assert_eq!(
            notice,
            Some(UpdateRecoveryNotice {
                error_message: "migration failed".to_owned(),
                retained_previous_path: retained,
            })
        );
        // Second call returns None and marker file is removed.
        assert!(guard.take_recovery_notice().is_none());
        assert!(!recovery_notice_path(&data_dir).exists());

        guard.confirm_startup_ready();
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn handle_updater_cli_args_ignores_normal_startup() {
        let normal = vec!["ClipboardX".to_owned(), "--minimized".to_owned()];
        assert!(handle_updater_cli_args(&normal).is_none());
    }

    #[test]
    fn apply_staged_update_handles_appimage_swap_atomic_swap_and_external_manual() {
        let root = temp_test_dir("apply");
        let data_dir = root.join("data");
        let _ = fs::create_dir_all(&data_dir);

        // 1. Linux AppImage atomic swap targets `$APPIMAGE` rather than `current_exe`.
        let staged_ai = root.join("staged.AppImage");
        let target_ai = root.join("ClipboardX.AppImage");
        let fake_mount_exe = root.join("mount-exe");
        let _ = fs::write(&staged_ai, b"NEW-APPIMAGE-V2");
        let _ = fs::write(&target_ai, b"OLD-APPIMAGE-V1");
        let _ = fs::write(&fake_mount_exe, b"MOUNTED-INNER");

        let relaunched_target = RefCell::new(None::<PathBuf>);
        let staged_update = StagedUpdate::from_executable_for_test(
            "0.7.0",
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0",
            staged_ai,
        );
        let outcome = apply_staged_update_with(
            staged_update,
            &data_dir,
            &fake_mount_exe,
            SelfUpdateStrategy::LinuxAppImageSwap,
            Some(&target_ai),
            |p| {
                *relaunched_target.borrow_mut() = Some(p.to_path_buf());
                true
            },
            |_| Ok(()),
        );
        assert_eq!(outcome.ok(), Some(UpdateApplyOutcome::Relaunched));
        assert_eq!(
            relaunched_target.borrow().as_deref(),
            Some(target_ai.as_path())
        );
        assert_eq!(
            fs::read(&target_ai).ok().as_deref(),
            Some(b"NEW-APPIMAGE-V2".as_slice())
        );
        assert_eq!(
            fs::read(&fake_mount_exe).ok().as_deref(),
            Some(b"MOUNTED-INNER".as_slice())
        );

        // 2. Atomic binary swap when relaunch fails returns AppliedManualRestartRequired.
        let staged_bin = root.join("staged-bin");
        let target_bin = root.join("clipboardx-app");
        let _ = fs::write(&staged_bin, b"NEW-BIN");
        let _ = fs::write(&target_bin, b"OLD-BIN");
        let staged_update = StagedUpdate::from_executable_for_test(
            "0.7.0",
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0",
            staged_bin,
        );
        let outcome = apply_staged_update_with(
            staged_update,
            &data_dir,
            &target_bin,
            SelfUpdateStrategy::AtomicBinarySwap,
            None,
            |_| false,
            |_| Ok(()),
        );
        assert_eq!(
            outcome.ok(),
            Some(UpdateApplyOutcome::AppliedManualRestartRequired)
        );
        assert_eq!(
            fs::read(&target_bin).ok().as_deref(),
            Some(b"NEW-BIN".as_slice())
        );

        // 3. ExternalManual opens release page instead of touching filesystem.
        let opened = RefCell::new(String::new());
        let staged_readonly = StagedUpdate::from_executable_for_test(
            "0.7.0",
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0",
            root.join("unused"),
        );
        let outcome = apply_staged_update_with(
            staged_readonly,
            &data_dir,
            &target_bin,
            SelfUpdateStrategy::ExternalManual,
            None,
            |_| true,
            |url| {
                *opened.borrow_mut() = url.to_owned();
                Ok(())
            },
        );
        assert_eq!(
            outcome.ok(),
            Some(UpdateApplyOutcome::OpenedExternalDownload {
                release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0".to_owned(),
            })
        );
        assert_eq!(
            opened.borrow().as_str(),
            "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
