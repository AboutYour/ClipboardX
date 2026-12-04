#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use auto_launch::AutoLaunchBuilder;
use clipboardx_model::{OsKind, PlatformError};

/// Resolves the persistent executable path registered for OS launch-at-startup.
///
/// - On Linux (`auto-launch #32`), prefers the outer `$APPIMAGE` file when `APPIMAGE` is set and
///   exists on disk so we never register an ephemeral `/tmp/.mount_*` FUSE mount path.
/// - On macOS (`auto-launch #40`), rejects paths inside `/AppTranslocation/` with an actionable
///   error instructing the user to move `ClipboardX.app` into `/Applications` first.
/// - On Windows and standard installs, returns `current_exe`.
pub fn resolve_autostart_executable_path(
    os: OsKind,
    current_exe: &Path,
    appimage_env: Option<&str>,
    appimage_exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, PlatformError> {
    match os {
        OsKind::Linux => {
            if let Some(raw_appimage) = appimage_env.map(str::trim).filter(|s| !s.is_empty()) {
                let candidate = PathBuf::from(raw_appimage);
                if appimage_exists(&candidate) {
                    return Ok(candidate);
                }
            }
            Ok(current_exe.to_path_buf())
        }
        OsKind::MacOs => {
            let exe_text = current_exe.to_string_lossy();
            if exe_text.contains("/AppTranslocation/") {
                return Err(PlatformError::Unsupported(
                    "ClipboardX is running under macOS App Translocation; please move ClipboardX.app into /Applications before enabling launch at startup".to_owned(),
                ));
            }
            Ok(current_exe.to_path_buf())
        }
        OsKind::Windows => Ok(current_exe.to_path_buf()),
    }
}

/// Formats `resolved_path` for `auto-launch` so paths containing spaces remain valid across OSes.
///
/// - `auto-launch` interpolates `app_path` unquoted into the Windows `Run` registry value
///   (`"{app_path} {args}"`) and into Linux XDG `.desktop` `Exec={app_path} {args}`, so paths with
///   whitespace must be quoted/escaped before passing to `AutoLaunchBuilder`.
/// - On macOS, `auto-launch` calls `Path::new(&app_path).exists()` and embeds it inside plist XML
///   `<string>...</string>`, which must remain an unquoted raw path.
fn format_autostart_app_path(os: OsKind, resolved_path: &Path) -> String {
    let raw = resolved_path.to_string_lossy().into_owned();
    match os {
        OsKind::Windows => {
            if raw.chars().any(char::is_whitespace) && !(raw.starts_with('"') && raw.ends_with('"'))
            {
                format!("\"{raw}\"")
            } else {
                raw
            }
        }
        OsKind::Linux => {
            let needs_quoting = raw
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '$' | '`'));
            if needs_quoting {
                let mut escaped = String::with_capacity(raw.len() + 4);
                escaped.push('"');
                for ch in raw.chars() {
                    if matches!(ch, '"' | '\\' | '$' | '`') {
                        escaped.push('\\');
                    }
                    escaped.push(ch);
                }
                escaped.push('"');
                escaped
            } else {
                raw
            }
        }
        OsKind::MacOs => raw,
    }
}

/// Synchronizes OS launch-at-startup registration for the current ClipboardX executable.
pub fn sync_launch_at_startup(enabled: bool) -> Result<(), PlatformError> {
    let os = crate::detect_capabilities().os_kind();
    let current_exe = std::env::current_exe().map_err(|err| {
        PlatformError::Unsupported(format!("resolve executable path failed: {err}"))
    })?;
    let appimage_env = std::env::var("APPIMAGE").ok();

    let resolved_path =
        match resolve_autostart_executable_path(os, &current_exe, appimage_env.as_deref(), |path| {
            path.is_file()
        }) {
            Ok(path) => path,
            // Never block disabling startup when launched from a translocated bundle.
            Err(_) if !enabled => current_exe,
            Err(err) => return Err(err),
        };
    let exe_str = format_autostart_app_path(os, &resolved_path);

    let launcher = AutoLaunchBuilder::new()
        .set_app_name("ClipboardX")
        .set_app_path(&exe_str)
        .set_args(&["--minimized"])
        .build()
        .map_err(|err| PlatformError::Unsupported(format!("build auto-launch failed: {err}")))?;

    if enabled {
        launcher.enable().map_err(|err| {
            PlatformError::Unsupported(format!("enable launch at startup failed: {err}"))
        })?;
    } else if launcher.is_enabled().unwrap_or(false) {
        launcher.disable().map_err(|err| {
            PlatformError::Unsupported(format!("disable launch at startup failed: {err}"))
        })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_appimage_resolves_outer_file_instead_of_ephemeral_fuse_mount() {
        let mount_exe = Path::new("/tmp/.mount_ClipboA1B2C3/usr/bin/clipboardx");
        let appimage = "/home/user/Applications/ClipboardX-x86_64.AppImage";

        let resolved =
            resolve_autostart_executable_path(OsKind::Linux, mount_exe, Some(appimage), |p| {
                p == Path::new(appimage)
            });
        assert_eq!(resolved.ok(), Some(PathBuf::from(appimage)));

        // Missing or empty APPIMAGE falls back cleanly to `current_exe`.
        let fallback_missing =
            resolve_autostart_executable_path(OsKind::Linux, mount_exe, Some(appimage), |_| false);
        assert_eq!(fallback_missing.ok(), Some(mount_exe.to_path_buf()));

        let fallback_blank =
            resolve_autostart_executable_path(OsKind::Linux, mount_exe, Some("   "), |_| true);
        assert_eq!(fallback_blank.ok(), Some(mount_exe.to_path_buf()));

        let fallback_none =
            resolve_autostart_executable_path(OsKind::Linux, mount_exe, None, |_| true);
        assert_eq!(fallback_none.ok(), Some(mount_exe.to_path_buf()));
    }

    #[test]
    fn macos_app_translocation_is_rejected_with_applications_guidance() {
        let translocated = Path::new(
            "/private/var/folders/xx/abc/T/AppTranslocation/11111111-2222-3333-4444-555555555555/d/ClipboardX.app/Contents/MacOS/clipboardx",
        );
        let err = resolve_autostart_executable_path(OsKind::MacOs, translocated, None, |_| false);
        assert!(matches!(err, Err(PlatformError::Unsupported(_))));
        if let Err(PlatformError::Unsupported(msg)) = err {
            assert!(msg.contains("/Applications"));
            assert!(msg.contains("ClipboardX.app"));
        }

        let installed = Path::new("/Applications/ClipboardX.app/Contents/MacOS/clipboardx");
        assert_eq!(
            resolve_autostart_executable_path(OsKind::MacOs, installed, None, |_| false).ok(),
            Some(installed.to_path_buf())
        );
    }

    #[test]
    fn autostart_paths_with_spaces_are_preserved_and_quoted_per_platform() {
        let win_exe = Path::new(r"C:\Program Files\ClipboardX\clipboardx.exe");
        assert_eq!(
            resolve_autostart_executable_path(OsKind::Windows, win_exe, Some("/ignored"), |_| true)
                .ok(),
            Some(win_exe.to_path_buf())
        );
        assert_eq!(
            format_autostart_app_path(OsKind::Windows, win_exe),
            r#""C:\Program Files\ClipboardX\clipboardx.exe""#
        );
        assert_eq!(
            format_autostart_app_path(OsKind::Windows, Path::new(r"C:\Tools\clipboardx.exe")),
            r"C:\Tools\clipboardx.exe"
        );

        let linux_spaced = Path::new("/home/user/My Apps/ClipboardX 0.6.AppImage");
        assert_eq!(
            resolve_autostart_executable_path(
                OsKind::Linux,
                Path::new("/tmp/.mount_abc/usr/bin/clipboardx"),
                Some("/home/user/My Apps/ClipboardX 0.6.AppImage"),
                |p| p == linux_spaced,
            )
            .ok(),
            Some(linux_spaced.to_path_buf())
        );
        assert_eq!(
            format_autostart_app_path(OsKind::Linux, linux_spaced),
            "\"/home/user/My Apps/ClipboardX 0.6.AppImage\""
        );
        assert_eq!(
            format_autostart_app_path(OsKind::Linux, Path::new("/usr/bin/clipboardx")),
            "/usr/bin/clipboardx"
        );

        // macOS plist `<string>` and `Path::exists()` expect an unquoted path even with spaces.
        let mac_spaced =
            Path::new("/Applications/My Apps/ClipboardX.app/Contents/MacOS/clipboardx");
        assert_eq!(
            format_autostart_app_path(OsKind::MacOs, mac_spaced),
            "/Applications/My Apps/ClipboardX.app/Contents/MacOS/clipboardx"
        );
    }
}
