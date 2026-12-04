use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use clipboardx_model::{UpdateReleaseInfo, UpdaterError};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::http::send_get_with_fallback;
use crate::manifest::{canonical_asset_signing_bytes, verify_ed25519_hex};

#[derive(Debug, Clone, PartialEq, Eq)]
enum StagedPayload {
    Executable(PathBuf),
    #[cfg(target_os = "macos")]
    MacAppBundle(std::sync::Arc<crate::macos_bundle::StagedBundle>),
}

/// Opaque, platform-neutral handle representing a downloaded and cryptographically verified
/// update payload ready to be applied via [`crate::apply_staged_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    version: String,
    release_url: String,
    locale: Option<String>,
    payload: StagedPayload,
}

impl StagedUpdate {
    /// Returns the verified target version advertised by the signed manifest.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the official release webpage URL associated with this staged update.
    pub fn release_url(&self) -> &str {
        &self.release_url
    }

    /// Returns the on-disk path of the staged artifact (executable, AppImage, or `.app` bundle).
    pub fn staged_path(&self) -> &Path {
        match &self.payload {
            StagedPayload::Executable(path) => path.as_path(),
            #[cfg(target_os = "macos")]
            StagedPayload::MacAppBundle(bundle) => bundle.path(),
        }
    }

    /// Attaches an optional UI locale code (e.g. `"zh-CN"` / `"en-US"`) for native recovery prompts.
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        let loc = locale.into();
        self.locale = if loc.trim().is_empty() {
            None
        } else {
            Some(loc)
        };
        self
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn locale(&self) -> Option<&str> {
        self.locale.as_deref()
    }

    pub(crate) fn executable_path(&self) -> Option<&Path> {
        match &self.payload {
            StagedPayload::Executable(path) => Some(path.as_path()),
            #[cfg(target_os = "macos")]
            StagedPayload::MacAppBundle(_) => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn macos_bundle(&self) -> Option<std::sync::Arc<crate::macos_bundle::StagedBundle>> {
        match &self.payload {
            StagedPayload::MacAppBundle(bundle) => Some(std::sync::Arc::clone(bundle)),
            StagedPayload::Executable(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_executable_for_test(
        version: impl Into<String>,
        release_url: impl Into<String>,
        path: PathBuf,
    ) -> Self {
        Self {
            version: version.into(),
            release_url: release_url.into(),
            locale: None,
            payload: StagedPayload::Executable(path),
        }
    }
}

/// Downloads a release artifact over HTTPS, verifies SHA-256 and Ed25519 signature,
/// and stages the verified executable or application bundle.
pub fn download_and_verify_release(
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
) -> Result<StagedUpdate, UpdaterError> {
    download_and_verify_release_with_progress(
        info,
        staging_dir,
        public_key_hex,
        platform_key,
        current_exe,
        |_, _| {},
    )
}

/// Downloads a release artifact over HTTPS while streaming `(downloaded_bytes, total_bytes)`
/// progress updates and stages the payload after SHA-256 and Ed25519 verification.
pub fn download_and_verify_release_with_progress(
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<StagedUpdate, UpdaterError> {
    if !info
        .download_url
        .trim()
        .to_ascii_lowercase()
        .starts_with("https://")
    {
        return Err(UpdaterError::Network(
            "release download URL must use https://".to_owned(),
        ));
    }

    fs::create_dir_all(staging_dir).map_err(|err| UpdaterError::Install(err.to_string()))?;

    // Verify the detached signature before downloading untrusted bytes.
    let canonical = canonical_asset_signing_bytes(&info.version, platform_key, &info.sha256_hex);
    verify_ed25519_hex(public_key_hex, &canonical, &info.signature_hex)?;

    let part_path = staging_dir.join(format!("release-{}.part", sanitize_tag(&info.version)));
    let _ = fs::remove_file(&part_path);

    let mut response = send_get_with_fallback(
        Duration::from_secs(120),
        "ClipboardX-Updater",
        &info.download_url,
        None,
    )?;

    let total_bytes = response.body().content_length();
    let mut reader = response.body_mut().as_reader();
    let mut out = File::create(&part_path).map_err(|err| UpdaterError::Install(err.to_string()))?;
    let mut buf = [0u8; 16 * 1024];
    let mut downloaded = 0u64;
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|err| UpdaterError::Network(err.to_string()))?;
        if read == 0 {
            break;
        }
        out.write_all(&buf[..read])
            .map_err(|err| UpdaterError::Install(err.to_string()))?;
        downloaded = downloaded.saturating_add(read as u64);
        on_progress(downloaded, total_bytes);
    }
    out.flush()
        .map_err(|err| UpdaterError::Install(err.to_string()))?;
    drop(out);

    verify_staged_file(
        &part_path,
        info,
        staging_dir,
        public_key_hex,
        platform_key,
        current_exe,
    )
}

/// Verifies an already-downloaded artifact and stages its platform-specific installation unit.
pub fn verify_staged_file(
    artifact_path: &Path,
    info: &UpdateReleaseInfo,
    staging_dir: &Path,
    public_key_hex: &str,
    platform_key: &str,
    current_exe: &Path,
) -> Result<StagedUpdate, UpdaterError> {
    let canonical = canonical_asset_signing_bytes(&info.version, platform_key, &info.sha256_hex);
    verify_ed25519_hex(public_key_hex, &canonical, &info.signature_hex)?;

    let actual_sha = compute_file_sha256(artifact_path)?;
    if !actual_sha.eq_ignore_ascii_case(info.sha256_hex.trim()) {
        let _ = fs::remove_file(artifact_path);
        return Err(UpdaterError::VerificationFailed);
    }

    #[cfg(target_os = "macos")]
    if matches!(platform_key, "macos-aarch64" | "macos-x86_64") {
        let bundle = crate::macos_bundle::stage_bundle(artifact_path, current_exe, &info.version)?;
        return Ok(StagedUpdate {
            version: info.version.clone(),
            release_url: info.release_url.clone(),
            locale: None,
            payload: StagedPayload::MacAppBundle(bundle),
        });
    }

    let executable_name = current_exe
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| UpdaterError::Install("missing current executable name".to_owned()))?;
    fs::create_dir_all(staging_dir).map_err(|err| UpdaterError::Install(err.to_string()))?;
    let staged_binary = staging_dir.join(format!(
        "staged-{}-{executable_name}",
        sanitize_tag(&info.version)
    ));
    let _ = fs::remove_file(&staged_binary);

    if is_zip_archive(artifact_path)? {
        extract_binary_from_zip(artifact_path, executable_name, &staged_binary)?;
    } else {
        fs::copy(artifact_path, &staged_binary)
            .map_err(|err| UpdaterError::Install(err.to_string()))?;
    }

    ensure_executable_permissions(&staged_binary, None)?;
    Ok(StagedUpdate {
        version: info.version.clone(),
        release_url: info.release_url.clone(),
        locale: None,
        payload: StagedPayload::Executable(staged_binary),
    })
}

/// Atomically replaces `target_binary` with `staged_binary`, preserving a `.old` backup,
/// preserving Unix executable permission bits, and rolling back automatically on write failure.
pub fn apply_atomic_binary_replacement(
    staged_binary: &Path,
    target_binary: &Path,
) -> Result<PathBuf, UpdaterError> {
    let meta = fs::metadata(staged_binary)
        .map_err(|err| UpdaterError::Install(format!("staged binary inaccessible: {err}")))?;
    if meta.len() == 0 {
        return Err(UpdaterError::Install("staged binary is empty".to_owned()));
    }

    let original_mode = existing_unix_mode(target_binary);
    let backup_path = backup_path_for(target_binary);
    let _ = fs::remove_file(&backup_path);

    let had_target = target_binary.exists();
    if had_target {
        fs::rename(target_binary, &backup_path).map_err(|err| {
            UpdaterError::Install(format!(
                "cannot move current executable aside (check folder write permissions): {err}"
            ))
        })?;
    }

    // Attempt same-volume atomic rename first; fall back to copying into a sibling temporary file
    // followed by sync and same-volume atomic rename so cross-filesystem swaps never tear.
    let write_res = match fs::rename(staged_binary, target_binary) {
        Ok(()) => Ok(()),
        Err(_) => copy_then_atomic_rename(staged_binary, target_binary),
    };

    if let Err(err) = write_res {
        if had_target && backup_path.exists() {
            let _ = fs::rename(&backup_path, target_binary);
        }
        return Err(UpdaterError::Install(format!(
            "failed to install updated binary: {err}"
        )));
    }

    ensure_executable_permissions(target_binary, original_mode)?;
    Ok(backup_path)
}

/// Cleans up leftover `.old` executable backups from a prior successful restart update.
pub fn cleanup_stale_backup(current_exe: &Path) {
    let backup = backup_path_for(current_exe);
    if backup.exists() {
        let _ = fs::remove_file(backup);
    }
}

/// Checks whether the installation directory permits in-app self-update.
pub fn can_self_update_directory(exe_path: &Path) -> bool {
    crate::lifecycle::detect_self_update_strategy_for(exe_path).supports_in_app_update()
}

/// Probes whether `dir` currently accepts file creation by the running user.
pub(crate) fn is_directory_writable(dir: &Path) -> bool {
    static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".clipboardx-update-probe-{}-{seq}",
        std::process::id()
    ));
    match File::create_new(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(probe);
            true
        }
        Err(_) => false,
    }
}

pub(crate) fn backup_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clipboardx-app");
    target.with_file_name(format!("{name}.old"))
}

fn copy_then_atomic_rename(staged_binary: &Path, target_binary: &Path) -> std::io::Result<()> {
    let name = target_binary
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clipboardx-app");
    let temp_target = target_binary.with_file_name(format!(".{name}.new-{}", std::process::id()));
    let _ = fs::remove_file(&temp_target);

    let copy_res = (|| -> std::io::Result<()> {
        let mut src = File::open(staged_binary)?;
        let mut dst = File::create(&temp_target)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })();

    if let Err(err) = copy_res {
        let _ = fs::remove_file(&temp_target);
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_target, target_binary) {
        let _ = fs::remove_file(&temp_target);
        return Err(err);
    }

    let _ = fs::remove_file(staged_binary);
    Ok(())
}

fn existing_unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn compute_file_sha256(path: &Path) -> Result<String, UpdaterError> {
    let mut file = File::open(path).map_err(|err| UpdaterError::Install(err.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| UpdaterError::Install(err.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_zip_archive(path: &Path) -> Result<bool, UpdaterError> {
    let mut file = File::open(path).map_err(|err| UpdaterError::Install(err.to_string()))?;
    let mut magic = [0u8; 4];
    let n = file
        .read(&mut magic)
        .map_err(|err| UpdaterError::Install(err.to_string()))?;
    Ok(n == 4 && &magic == b"PK\x03\x04")
}

fn extract_binary_from_zip(
    zip_path: &Path,
    executable_name: &str,
    dest_path: &Path,
) -> Result<(), UpdaterError> {
    let file = File::open(zip_path).map_err(|err| UpdaterError::Install(err.to_string()))?;
    let mut archive =
        ZipArchive::new(file).map_err(|err| UpdaterError::Install(err.to_string()))?;

    let target_lower = executable_name.to_ascii_lowercase();
    let mut fallback_idx: Option<usize> = None;
    let mut selected_idx: Option<usize> = None;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|err| UpdaterError::Install(err.to_string()))?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name() else {
            continue;
        };
        let Some(name) = safe_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };

        if name == executable_name {
            selected_idx = Some(idx);
            break;
        }
        if fallback_idx.is_none()
            && (name.eq_ignore_ascii_case(&target_lower)
                || name.eq_ignore_ascii_case("ClipboardX.exe")
                || name.eq_ignore_ascii_case("clipboardx-app.exe")
                || name == "ClipboardX"
                || name == "clipboardx-app")
        {
            fallback_idx = Some(idx);
        }
    }

    if let Some(idx) = selected_idx.or(fallback_idx) {
        let mut entry = archive
            .by_index(idx)
            .map_err(|err| UpdaterError::Install(err.to_string()))?;
        let mut out =
            File::create(dest_path).map_err(|err| UpdaterError::Install(err.to_string()))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|err| UpdaterError::Install(err.to_string()))?;
        return Ok(());
    }

    Err(UpdaterError::Install(format!(
        "executable '{executable_name}' not found inside release archive"
    )))
}

fn ensure_executable_permissions(
    path: &Path,
    preserved_mode: Option<u32>,
) -> Result<(), UpdaterError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Preserve original file mode when available while guaranteeing owner read/write/exec.
        let mode = preserved_mode
            .map(|m| (m & 0o7777) | 0o700)
            .unwrap_or(0o755);
        let perms = fs::Permissions::from_mode(mode);
        fs::set_permissions(path, perms).map_err(|err| UpdaterError::Install(err.to_string()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, preserved_mode);
    }
    Ok(())
}

fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};
    use zip::write::SimpleFileOptions;

    use super::*;

    #[test]
    fn verifies_zip_release_rejects_bad_hash_and_replaces_atomically() {
        let root = std::env::temp_dir().join(format!(
            "clipboardx-updater-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).ok();

        let zip_path = root.join("release.zip");
        {
            let file = File::create(&zip_path).ok();
            assert!(file.is_some());
            if let Some(f) = file {
                let mut zw = zip::ZipWriter::new(f);
                let _ = zw.start_file("clipboardx-app.exe", SimpleFileOptions::default());
                let _ = zw.write_all(b"NEW-BINARY-PAYLOAD-V2");
                let _ = zw.finish();
            }
        }

        let sha = compute_file_sha256(&zip_path).unwrap_or_default();
        let signing_key = SigningKey::from_bytes(&[23u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let msg = canonical_asset_signing_bytes("0.2.0", "windows-x86_64", &sha);
        let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

        let info = UpdateReleaseInfo {
            version: "0.2.0".to_owned(),
            published_at: "2026-12-03T00:00:00Z".to_owned(),
            release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.2.0".to_owned(),
            notes: "Test release".to_owned(),
            download_url: "https://example.com/release.zip".to_owned(),
            sha256_hex: sha,
            signature_hex: sig_hex,
        };

        let staging = root.join("staging");
        let staged = verify_staged_file(
            &zip_path,
            &info,
            &staging,
            &pub_hex,
            "windows-x86_64",
            Path::new("clipboardx-app.exe"),
        );
        assert!(staged.is_ok());

        if let Ok(staged_update) = staged {
            assert_eq!(staged_update.version(), "0.2.0");
            assert_eq!(
                staged_update.release_url(),
                "https://github.com/GXSZone/ClipboardX/releases/tag/v0.2.0"
            );
            let staged_bin = staged_update.staged_path().to_path_buf();
            let target_bin = root.join("clipboardx-app.exe");
            let _ = fs::write(&target_bin, b"OLD-BINARY-V1");

            let backup = apply_atomic_binary_replacement(&staged_bin, &target_bin);
            assert!(backup.is_ok());
            assert_eq!(
                fs::read(&target_bin).ok().as_deref(),
                Some(b"NEW-BINARY-PAYLOAD-V2".as_slice())
            );
            assert_eq!(
                backup
                    .as_ref()
                    .ok()
                    .and_then(|p| fs::read(p).ok())
                    .as_deref(),
                Some(b"OLD-BINARY-V1".as_slice())
            );

            cleanup_stale_backup(&target_bin);
            assert!(backup.as_ref().ok().is_some_and(|p| !p.exists()));
        }

        // Tampered SHA-256 must fail verification and delete untrusted artifact.
        let bad_path = root.join("tampered.zip");
        let _ = fs::write(&bad_path, b"corrupted");
        let bad_res = verify_staged_file(
            &bad_path,
            &info,
            &staging,
            &pub_hex,
            "windows-x86_64",
            Path::new("clipboardx-app.exe"),
        );
        assert!(matches!(bad_res, Err(UpdaterError::VerificationFailed)));
        assert!(!bad_path.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opaque_staged_update_handles_raw_appimage_payload_and_locale() {
        let root = std::env::temp_dir().join(format!(
            "clipboardx-updater-appimage-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).ok();

        let appimage = root.join("ClipboardX-0.7.0.AppImage");
        let _ = fs::write(&appimage, b"ELF-APPIMAGE-PAYLOAD-V7");
        let sha = compute_file_sha256(&appimage).unwrap_or_default();
        let signing_key = SigningKey::from_bytes(&[41u8; 32]);
        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let msg = canonical_asset_signing_bytes("0.7.0", "linux-x86_64", &sha);
        let sig_hex = hex::encode(signing_key.sign(&msg).to_bytes());

        let info = UpdateReleaseInfo {
            version: "0.7.0".to_owned(),
            published_at: "2026-12-04T00:00:00Z".to_owned(),
            release_url: "https://github.com/GXSZone/ClipboardX/releases/tag/v0.7.0".to_owned(),
            notes: "AppImage release".to_owned(),
            download_url: "https://example.com/ClipboardX.AppImage".to_owned(),
            sha256_hex: sha,
            signature_hex: sig_hex,
        };

        let staged = verify_staged_file(
            &appimage,
            &info,
            &root.join("staging"),
            &pub_hex,
            "linux-x86_64",
            Path::new("clipboardx-app"),
        );
        assert!(staged.is_ok());
        if let Ok(staged) = staged {
            let localized = staged.with_locale("zh-CN");
            assert_eq!(localized.version(), "0.7.0");
            assert_eq!(
                fs::read(localized.staged_path()).ok().as_deref(),
                Some(b"ELF-APPIMAGE-PAYLOAD-V7".as_slice())
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
