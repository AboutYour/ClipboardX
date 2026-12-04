//! Staging and validation for signed macOS application bundles.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use clipboardx_model::UpdaterError;
use sha2::{Digest, Sha256};

const APP_NAME: &str = "ClipboardX.app";
const BUNDLE_ID: &str = "dev.clipboardx.app";
const STAGE_PREFIX: &str = ".clipboardx-update-";
const STARTUP_STATE: &str = "startup-state";
const STARTUP_ERROR: &str = "startup-error";
const INSTALLER_LOCK: &str = "installer.lock";

#[derive(Debug, PartialEq, Eq)]
pub struct StagedBundle(PathBuf);

impl StagedBundle {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagedBundle {
    fn drop(&mut self) {
        if let Some(directory) = self.0.parent()
            && let Err(err) = discard_unclaimed(directory)
        {
            tracing::warn!(error = %err, "could not discard staged ClipboardX application");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupState {
    Reserved,
    Waiting,
    OpeningData,
    Ready,
    FailedBeforeData,
}

impl StartupState {
    fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Reserved => b"reserved",
            Self::Waiting => b"waiting",
            Self::OpeningData => b"opening-data",
            Self::Ready => b"ready",
            Self::FailedBeforeData => b"failed-before-data",
        }
    }
}

pub fn installed_bundle(current_exe: &Path) -> Result<PathBuf, UpdaterError> {
    let executable = fs::canonicalize(current_exe).map_err(install_error)?;
    let bundle = executable
        .parent()
        .filter(|directory| directory.ends_with("Contents/MacOS"))
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|directory| directory.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| install_error("macOS updates require an installed .app bundle"))?;
    Ok(bundle.to_owned())
}

pub(crate) fn stage_bundle(
    archive: &Path,
    current_exe: &Path,
    version: &str,
) -> Result<Arc<StagedBundle>, UpdaterError> {
    let bundle = installed_bundle(current_exe)?;
    let parent = bundle
        .parent()
        .ok_or_else(|| install_error("missing application directory"))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(install_error)?
        .as_nanos();
    let stage = parent.join(format!(
        "{}{}-{stamp}",
        stage_prefix(&bundle),
        std::process::id()
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(install_error)?;
    let app = stage.join(APP_NAME);
    // The caller verified the archive signature and hash. Use the same archive format as CI
    // so executable permissions and macOS metadata survive extraction.
    let result = run_tool(
        Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(archive)
            .arg(&stage),
    )
    .and_then(|_| verify_bundle(&app, version));
    if let Err(err) = result {
        let _ = fs::remove_dir_all(&stage);
        return Err(err);
    }
    Ok(Arc::new(StagedBundle(app)))
}

pub fn validate_stage_path(installed: &Path, staged: &Path) -> Result<(), UpdaterError> {
    let prefix = stage_prefix(installed);
    let stage = staged.parent().filter(|dir| {
        dir.parent() == installed.parent()
            && dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
    });
    if staged.file_name().is_none_or(|name| name != APP_NAME)
        || stage.is_none_or(|dir| !is_real_directory(dir))
        || !is_real_directory(staged)
    {
        return Err(install_error("invalid macOS update staging path"));
    }
    Ok(())
}

/// Reclaims abandoned downloads and finished updates no longer owned by a live installer.
pub fn discard_abandoned_downloads(installed: &Path) -> Result<(), UpdaterError> {
    for stage in installation_stages(installed)? {
        let staged = stage.join(APP_NAME);
        let result = if matches!(startup_state(&staged), Ok(StartupState::Ready)) {
            discard_confirmed(&stage)
        } else {
            discard_unclaimed(&stage)
        };
        if let Err(err) = result {
            tracing::warn!(error = %err, "could not discard abandoned ClipboardX update");
        }
    }
    Ok(())
}

/// Publishes the stage the installed app must consult before opening its database. The installer
/// holds the returned lock until it has consumed the startup result and finished cleanup.
pub fn activate_stage(installed: &Path, staged: &Path) -> Result<fs::File, UpdaterError> {
    validate_stage_path(installed, staged)?;
    if startup_state(staged)? != StartupState::Reserved {
        return Err(install_error("ClipboardX update stage is not reserved"));
    }
    let directory = stage_directory(staged)?;
    let lock = open_installer_lock(directory).map_err(install_error)?;
    lock.try_lock().map_err(install_error)?;
    let name = directory
        .file_name()
        .ok_or_else(|| install_error("missing update stage name"))?;
    let temporary = directory.join("activation-link");
    let active = active_link(installed)?;
    symlink(name, &temporary).map_err(install_error)?;
    if let Err(err) = fs::rename(&temporary, active) {
        let _ = fs::remove_file(temporary);
        return Err(install_error(err));
    }
    Ok(lock)
}

/// Resolves the single active installation transaction without enumerating the parent directory.
pub fn active_staged_bundle(installed: &Path) -> Result<Option<PathBuf>, UpdaterError> {
    let link = active_link(installed)?;
    let name = match fs::read_link(&link) {
        Ok(name) => name,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(install_error(err)),
    };
    if name.components().count() != 1
        || name
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !name.starts_with(&stage_prefix(installed)))
    {
        return Err(install_error("invalid active ClipboardX update reference"));
    }
    let staged = link.with_file_name(name).join(APP_NAME);
    match fs::symlink_metadata(stage_directory(&staged)?) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(install_error(err)),
        Ok(_) => validate_stage_path(installed, &staged)?,
    }
    Ok(Some(staged))
}

/// Clears the transaction reference after restoring the previous application. The caller holds
/// the single-instance lock so another installer cannot publish an update at the same time.
pub fn deactivate_stage(installed: &Path) -> Result<(), UpdaterError> {
    match fs::remove_file(active_link(installed)?) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(install_error(err)),
    }
}

pub fn claim_stage(staged: &Path) -> Result<(), UpdaterError> {
    let state = state_path(staged)?;
    let mut file = fs::File::create_new(&state).map_err(install_error)?;
    if let Err(err) = file.write_all(StartupState::Reserved.as_bytes()) {
        let _ = fs::remove_file(state);
        return Err(install_error(err));
    }
    Ok(())
}

pub fn unclaim_stage(staged: &Path) -> Result<(), UpdaterError> {
    fs::remove_file(state_path(staged)?).map_err(install_error)
}

pub fn startup_state(staged: &Path) -> Result<StartupState, UpdaterError> {
    let raw = fs::read(state_path(staged)?).map_err(install_error)?;
    match raw.as_slice() {
        b"reserved" => Ok(StartupState::Reserved),
        b"waiting" => Ok(StartupState::Waiting),
        b"opening-data" => Ok(StartupState::OpeningData),
        b"ready" => Ok(StartupState::Ready),
        b"failed-before-data" => Ok(StartupState::FailedBeforeData),
        _ => Err(install_error("invalid ClipboardX update startup state")),
    }
}

pub fn record_startup_error(staged: &Path, message: &str) -> Result<(), UpdaterError> {
    fs::write(stage_directory(staged)?.join(STARTUP_ERROR), message).map_err(install_error)
}

pub fn startup_error(staged: &Path) -> Option<String> {
    fs::read_to_string(staged.parent()?.join(STARTUP_ERROR)).ok()
}

pub fn set_startup_state(staged: &Path, status: StartupState) -> Result<(), UpdaterError> {
    let state = state_path(staged)?;
    let tmp = state.with_extension("tmp");
    fs::write(&tmp, status.as_bytes()).map_err(install_error)?;
    fs::rename(tmp, state).map_err(install_error)
}

/// Checks the signed bundle and the version advertised by the release manifest.
pub fn verify_bundle(bundle: &Path, version: &str) -> Result<(), UpdaterError> {
    if !is_real_directory(bundle) {
        return Err(install_error(
            "update does not contain a ClipboardX app bundle",
        ));
    }
    let info = bundle.join("Contents/Info.plist");
    let id = plist_value(&info, "CFBundleIdentifier")?;
    let actual = plist_value(&info, "CFBundleShortVersionString")?;
    if id != BUNDLE_ID
        || actual.trim_start_matches(['v', 'V']) != version.trim_start_matches(['v', 'V'])
    {
        return Err(install_error(
            "macOS update bundle identifier or version does not match",
        ));
    }
    run_tool(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(bundle),
    )?;
    Ok(())
}

/// Removes a claimed stage after successful startup or after restoring the previous application.
pub fn remove_claimed_stage(installed: &Path, staged: &Path) -> Result<(), UpdaterError> {
    validate_stage_path(installed, staged)?;
    startup_state(staged)?;
    if plist_value(&staged.join("Contents/Info.plist"), "CFBundleIdentifier")? != BUNDLE_ID {
        return Err(install_error(
            "previous application bundle identifier does not match",
        ));
    }
    fs::remove_dir_all(stage_directory(staged)?).map_err(install_error)?;
    let _ = deactivate_stage(installed);
    Ok(())
}

fn state_path(staged: &Path) -> Result<PathBuf, UpdaterError> {
    Ok(stage_directory(staged)?.join(STARTUP_STATE))
}

fn stage_directory(staged: &Path) -> Result<&Path, UpdaterError> {
    staged
        .parent()
        .ok_or_else(|| install_error("missing update staging directory"))
}

fn stage_prefix(installed: &Path) -> String {
    let digest = Sha256::digest(installed.as_os_str().as_bytes());
    format!("{STAGE_PREFIX}{}-", hex::encode(&digest[..12]))
}

fn active_link(installed: &Path) -> Result<PathBuf, UpdaterError> {
    let parent = installed
        .parent()
        .ok_or_else(|| install_error("missing application directory"))?;
    Ok(parent.join(format!("{}active", stage_prefix(installed))))
}

fn installation_stages(installed: &Path) -> Result<Vec<PathBuf>, UpdaterError> {
    let parent = installed
        .parent()
        .ok_or_else(|| install_error("missing application directory"))?;
    let prefix = stage_prefix(installed);
    let mut directories = Vec::new();
    for entry in fs::read_dir(parent).map_err(install_error)? {
        let entry = entry.map_err(install_error)?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
            && entry.file_type().map_err(install_error)?.is_dir()
        {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}

fn discard_unclaimed(directory: &Path) -> io::Result<()> {
    if !is_real_directory(directory) {
        return Ok(());
    }
    match fs::symlink_metadata(directory.join(STARTUP_STATE)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::remove_dir_all(directory),
        Ok(_) => Ok(()),
        Err(err) => Err(err),
    }
}

fn discard_confirmed(directory: &Path) -> io::Result<()> {
    let lock = match open_installer_lock(directory) {
        Ok(lock) => lock,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    match lock.try_lock() {
        Ok(()) => {
            if matches!(
                startup_state(&directory.join(APP_NAME)),
                Ok(StartupState::Ready)
            ) {
                fs::remove_dir_all(directory)?;
            }
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Ok(()),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

fn open_installer_lock(directory: &Path) -> io::Result<fs::File> {
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(INSTALLER_LOCK))
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn plist_value(info: &Path, key: &str) -> Result<String, UpdaterError> {
    let value = run_tool(
        Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(info),
    )?;
    Ok(String::from_utf8_lossy(&value).trim().to_owned())
}

fn run_tool(command: &mut Command) -> Result<Vec<u8>, UpdaterError> {
    let output = command.output().map_err(install_error)?;
    if !output.status.success() {
        return Err(install_error(format!(
            "{} failed: {}",
            command.get_program().to_string_lossy(),
            String::from_utf8_lossy(&output.stderr).trim(),
        )));
    }
    Ok(output.stdout)
}

fn install_error(error: impl std::fmt::Display) -> UpdaterError {
    UpdaterError::Install(error.to_string())
}
