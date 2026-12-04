#![forbid(unsafe_code)]

use std::thread;
use std::time::Duration;

use clipboardx_model::{
    ClipboardPayload, ClipboardXError, ForegroundWindowToken, PlatformBridge, PlatformError,
    SimulatedKey, VaultEntry,
};

use crate::bridge::{restore_and_verify_foreground, simulate_paste_for_foreground};
use crate::privacy::SelfWriteSuppressor;

const AUTOFILL_FOCUS_WAIT: Duration = Duration::from_millis(180);
const AUTOFILL_FOCUS_POLL: Duration = Duration::from_millis(15);
const AUTOFILL_FOCUS_SETTLE: Duration = Duration::from_millis(35);

/// Credential injection mode triggered from the vault UI or shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutofillAction {
    /// Paste username -> Tab -> paste password (-> optional Enter).
    FullSequence,
    /// Paste only the username.
    UsernameOnly,
    /// Paste only the password (e.g. two-step login flows / `Shift+Enter`).
    PasswordOnly,
}

/// RAII guard that snapshots the full OS clipboard (text, rich text, image, or files)
/// before credential autofill, silences self-capture during credential writes, and restores
/// the exact prior clipboard (or forcibly clears plaintext secrets) on scope exit so secret
/// strings never persist or overwrite screenshots.
pub struct ClipboardRestoreGuard<'a> {
    platform: &'a dyn PlatformBridge,
    suppressor: &'a SelfWriteSuppressor,
    previous_payload: Option<ClipboardPayload>,
    restore_enabled: bool,
    wrote_sensitive_secret: bool,
}

impl<'a> ClipboardRestoreGuard<'a> {
    pub fn enter(
        platform: &'a dyn PlatformBridge,
        suppressor: &'a SelfWriteSuppressor,
        restore_enabled: bool,
    ) -> Self {
        Self::enter_with_secret_tracking(platform, suppressor, restore_enabled, false)
    }

    pub fn enter_with_secret_tracking(
        platform: &'a dyn PlatformBridge,
        suppressor: &'a SelfWriteSuppressor,
        restore_enabled: bool,
        wrote_sensitive_secret: bool,
    ) -> Self {
        let previous_payload = if restore_enabled {
            platform.read_clipboard_snapshot().ok().flatten()
        } else {
            None
        };
        // Hold blanket suppression only during the active autofill sequence so intermediate
        // credential clipboard writes can never leak into clipboard history on any OS.
        suppressor.suppress_all_for(Duration::from_millis(1500));
        Self {
            platform,
            suppressor,
            previous_payload,
            restore_enabled,
            wrote_sensitive_secret,
        }
    }
}

impl Drop for ClipboardRestoreGuard<'_> {
    fn drop(&mut self) {
        if !self.restore_enabled && !self.wrote_sensitive_secret {
            return;
        }
        // Wait for the target application to finish consuming the last simulated paste.
        thread::sleep(Duration::from_millis(150));
        self.suppressor.suppress_all_for(Duration::from_millis(600));
        if self.restore_enabled {
            match &self.previous_payload {
                Some(prev) => {
                    if let Err(err) = self.platform.write_clipboard(prev) {
                        tracing::warn!(
                            error = %err,
                            "failed to restore previous clipboard after autofill; clearing clipboard to prevent secret retention"
                        );
                        // Extend suppression window and forcibly clear so plaintext secrets never linger.
                        self.suppressor.suppress_all_for(Duration::from_millis(900));
                        let _ = self.platform.clear_clipboard();
                    }
                }
                None => {
                    let _ = self.platform.clear_clipboard();
                }
            }
        } else if self.wrote_sensitive_secret {
            let _ = self.platform.clear_clipboard();
        }
    }
}

fn verify_target_still_focused(
    platform: &dyn PlatformBridge,
    foreground: Option<ForegroundWindowToken>,
    can_verify: bool,
) -> Result<(), ClipboardXError> {
    if can_verify
        && let Some(target) = foreground
        && !platform.is_foreground_window(target)
    {
        tracing::warn!(
            target_token = target.0,
            "foreground window changed mid-autofill; aborting remaining keystrokes"
        );
        return Err(PlatformError::Window(
            "target foreground window changed during autofill".to_owned(),
        )
        .into());
    }
    Ok(())
}

/// Executes credential autofill against the previously active external window under
/// `ClipboardRestoreGuard` protection.
pub fn execute_account_autofill(
    platform: &dyn PlatformBridge,
    suppressor: &SelfWriteSuppressor,
    foreground: Option<ForegroundWindowToken>,
    entry: &VaultEntry,
    action: AutofillAction,
    restore_clipboard: bool,
) -> Result<(), ClipboardXError> {
    let caps = platform.capabilities();
    if !caps.auto_paste {
        let text = match action {
            AutofillAction::UsernameOnly => entry.username.clone(),
            AutofillAction::FullSequence | AutofillAction::PasswordOnly => entry.password.clone(),
        };
        suppressor.suppress_all_for(Duration::from_millis(800));
        platform.write_clipboard(&ClipboardPayload::Text { plain: text })?;
        return Ok(());
    }

    let wrote_sensitive_secret = matches!(
        action,
        AutofillAction::FullSequence | AutofillAction::PasswordOnly
    );
    let _guard = ClipboardRestoreGuard::enter_with_secret_tracking(
        platform,
        suppressor,
        restore_clipboard,
        wrote_sensitive_secret,
    );

    if let Some(target) = foreground {
        restore_and_verify_foreground(
            platform,
            target,
            AUTOFILL_FOCUS_WAIT,
            AUTOFILL_FOCUS_POLL,
            AUTOFILL_FOCUS_SETTLE,
        )?;
    }

    let can_verify = caps.foreground_window_capture;
    let os = caps.os_kind();

    match action {
        AutofillAction::UsernameOnly => {
            platform.write_clipboard(&ClipboardPayload::Text {
                plain: entry.username.clone(),
            })?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(platform, foreground, can_verify)?;
            simulate_paste_for_foreground(platform, os)?;
        }
        AutofillAction::PasswordOnly => {
            // Refresh suppression window right before writing the plaintext password so slower
            // machines never self-capture the password into history if focus/Tab took longer.
            suppressor.suppress_all_for(Duration::from_millis(1200));
            platform.write_clipboard(&ClipboardPayload::Text {
                plain: entry.password.clone(),
            })?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(platform, foreground, can_verify)?;
            simulate_paste_for_foreground(platform, os)?;
        }
        AutofillAction::FullSequence => {
            platform.write_clipboard(&ClipboardPayload::Text {
                plain: entry.username.clone(),
            })?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(platform, foreground, can_verify)?;
            simulate_paste_for_foreground(platform, os)?;

            thread::sleep(Duration::from_millis(85));
            verify_target_still_focused(platform, foreground, can_verify)?;
            platform.simulate_key_tap(SimulatedKey::Tab)?;
            thread::sleep(Duration::from_millis(65));

            // Refresh suppression window right before writing the plaintext password so slower
            // machines never self-capture the password into history if focus/Tab took longer.
            suppressor.suppress_all_for(Duration::from_millis(1200));
            platform.write_clipboard(&ClipboardPayload::Text {
                plain: entry.password.clone(),
            })?;
            thread::sleep(Duration::from_millis(35));
            verify_target_still_focused(platform, foreground, can_verify)?;
            simulate_paste_for_foreground(platform, os)?;

            if entry.auto_submit {
                thread::sleep(Duration::from_millis(80));
                verify_target_still_focused(platform, foreground, can_verify)?;
                platform.simulate_key_tap(SimulatedKey::Enter)?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use clipboardx_model::{ClipboardWatchMode, PlatformCapabilities, PlatformError};

    use super::*;

    struct FakeBridge {
        clipboard: Mutex<Option<ClipboardPayload>>,
        ops: Mutex<Vec<String>>,
        caps: PlatformCapabilities,
        foreground_checks: Mutex<VecDeque<bool>>,
        default_foreground_match: bool,
        fail_write_matching: Option<String>,
    }

    impl FakeBridge {
        fn new(initial: Option<ClipboardPayload>) -> Self {
            Self {
                clipboard: Mutex::new(initial),
                ops: Mutex::new(Vec::new()),
                caps: PlatformCapabilities::windows_desktop(),
                foreground_checks: Mutex::new(VecDeque::new()),
                default_foreground_match: true,
                fail_write_matching: None,
            }
        }

        fn with_caps(mut self, caps: PlatformCapabilities) -> Self {
            self.caps = caps;
            self
        }

        fn with_fail_write_matching(mut self, plain_text: impl Into<String>) -> Self {
            self.fail_write_matching = Some(plain_text.into());
            self
        }

        fn with_foreground_sequence(
            mut self,
            checks: impl IntoIterator<Item = bool>,
            default_after: bool,
        ) -> Self {
            self.foreground_checks = Mutex::new(checks.into_iter().collect());
            self.default_foreground_match = default_after;
            self
        }
    }

    impl PlatformBridge for FakeBridge {
        fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            Ok(self.clipboard.lock().ok().and_then(|g| g.clone()))
        }

        fn write_clipboard(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
            if let (Some(needle), ClipboardPayload::Text { plain }) =
                (self.fail_write_matching.as_deref(), payload)
                && plain == needle
            {
                if let Ok(mut ops) = self.ops.lock() {
                    ops.push(format!("write_fail:{plain}"));
                }
                return Err(PlatformError::Clipboard(
                    "simulated write failure".to_owned(),
                ));
            }
            if let Ok(mut g) = self.clipboard.lock() {
                *g = Some(payload.clone());
            }
            if let Ok(mut ops) = self.ops.lock() {
                match payload {
                    ClipboardPayload::Text { plain } => ops.push(format!("write:{plain}")),
                    ClipboardPayload::Image { width, height, .. } => {
                        ops.push(format!("write:img:{width}x{height}"))
                    }
                    ClipboardPayload::RichText { plain, .. } => {
                        ops.push(format!("write:rtf:{plain}"))
                    }
                    ClipboardPayload::Files { paths } => {
                        ops.push(format!("write:files:{}", paths.len()))
                    }
                }
            }
            Ok(())
        }

        fn clear_clipboard(&self) -> Result<(), PlatformError> {
            if let Ok(mut g) = self.clipboard.lock() {
                *g = None;
            }
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("clear".to_owned());
            }
            Ok(())
        }

        fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
            None
        }

        fn restore_foreground_window(&self, _: ForegroundWindowToken) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("focus".to_owned());
            }
            Ok(())
        }

        fn is_foreground_window(&self, _: ForegroundWindowToken) -> bool {
            self.foreground_checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(self.default_foreground_match)
        }

        fn simulate_paste(&self) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push("paste".to_owned());
            }
            Ok(())
        }

        fn simulate_key_tap(&self, key: SimulatedKey) -> Result<(), PlatformError> {
            if let Ok(mut ops) = self.ops.lock() {
                ops.push(format!("key:{key:?}"));
            }
            Ok(())
        }

        fn is_hotkey_modifier_held(&self, _: &str) -> bool {
            false
        }

        fn capabilities(&self) -> PlatformCapabilities {
            self.caps.clone()
        }
    }

    fn sample_entry(auto_submit: bool) -> VaultEntry {
        VaultEntry {
            id: clipboardx_model::VaultEntryId(1),
            title: "GitHub".to_owned(),
            username: "dev@clipboardx.io".to_owned(),
            password: "s3cr3t-password".to_owned(),
            note: String::new(),
            auto_submit,
            pinyin_index: String::new(),
            updated_at_ms: 0,
        }
    }

    #[test]
    fn autofill_runs_full_sequence_and_restores_prior_clipboard() {
        let bridge = FakeBridge::new(Some(ClipboardPayload::Text {
            plain: "original clipboard text".to_owned(),
        }));
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(true);

        let res = execute_account_autofill(
            &bridge,
            &suppressor,
            Some(ForegroundWindowToken(99)),
            &entry,
            AutofillAction::FullSequence,
            true,
        );
        assert!(res.is_ok());

        // Original clipboard text must be restored without password leakage.
        assert_eq!(
            bridge.read_clipboard_snapshot().ok().flatten(),
            Some(ClipboardPayload::Text {
                plain: "original clipboard text".to_owned()
            })
        );
        assert!(suppressor.should_ignore("arbitrary-hash"));

        let ops = bridge.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops,
            vec![
                "focus",
                "write:dev@clipboardx.io",
                "paste",
                "key:Tab",
                "write:s3cr3t-password",
                "paste",
                "key:Enter",
                "write:original clipboard text",
            ]
        );
    }

    #[test]
    fn autofill_aborts_paste_when_user_switches_away_and_restores_clipboard() {
        let bridge = FakeBridge::new(Some(ClipboardPayload::Text {
            plain: "prior text".to_owned(),
        }))
        .with_foreground_sequence([false], false);
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(true);

        let res = execute_account_autofill(
            &bridge,
            &suppressor,
            Some(ForegroundWindowToken(99)),
            &entry,
            AutofillAction::FullSequence,
            true,
        );
        assert!(res.is_err());

        // Must restore prior clipboard and emit zero paste or keystroke events.
        assert_eq!(
            bridge.read_clipboard_snapshot().ok().flatten(),
            Some(ClipboardPayload::Text {
                plain: "prior text".to_owned()
            })
        );
        let ops = bridge.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(ops, vec!["focus", "write:prior text"]);
    }

    #[test]
    fn autofill_aborts_password_when_focus_changes_after_username_paste() {
        // restore_and_verify checks: [true, true]; username check: true; Tab check: false.
        let bridge = FakeBridge::new(Some(ClipboardPayload::Text {
            plain: "safe-prior".to_owned(),
        }))
        .with_foreground_sequence([true, true, true, false], false);
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(true);

        let res = execute_account_autofill(
            &bridge,
            &suppressor,
            Some(ForegroundWindowToken(99)),
            &entry,
            AutofillAction::FullSequence,
            true,
        );
        assert!(res.is_err());

        let ops = bridge.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops,
            vec![
                "focus",
                "write:dev@clipboardx.io",
                "paste",
                "write:safe-prior",
            ]
        );
    }

    #[test]
    fn autofill_degrades_to_copy_only_when_auto_paste_is_unavailable() {
        let bridge = FakeBridge::new(None).with_caps(PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlPolling,
        ));
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(true);

        let res = execute_account_autofill(
            &bridge,
            &suppressor,
            Some(ForegroundWindowToken(99)),
            &entry,
            AutofillAction::FullSequence,
            true,
        );
        assert!(res.is_ok());

        let ops = bridge.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(ops, vec!["write:s3cr3t-password"]);
    }

    #[test]
    fn autofill_preserves_prior_image_screenshot_without_clearing() {
        let orig_img = ClipboardPayload::Image {
            png_bytes: vec![0x89, b'P', b'N', b'G'],
            width: 800,
            height: 600,
        };
        let bridge = FakeBridge::new(Some(orig_img.clone()));
        let suppressor = SelfWriteSuppressor::new();
        let entry = VaultEntry {
            id: clipboardx_model::VaultEntryId(2),
            title: "GitLab".to_owned(),
            username: "alice".to_owned(),
            password: "pw".to_owned(),
            note: String::new(),
            auto_submit: false,
            pinyin_index: String::new(),
            updated_at_ms: 0,
        };

        let res = execute_account_autofill(
            &bridge,
            &suppressor,
            None,
            &entry,
            AutofillAction::PasswordOnly,
            true,
        );
        assert!(res.is_ok());
        assert_eq!(
            bridge.read_clipboard_snapshot().ok().flatten(),
            Some(orig_img)
        );
    }

    #[test]
    fn autofill_forcibly_clears_clipboard_when_restore_write_fails() {
        let bridge = FakeBridge::new(Some(ClipboardPayload::Text {
            plain: "prior-text-cannot-restore".to_owned(),
        }))
        .with_fail_write_matching("prior-text-cannot-restore");
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(false);

        let res = execute_account_autofill(
            &bridge,
            &suppressor,
            Some(ForegroundWindowToken(55)),
            &entry,
            AutofillAction::PasswordOnly,
            true,
        );
        assert!(res.is_ok());

        // Plaintext password MUST NOT linger in clipboard when restoring previous content fails.
        assert_eq!(bridge.read_clipboard_snapshot().ok().flatten(), None);
        assert!(suppressor.should_ignore("any-post-clear-hash"));
        let ops = bridge.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(
            ops,
            vec![
                "focus",
                "write:s3cr3t-password",
                "paste",
                "write_fail:prior-text-cannot-restore",
                "clear",
            ]
        );
    }

    #[test]
    fn autofill_forcibly_clears_secret_even_when_restore_clipboard_is_disabled() {
        let bridge = FakeBridge::new(Some(ClipboardPayload::Text {
            plain: "unrelated-old-text".to_owned(),
        }));
        let suppressor = SelfWriteSuppressor::new();
        let entry = sample_entry(false);

        // PasswordOnly with restore_clipboard = false MUST still clear the plaintext password.
        let res_pw = execute_account_autofill(
            &bridge,
            &suppressor,
            None,
            &entry,
            AutofillAction::PasswordOnly,
            false,
        );
        assert!(res_pw.is_ok());
        assert_eq!(bridge.read_clipboard_snapshot().ok().flatten(), None);
        assert!(suppressor.should_ignore("post-secret-clear"));
        let ops_pw = bridge.ops.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(ops_pw, vec!["write:s3cr3t-password", "paste", "clear"]);

        // FullSequence with restore_clipboard = false MUST also clear the password after pasting.
        let bridge_full = FakeBridge::new(None);
        let suppressor_full = SelfWriteSuppressor::new();
        let res_full = execute_account_autofill(
            &bridge_full,
            &suppressor_full,
            None,
            &entry,
            AutofillAction::FullSequence,
            false,
        );
        assert!(res_full.is_ok());
        assert_eq!(bridge_full.read_clipboard_snapshot().ok().flatten(), None);
        let ops_full = bridge_full
            .ops
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(
            ops_full,
            vec![
                "write:dev@clipboardx.io",
                "paste",
                "key:Tab",
                "write:s3cr3t-password",
                "paste",
                "clear",
            ]
        );

        // UsernameOnly with restore_clipboard = false has no sensitive password and does not clear.
        let bridge_user = FakeBridge::new(None);
        let suppressor_user = SelfWriteSuppressor::new();
        let res_user = execute_account_autofill(
            &bridge_user,
            &suppressor_user,
            None,
            &entry,
            AutofillAction::UsernameOnly,
            false,
        );
        assert!(res_user.is_ok());
        assert_eq!(
            bridge_user.read_clipboard_snapshot().ok().flatten(),
            Some(ClipboardPayload::Text {
                plain: "dev@clipboardx.io".to_owned(),
            })
        );
    }
}
