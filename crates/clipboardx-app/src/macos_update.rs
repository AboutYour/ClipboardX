//! Coordinates macOS bundle replacement across application processes.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use clipboardx_model::UpdaterError;
use clipboardx_platform::{
    ffi::{show_update_recovery_alert, swap_app_bundles},
    try_acquire_single_instance,
};
use clipboardx_updater::macos::{
    StartupState, activate_stage, active_staged_bundle, claim_stage, deactivate_stage,
    installed_bundle, remove_claimed_stage, set_startup_state, startup_error, startup_state,
    unclaim_stage, validate_stage_path, verify_bundle,
};

pub const INSTALL_ARG: &str = "--install-macos-update";
pub const START_ARG: &str = "--start-macos-update";

pub fn handoff(
    executable: &Path,
    staged: &Path,
    version: &str,
    locale: &str,
) -> Result<(), UpdaterError> {
    validate_stage_path(&installed_bundle(executable)?, staged)?;
    claim_stage(staged)?;
    let helper = Command::new(executable)
        .arg(INSTALL_ARG)
        .arg(staged)
        .arg(version)
        .arg(locale)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(err) = helper {
        release_claim(staged);
        return Err(install_error(err));
    }
    Ok(())
}

pub fn run_installer(
    staged: Option<&OsStr>,
    version: Option<&OsStr>,
    locale: Option<&OsStr>,
) -> Result<(), UpdaterError> {
    let (Some(staged), Some(version)) = (staged, version.and_then(OsStr::to_str)) else {
        return Err(install_error("missing staged application or version"));
    };
    let executable = std::env::current_exe().map_err(install_error)?;
    let installed = installed_bundle(&executable)?;
    let staged = Path::new(staged);
    validate_stage_path(&installed, staged)?;
    if startup_state(staged)? != StartupState::Reserved {
        return Err(install_error(
            "ClipboardX update stage has already been used",
        ));
    }
    if let Some(locale) = locale.and_then(OsStr::to_str) {
        rust_i18n::set_locale(locale);
    }
    if let Err(failure) = install_and_launch(
        &installed,
        staged,
        version,
        try_acquire_single_instance,
        launch_bundle,
    ) {
        if let Some(previous) = failure.previous {
            tracing::error!(error = %failure.error, path = %previous.display(), "previous ClipboardX application retained");
            show_recovery(&failure.error, &previous);
        }
        return Err(failure.error);
    }
    Ok(())
}

struct InstallFailure {
    error: UpdaterError,
    previous: Option<PathBuf>,
}

impl From<UpdaterError> for InstallFailure {
    fn from(error: UpdaterError) -> Self {
        Self {
            error,
            previous: None,
        }
    }
}

struct LaunchFailure {
    error: UpdaterError,
    rejected: bool,
}

impl LaunchFailure {
    fn rejected(error: UpdaterError) -> Self {
        Self {
            error,
            rejected: true,
        }
    }

    fn unconfirmed(error: UpdaterError) -> Self {
        Self {
            error,
            rejected: false,
        }
    }
}

fn install_and_launch<T>(
    installed: &Path,
    staged: &Path,
    version: &str,
    mut acquire_lock: impl FnMut() -> Option<T>,
    launch: impl Fn(&Path, Option<&Path>) -> Result<(), LaunchFailure>,
) -> Result<(), InstallFailure> {
    // The old UI holds this lock until it exits. Keep it through replacement to prevent
    // another launch from opening the old installation while the helper is working.
    let Some(guard) = wait_for_instance_lock(&mut acquire_lock, Duration::from_secs(20)) else {
        release_claim(staged);
        return Err(install_error("ClipboardX did not quit before the update timeout").into());
    };
    let replace = validate_stage_path(installed, staged)
        .and_then(|()| verify_bundle(staged, version))
        .and_then(|()| activate_stage(installed, staged))
        .and_then(|installer| {
            swap_app_bundles(installed, staged).map_err(install_error)?;
            Ok(installer)
        });
    let _installer = match replace {
        Ok(installer) => installer,
        Err(err) => {
            release_claim(staged);
            drop(guard);
            relaunch_after_failure(installed, &launch);
            return Err(err.into());
        }
    };
    let verification = verify_bundle(installed, version)
        .and_then(|()| set_startup_state(staged, StartupState::Waiting));
    if let Err(err) = verification {
        restore_bundle(installed, staged, &err)?;
        cleanup_claimed_stage(installed, staged);
        drop(guard);
        relaunch_after_failure(installed, &launch);
        return Err(err.into());
    }
    drop(guard);

    if let Err(failure) = launch(installed, Some(staged)) {
        let Some(guard) = acquire_lock() else {
            return Err(retained_bundle_error(failure.error, staged));
        };
        // Recover only when launch was rejected or the new process explicitly failed before
        // opening the databases. An unknown initialization state must retain the recovery copy.
        let can_restore = match startup_state(staged) {
            Ok(StartupState::FailedBeforeData) => true,
            Ok(StartupState::Waiting) => failure.rejected,
            _ => false,
        };
        let still_active =
            active_staged_bundle(installed).is_ok_and(|active| active.as_deref() == Some(staged));
        if !can_restore || !still_active {
            return Err(retained_bundle_error(failure.error, staged));
        }
        restore_bundle(installed, staged, &failure.error)?;
        cleanup_claimed_stage(installed, staged);
        drop(guard);
        relaunch_after_failure(installed, &launch);
        return Err(failure.error.into());
    }
    cleanup_claimed_stage(installed, staged);
    Ok(())
}

fn release_claim(staged: &Path) {
    if let Err(err) = unclaim_stage(staged) {
        tracing::warn!(error = %err, "could not release staged ClipboardX update");
    }
}

fn wait_for_instance_lock<T>(
    mut acquire: impl FnMut() -> Option<T>,
    timeout: Duration,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(lock) = acquire() {
            return Some(lock);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn restore_bundle(
    installed: &Path,
    previous: &Path,
    cause: &UpdaterError,
) -> Result<(), InstallFailure> {
    swap_app_bundles(installed, previous).map_err(|err| {
        retained_bundle_error(
            install_error(format!(
                "{cause}; restoring the previous application failed: {err}"
            )),
            previous,
        )
    })?;
    if let Err(err) = deactivate_stage(installed) {
        tracing::warn!(error = %err, "could not clear the restored ClipboardX update reference");
    }
    Ok(())
}

fn launch_bundle(installed: &Path, previous: Option<&Path>) -> Result<(), LaunchFailure> {
    let mut command = Command::new("/usr/bin/open");
    command.arg("-n");
    if let Some(previous) = previous {
        let child = command
            .arg("-W")
            .arg(installed)
            .args(["--args", START_ARG])
            .arg(previous)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| LaunchFailure::rejected(install_error(err)))?;
        return wait_for_startup(child, previous);
    }
    let output = command
        .arg(installed)
        .output()
        .map_err(|err| LaunchFailure::rejected(install_error(err)))?;
    if !output.status.success() {
        return Err(LaunchFailure::rejected(install_error(format!(
            "LaunchServices could not open ClipboardX: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))));
    }
    Ok(())
}

fn wait_for_startup(mut child: Child, previous: &Path) -> Result<(), LaunchFailure> {
    const STARTUP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);
    let deadline = Instant::now() + STARTUP_CONFIRM_TIMEOUT;
    loop {
        let exited = child
            .try_wait()
            .map_err(|err| LaunchFailure::unconfirmed(install_error(err)))?;
        // Read after polling the waiter so a status written just before process exit cannot be missed.
        let phase = startup_state(previous).map_err(LaunchFailure::unconfirmed)?;
        if phase == StartupState::Ready {
            // Only stop the `/usr/bin/open -W` waiter. ClipboardX is a separate application process.
            if exited.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            return Ok(());
        }
        if let Some(status) = exited {
            let reason = startup_error(previous).unwrap_or_else(|| {
                format!("ClipboardX exited before confirming startup ({status}, {phase:?})")
            });
            let error = install_error(reason);
            return Err(if status.success() {
                LaunchFailure::unconfirmed(error)
            } else {
                LaunchFailure::rejected(error)
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(LaunchFailure::unconfirmed(install_error(format!(
                "ClipboardX did not confirm startup within {}s ({phase:?})",
                STARTUP_CONFIRM_TIMEOUT.as_secs()
            ))));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn relaunch_after_failure(
    installed: &Path,
    launch: impl Fn(&Path, Option<&Path>) -> Result<(), LaunchFailure>,
) {
    if let Err(err) = launch(installed, None) {
        tracing::error!(error = %err.error, "could not reopen ClipboardX after update failure");
    }
}

fn cleanup_claimed_stage(installed: &Path, staged: &Path) {
    if let Err(err) = remove_claimed_stage(installed, staged) {
        tracing::warn!(error = %err, "could not clean up ClipboardX update staging directory");
    }
}

fn retained_bundle_error(error: UpdaterError, previous: &Path) -> InstallFailure {
    InstallFailure {
        error,
        previous: Some(previous.to_owned()),
    }
}

fn show_recovery(error: &UpdaterError, previous: &Path) {
    let title = rust_i18n::t!("settings.about.recovery_title");
    let message = rust_i18n::t!(
        "settings.about.recovery_message",
        error = error,
        path = previous.display()
    );
    let reveal = rust_i18n::t!("settings.about.recovery_reveal");
    match show_update_recovery_alert(&title, &message, &reveal) {
        Ok(true) => match Command::new("/usr/bin/open")
            .arg("-R")
            .arg(previous)
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => {
                tracing::warn!(%status, "could not reveal previous ClipboardX application")
            }
            Err(err) => {
                tracing::warn!(error = %err, "could not reveal previous ClipboardX application")
            }
        },
        Ok(false) => {}
        Err(err) => tracing::warn!(error = %err, "could not display ClipboardX update recovery"),
    }
}

fn install_error(error: impl std::fmt::Display) -> UpdaterError {
    UpdaterError::Install(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::error::Error;
    use std::fs::{self, File};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{SystemTime, UNIX_EPOCH};

    use clipboardx_model::UpdateReleaseInfo;
    use clipboardx_updater::macos::{
        StagedBundle, discard_abandoned_downloads, record_startup_error,
    };
    use clipboardx_updater::{
        StagedUpdate, canonical_asset_signing_bytes, current_platform_key, verify_staged_file,
    };
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    struct Fixture {
        root: PathBuf,
        installed: PathBuf,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().canonicalize()?.join(format!(
                "clipboardx-macos-upgrade-{}-{stamp}-{id}",
                std::process::id()
            ));
            fs::create_dir(&root)?;
            let fixture = Self {
                installed: root.join("Renamed ClipboardX.app"),
                root,
            };
            make_bundle(&fixture.installed, "1.0.0")?;
            let release = fixture.root.join("release/ClipboardX.app");
            make_bundle(&release, "2.0.0")?;
            let zip = fixture.root.join("release.zip");
            assert!(
                Command::new("/usr/bin/ditto")
                    .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
                    .arg(&release)
                    .arg(&zip)
                    .status()?
                    .success()
            );
            Ok(fixture)
        }

        fn stage(&self) -> TestResult<Arc<StagedBundle>> {
            let zip = self.root.join("release.zip");
            let key = SigningKey::from_bytes(&[37; 32]);
            let sha256_hex = hex::encode(Sha256::digest(fs::read(&zip)?));
            let signature =
                canonical_asset_signing_bytes("2.0.0", current_platform_key(), &sha256_hex);
            let info = UpdateReleaseInfo {
                version: "2.0.0".to_owned(),
                published_at: String::new(),
                release_url: String::new(),
                notes: String::new(),
                download_url: String::new(),
                signature_hex: hex::encode(key.sign(&signature).to_bytes()),
                sha256_hex,
            };
            let StagedUpdate::MacAppBundle(staged) = verify_staged_file(
                &zip,
                &info,
                &self.root.join("downloads"),
                &hex::encode(key.verifying_key().to_bytes()),
                current_platform_key(),
                &self.executable(),
            )?
            else {
                return Err("macOS release was staged as a single executable".into());
            };
            Ok(staged)
        }

        fn executable(&self) -> PathBuf {
            self.installed.join("Contents/MacOS/ClipboardX")
        }

        fn lock(&self) -> Option<File> {
            let lock = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(self.root.join("instance.lock"))
                .ok()?;
            lock.try_lock().ok()?;
            Some(lock)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn make_bundle(bundle: &Path, version: &str) -> TestResult {
        let contents = bundle.join("Contents");
        let executable = contents.join("MacOS/ClipboardX");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::create_dir(contents.join("Resources"))?;
        fs::copy("/usr/bin/true", executable)?;
        fs::write(contents.join("Resources/version.txt"), version)?;
        fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.clipboardx.app</string>
<key>CFBundleExecutable</key><string>ClipboardX</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>v{version}</string>
</dict></plist>"#
            ),
        )?;
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(bundle)
                .status()?
                .success()
        );
        Ok(())
    }

    fn start_fixture(bundle: &Path, version: &str) -> Result<(), LaunchFailure> {
        verify_bundle(bundle, version).map_err(LaunchFailure::unconfirmed)?;
        let status = Command::new(bundle.join("Contents/MacOS/ClipboardX"))
            .status()
            .map_err(|err| LaunchFailure::rejected(install_error(err)))?;
        assert!(status.success());
        Ok(())
    }

    #[test]
    fn installs_the_signed_bundle_after_the_old_instance_releases_its_lock() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        let old = fixture
            .lock()
            .ok_or("could not acquire test application lock")?;
        let (release, quit) = mpsc::channel();
        let exiting = thread::spawn(move || {
            quit.recv_timeout(Duration::from_secs(5))?;
            drop(old);
            Ok::<_, mpsc::RecvTimeoutError>(())
        });
        let mut observed_lock = false;
        install_and_launch(
            &fixture.installed,
            staged.path(),
            "2.0.0",
            || {
                let lock = fixture.lock();
                if lock.is_none() && !observed_lock {
                    assert!(verify_bundle(&fixture.installed, "1.0.0").is_ok());
                    observed_lock = true;
                    assert!(release.send(()).is_ok());
                }
                lock
            },
            |installed, previous| {
                assert_eq!(previous, Some(staged.path()));
                assert!(fixture.lock().is_some());
                start_fixture(installed, "2.0.0")?;
                verify_bundle(staged.path(), "1.0.0").map_err(LaunchFailure::unconfirmed)?;
                set_startup_state(staged.path(), StartupState::Ready)
                    .map_err(LaunchFailure::unconfirmed)
            },
        )
        .map_err(|failure| failure.error)?;
        assert!(observed_lock);
        exiting
            .join()
            .map_err(|_| "test application failed to quit")??;
        assert_eq!(
            fs::read_to_string(fixture.installed.join("Contents/Resources/version.txt"))?,
            "2.0.0"
        );
        assert!(!staged.path().exists());
        Ok(())
    }

    #[test]
    fn reopens_the_previous_bundle_when_relaunch_fails() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        let reopened = Cell::new(false);
        let result = install_and_launch(
            &fixture.installed,
            staged.path(),
            "2.0.0",
            || fixture.lock(),
            |app, previous| {
                if previous.is_some() {
                    verify_bundle(app, "2.0.0").map_err(LaunchFailure::unconfirmed)?;
                    return Err(LaunchFailure::rejected(install_error(
                        "injected launch failure",
                    )));
                }
                start_fixture(app, "1.0.0")?;
                reopened.set(true);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(reopened.get());
        verify_bundle(&fixture.installed, "1.0.0")?;
        assert!(!staged.path().exists());
        Ok(())
    }

    #[test]
    fn leaves_the_installed_bundle_intact_when_staged_signature_is_invalid() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        fs::write(
            staged.path().join("Contents/Resources/version.txt"),
            "tampered",
        )?;
        let result = install_and_launch(
            &fixture.installed,
            staged.path(),
            "2.0.0",
            || fixture.lock(),
            |app, previous| {
                assert!(previous.is_none());
                start_fixture(app, "1.0.0")
            },
        );
        assert!(result.is_err());
        verify_bundle(&fixture.installed, "1.0.0")?;
        Ok(())
    }

    #[test]
    fn restores_the_old_bundle_after_an_accepted_launch_fails_before_opening_data() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        let reopened = Cell::new(false);
        let result = install_and_launch(
            &fixture.installed,
            staged.path(),
            "2.0.0",
            || fixture.lock(),
            |app, previous| {
                if let Some(previous) = previous {
                    set_startup_state(previous, StartupState::FailedBeforeData)
                        .map_err(LaunchFailure::unconfirmed)?;
                    return wait_for_startup(accepted_launch()?, previous);
                }
                start_fixture(app, "1.0.0")?;
                reopened.set(true);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(reopened.get());
        assert!(!staged.path().exists());
        Ok(())
    }

    #[test]
    fn retains_recovery_when_the_new_app_started_opening_data() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        let result = install_and_launch(
            &fixture.installed,
            staged.path(),
            "2.0.0",
            || fixture.lock(),
            |app, previous| {
                let previous = previous.ok_or_else(|| {
                    LaunchFailure::unconfirmed(install_error("must not relaunch the old version"))
                })?;
                let active = active_staged_bundle(app).map_err(LaunchFailure::unconfirmed)?;
                assert_eq!(active.as_deref(), Some(previous));
                set_startup_state(previous, StartupState::OpeningData)
                    .map_err(LaunchFailure::unconfirmed)?;
                record_startup_error(previous, "fixture database initialization failed")
                    .map_err(LaunchFailure::unconfirmed)?;
                wait_for_startup(accepted_launch()?, previous)
            },
        );
        let Err(failure) = result else {
            return Err("the failed update was reported as successful".into());
        };
        assert_eq!(failure.previous.as_deref(), Some(staged.path()));
        assert!(
            failure
                .error
                .to_string()
                .contains("fixture database initialization failed")
        );
        verify_bundle(&fixture.installed, "2.0.0")?;
        verify_bundle(staged.path(), "1.0.0")?;
        Ok(())
    }

    #[test]
    fn waits_for_confirmation_while_the_app_is_still_running() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        set_startup_state(staged.path(), StartupState::Waiting)?;
        let waiting_path = staged.path().to_owned();
        let app = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            set_startup_state(&waiting_path, StartupState::Ready)
        });
        let waiter = Command::new("/bin/sleep").arg("5").spawn()?;
        wait_for_startup(waiter, staged.path()).map_err(|failure| failure.error)?;
        app.join().map_err(|_| "test startup task failed")??;
        assert_eq!(startup_state(staged.path())?, StartupState::Ready);
        Ok(())
    }

    fn accepted_launch() -> Result<Child, LaunchFailure> {
        Command::new("/usr/bin/true")
            .spawn()
            .map_err(|err| LaunchFailure::rejected(install_error(err)))
    }

    #[test]
    fn discarded_download_is_removed_when_its_last_reference_goes_away() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        let path = staged.path().to_owned();
        let snapshot = Arc::clone(&staged);
        drop(staged);
        assert!(path.exists());
        drop(snapshot);
        assert!(!path.exists());
        let retry = fixture.stage()?;
        verify_bundle(retry.path(), "2.0.0")?;
        Ok(())
    }

    #[test]
    fn next_startup_reclaims_abandoned_downloads_and_keeps_claimed_stages() -> TestResult {
        let fixture = Fixture::new()?;
        let abandoned = fixture.stage()?;
        claim_stage(abandoned.path())?;
        let orphan = abandoned.path().to_owned();
        drop(abandoned);
        unclaim_stage(&orphan)?;

        let claimed = fixture.stage()?;
        claim_stage(claimed.path())?;
        let protected = claimed.path().to_owned();
        drop(claimed);
        discard_abandoned_downloads(&fixture.installed)?;
        assert!(!orphan.exists());
        assert!(protected.exists());
        Ok(())
    }

    #[test]
    fn finds_the_active_update_without_listing_the_application_parent() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        let _installer = activate_stage(&fixture.installed, staged.path())?;

        let permissions = fs::metadata(&fixture.root)?.permissions();
        fs::set_permissions(&fixture.root, fs::Permissions::from_mode(0o111))?;
        let active = active_staged_bundle(&fixture.installed);
        let listing = fs::read_dir(&fixture.root);
        fs::set_permissions(&fixture.root, permissions)?;

        assert_eq!(active?.as_deref(), Some(staged.path()));
        if let Err(err) = listing {
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        }
        Ok(())
    }

    #[test]
    fn next_startup_retries_ready_cleanup_after_the_installer_exits() -> TestResult {
        let fixture = Fixture::new()?;
        let staged = fixture.stage()?;
        claim_stage(staged.path())?;
        let installer = activate_stage(&fixture.installed, staged.path())?;
        set_startup_state(staged.path(), StartupState::Ready)?;
        let directory = staged
            .path()
            .parent()
            .ok_or("missing test stage directory")?;

        discard_abandoned_downloads(&fixture.installed)?;
        assert!(directory.exists());

        drop(installer);
        fs::remove_file(staged.path().join("Contents/Info.plist"))?;
        discard_abandoned_downloads(&fixture.installed)?;
        assert!(!directory.exists());
        assert!(active_staged_bundle(&fixture.installed)?.is_none());
        Ok(())
    }
}
