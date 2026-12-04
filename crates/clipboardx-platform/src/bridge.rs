#![forbid(unsafe_code)]

use std::thread;
use std::time::{Duration, Instant};

use clipboardx_model::{
    ClipboardPayload, ForegroundWindowToken, OsKind, PlatformBridge, PlatformCapabilities,
    PlatformError, SimulatedKey,
};
use clipboardx_platform_shared::{PasteShortcut, preferred_paste_shortcut_for_app};

use crate::clipboard::{
    clear_clipboard_with_suppressor, read_payload_snapshot, write_clipboard_payload,
};
use crate::privacy::SelfWriteSuppressor;

const FOCUS_VERIFY_MAX_WAIT: Duration = Duration::from_millis(180);
const FOCUS_VERIFY_POLL_INTERVAL: Duration = Duration::from_millis(15);
const FOCUS_SETTLE_DELAY: Duration = Duration::from_millis(25);

/// Production desktop implementation of `clipboardx_model::PlatformBridge`.
///
/// Pure-safe facade backed by the target-gated OS backend crate (`WindowsBackend`, `MacOsBackend`,
/// or `LinuxBackend`) with zero `enigo` dependency.
#[derive(Clone)]
pub struct DesktopPlatformBridge {
    suppressor: SelfWriteSuppressor,
}

impl DesktopPlatformBridge {
    pub fn new(suppressor: SelfWriteSuppressor) -> Self {
        Self { suppressor }
    }

    pub fn suppressor(&self) -> &SelfWriteSuppressor {
        &self.suppressor
    }

    /// Restores focus to `target`, verifies that `target` genuinely became the active foreground
    /// window (when supported by `capabilities().foreground_window_capture`), aborts safely when
    /// `target` belongs to a higher-privilege UAC-elevated process, and only then dispatches the
    /// native paste shortcut.
    pub fn restore_and_paste(&self, target: ForegroundWindowToken) -> Result<(), PlatformError> {
        restore_and_paste_with(
            self,
            target,
            FOCUS_VERIFY_MAX_WAIT,
            FOCUS_VERIFY_POLL_INTERVAL,
            FOCUS_SETTLE_DELAY,
        )
    }

    fn simulate_paste_with_shortcut(&self, shortcut: PasteShortcut) -> Result<(), PlatformError> {
        if self.is_secure_event_input_enabled() {
            return Err(PlatformError::SecureInputBlocked);
        }
        let caps = self.capabilities();
        if !caps.accessibility_granted {
            return Err(PlatformError::AccessibilityPermissionDenied);
        }
        if !caps.auto_paste {
            return Err(auto_paste_unavailable_error(&caps));
        }

        // Wait up to 220ms for any held physical shortcut modifiers (Alt / Shift / Win / Cmd)
        // to release so synthetic paste chords never collide into an unintended shortcut.
        let deadline = Instant::now() + Duration::from_millis(220);
        while crate::are_any_modifiers_held() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(8));
        }

        match crate::send_native_paste_with_shortcut(shortcut) {
            Some(res) => res,
            None => Err(PlatformError::Unsupported(
                "native OS paste backend unavailable".to_owned(),
            )),
        }
    }
}

pub(crate) fn simulate_paste_for_foreground(
    platform: &dyn PlatformBridge,
    os: OsKind,
) -> Result<(), PlatformError> {
    let shortcut = platform
        .foreground_app_name()
        .map(|app| preferred_paste_shortcut_for_app(os, &app))
        .unwrap_or(PasteShortcut::PrimaryV);
    match shortcut {
        PasteShortcut::PrimaryV => platform.simulate_paste(),
        PasteShortcut::CtrlShiftV => platform.simulate_paste_ctrl_shift_v(),
    }
}

fn restore_and_paste_with(
    platform: &dyn PlatformBridge,
    target: ForegroundWindowToken,
    max_wait: Duration,
    poll_interval: Duration,
    settle_delay: Duration,
) -> Result<(), PlatformError> {
    if platform.is_secure_event_input_enabled() {
        tracing::warn!(
            target_token = target.0,
            "OS Secure Event Input is enabled; aborting simulated paste"
        );
        return Err(PlatformError::SecureInputBlocked);
    }
    let caps = platform.capabilities();
    if !caps.accessibility_granted {
        tracing::warn!(
            target_token = target.0,
            "OS Accessibility permission denied; aborting simulated paste"
        );
        return Err(PlatformError::AccessibilityPermissionDenied);
    }
    if !caps.auto_paste {
        return Err(auto_paste_unavailable_error(&caps));
    }
    restore_and_verify_foreground(platform, target, max_wait, poll_interval, settle_delay)?;
    simulate_paste_for_foreground(platform, caps.os_kind())
}

/// Restores focus to `target` and verifies that `target` is genuinely the active OS foreground
/// window before allowing synthetic keystrokes to be emitted.
pub fn restore_and_verify_foreground(
    platform: &dyn PlatformBridge,
    target: ForegroundWindowToken,
    max_wait: Duration,
    poll_interval: Duration,
    settle_delay: Duration,
) -> Result<(), PlatformError> {
    platform.restore_foreground_window(target)?;

    let caps = platform.capabilities();
    if caps.foreground_window_capture {
        let deadline = Instant::now() + max_wait;
        let mut active = platform.is_foreground_window(target);
        while !active && Instant::now() < deadline {
            if !poll_interval.is_zero() {
                thread::sleep(poll_interval);
            }
            active = platform.is_foreground_window(target);
        }
        if !active {
            tracing::warn!(
                target_token = target.0,
                "target foreground window did not become active after restore; aborting simulated input"
            );
            return Err(PlatformError::Window(
                "target foreground window did not become active".to_owned(),
            ));
        }

        if !settle_delay.is_zero() {
            thread::sleep(settle_delay);
        }

        if !platform.is_foreground_window(target) {
            tracing::warn!(
                target_token = target.0,
                "foreground window changed before synthetic input; aborting paste"
            );
            return Err(PlatformError::Window(
                "target foreground window changed before paste".to_owned(),
            ));
        }
    } else if !settle_delay.is_zero() {
        thread::sleep(settle_delay);
    }

    if platform.is_foreground_target_elevated(target) {
        tracing::warn!(
            target_token = target.0,
            "target foreground window is elevated (UAC); aborting simulated input"
        );
        return Err(PlatformError::ElevatedTargetBlocked);
    }

    Ok(())
}

fn auto_paste_unavailable_error(caps: &PlatformCapabilities) -> PlatformError {
    if caps.is_restricted_wayland() {
        PlatformError::Unsupported("Wayland session blocks synthetic input".to_owned())
    } else if caps.requires_accessibility_permission() || !caps.accessibility_granted {
        PlatformError::AccessibilityPermissionDenied
    } else {
        PlatformError::Unsupported("synthetic input unavailable in current session".to_owned())
    }
}

impl PlatformBridge for DesktopPlatformBridge {
    fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
        read_payload_snapshot()
    }

    fn write_clipboard(&self, payload: &ClipboardPayload) -> Result<(), PlatformError> {
        write_clipboard_payload(payload, &self.suppressor)
    }

    fn clear_clipboard(&self) -> Result<(), PlatformError> {
        clear_clipboard_with_suppressor(&self.suppressor)
    }

    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        crate::capture_foreground_window()
    }

    fn restore_foreground_window(&self, token: ForegroundWindowToken) -> Result<(), PlatformError> {
        crate::restore_foreground_window(token)
    }

    fn is_foreground_window(&self, token: ForegroundWindowToken) -> bool {
        crate::is_foreground_window(token)
    }

    fn is_foreground_target_elevated(&self, token: ForegroundWindowToken) -> bool {
        crate::is_foreground_target_elevated(token)
    }

    fn is_secure_event_input_enabled(&self) -> bool {
        crate::is_secure_event_input_enabled()
    }

    fn foreground_app_name(&self) -> Option<String> {
        let info = crate::foreground_window_info();
        info.app_name.or(info.app_id)
    }

    fn simulate_paste(&self) -> Result<(), PlatformError> {
        self.simulate_paste_with_shortcut(PasteShortcut::PrimaryV)
    }

    fn simulate_paste_ctrl_shift_v(&self) -> Result<(), PlatformError> {
        self.simulate_paste_with_shortcut(PasteShortcut::CtrlShiftV)
    }

    fn simulate_key_tap(&self, key: SimulatedKey) -> Result<(), PlatformError> {
        if self.is_secure_event_input_enabled() {
            return Err(PlatformError::SecureInputBlocked);
        }
        let caps = self.capabilities();
        if !caps.accessibility_granted {
            return Err(PlatformError::AccessibilityPermissionDenied);
        }
        if !caps.auto_paste {
            return Err(auto_paste_unavailable_error(&caps));
        }

        match crate::send_native_key_tap(key) {
            Some(res) => res,
            None => Err(PlatformError::Unsupported(
                "native OS key-tap backend unavailable".to_owned(),
            )),
        }
    }

    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool {
        crate::is_hotkey_modifier_held(hotkey_spec)
    }

    fn capabilities(&self) -> PlatformCapabilities {
        crate::detect_capabilities()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use clipboardx_model::ClipboardWatchMode;

    use super::*;

    struct MockBridge {
        caps: PlatformCapabilities,
        foreground_checks: Mutex<VecDeque<bool>>,
        target_elevated: bool,
        secure_input_enabled: bool,
        foreground_app: Option<String>,
        paste_calls: AtomicUsize,
        ctrl_shift_paste_calls: AtomicUsize,
    }

    impl MockBridge {
        fn new(caps: PlatformCapabilities, checks: impl IntoIterator<Item = bool>) -> Self {
            Self {
                caps,
                foreground_checks: Mutex::new(checks.into_iter().collect()),
                target_elevated: false,
                secure_input_enabled: false,
                foreground_app: None,
                paste_calls: AtomicUsize::new(0),
                ctrl_shift_paste_calls: AtomicUsize::new(0),
            }
        }

        fn with_elevated_target(mut self, elevated: bool) -> Self {
            self.target_elevated = elevated;
            self
        }

        fn with_secure_input(mut self, enabled: bool) -> Self {
            self.secure_input_enabled = enabled;
            self
        }

        fn with_foreground_app(mut self, app_name: impl Into<String>) -> Self {
            self.foreground_app = Some(app_name.into());
            self
        }

        fn paste_call_count(&self) -> usize {
            self.paste_calls.load(Ordering::Acquire)
        }

        fn ctrl_shift_paste_call_count(&self) -> usize {
            self.ctrl_shift_paste_calls.load(Ordering::Acquire)
        }
    }

    impl PlatformBridge for MockBridge {
        fn read_clipboard_snapshot(&self) -> Result<Option<ClipboardPayload>, PlatformError> {
            Ok(None)
        }
        fn write_clipboard(&self, _: &ClipboardPayload) -> Result<(), PlatformError> {
            Ok(())
        }
        fn clear_clipboard(&self) -> Result<(), PlatformError> {
            Ok(())
        }
        fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
            None
        }
        fn restore_foreground_window(&self, _: ForegroundWindowToken) -> Result<(), PlatformError> {
            Ok(())
        }
        fn is_foreground_window(&self, _: ForegroundWindowToken) -> bool {
            self.foreground_checks
                .lock()
                .ok()
                .and_then(|mut q| q.pop_front())
                .unwrap_or(false)
        }
        fn is_foreground_target_elevated(&self, _: ForegroundWindowToken) -> bool {
            self.target_elevated
        }
        fn is_secure_event_input_enabled(&self) -> bool {
            self.secure_input_enabled
        }
        fn foreground_app_name(&self) -> Option<String> {
            self.foreground_app.clone()
        }
        fn simulate_paste(&self) -> Result<(), PlatformError> {
            self.paste_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn simulate_paste_ctrl_shift_v(&self) -> Result<(), PlatformError> {
            self.ctrl_shift_paste_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        fn simulate_key_tap(&self, _: SimulatedKey) -> Result<(), PlatformError> {
            Ok(())
        }
        fn is_hotkey_modifier_held(&self, _: &str) -> bool {
            false
        }
        fn capabilities(&self) -> PlatformCapabilities {
            self.caps.clone()
        }
    }

    #[test]
    fn restore_and_verify_succeeds_after_brief_poll_and_final_check() {
        let bridge = MockBridge::new(
            PlatformCapabilities::windows_desktop(),
            [false, false, true, true],
        );
        let res = restore_and_verify_foreground(
            &bridge,
            ForegroundWindowToken(42),
            Duration::from_millis(80),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        assert!(res.is_ok());
    }

    #[test]
    fn restore_and_verify_aborts_if_user_switches_window_before_paste() {
        // First check activates, second (post-settle) check detects user switched away.
        let switched_late = MockBridge::new(PlatformCapabilities::windows_desktop(), [true, false]);
        let res = restore_and_verify_foreground(
            &switched_late,
            ForegroundWindowToken(42),
            Duration::from_millis(30),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        assert!(matches!(res, Err(PlatformError::Window(_))));

        // Never activates within timeout -> also aborts cleanly.
        let never_active = MockBridge::new(PlatformCapabilities::windows_desktop(), [false, false]);
        let res2 = restore_and_verify_foreground(
            &never_active,
            ForegroundWindowToken(42),
            Duration::from_millis(10),
            Duration::from_millis(1),
            Duration::from_millis(0),
        );
        assert!(matches!(res2, Err(PlatformError::Window(_))));
    }

    #[test]
    fn restore_and_verify_skips_token_polling_when_session_lacks_foreground_capture() {
        let mut caps = PlatformCapabilities::linux_wayland(
            false,
            ClipboardWatchMode::WaylandDataControlPolling,
        );
        caps.auto_paste = true;
        let bridge = MockBridge::new(caps, []);
        let res = restore_and_verify_foreground(
            &bridge,
            ForegroundWindowToken(42),
            Duration::from_millis(10),
            Duration::from_millis(1),
            Duration::from_millis(0),
        );
        assert!(res.is_ok());
    }

    #[test]
    fn restore_and_paste_blocks_elevated_uac_target_without_simulating_paste() {
        let elevated = MockBridge::new(PlatformCapabilities::windows_desktop(), [true, true])
            .with_elevated_target(true);
        let err = restore_and_paste_with(
            &elevated,
            ForegroundWindowToken(77),
            Duration::from_millis(20),
            Duration::from_millis(1),
            Duration::from_millis(0),
        );
        assert!(matches!(err, Err(PlatformError::ElevatedTargetBlocked)));
        assert_eq!(elevated.paste_call_count(), 0);
        assert_eq!(
            PlatformError::ElevatedTargetBlocked.to_string(),
            "target window is elevated (UAC); copied to clipboard without simulated paste"
        );

        let normal = MockBridge::new(PlatformCapabilities::windows_desktop(), [true, true])
            .with_elevated_target(false);
        let ok = restore_and_paste_with(
            &normal,
            ForegroundWindowToken(78),
            Duration::from_millis(20),
            Duration::from_millis(1),
            Duration::from_millis(0),
        );
        assert!(ok.is_ok());
        assert_eq!(normal.paste_call_count(), 1);
    }

    #[test]
    fn restore_and_paste_dispatches_ctrl_shift_v_for_linux_and_windows_terminals_only() {
        let linux_term = MockBridge::new(PlatformCapabilities::linux_x11(), [true, true])
            .with_foreground_app("Alacritty");
        assert!(
            restore_and_paste_with(
                &linux_term,
                ForegroundWindowToken(10),
                Duration::from_millis(20),
                Duration::from_millis(1),
                Duration::from_millis(0),
            )
            .is_ok()
        );
        assert_eq!(linux_term.ctrl_shift_paste_call_count(), 1);
        assert_eq!(linux_term.paste_call_count(), 0);

        let win_wezterm = MockBridge::new(PlatformCapabilities::windows_desktop(), [true, true])
            .with_foreground_app("wezterm-gui.exe");
        assert!(
            restore_and_paste_with(
                &win_wezterm,
                ForegroundWindowToken(11),
                Duration::from_millis(20),
                Duration::from_millis(1),
                Duration::from_millis(0),
            )
            .is_ok()
        );
        assert_eq!(win_wezterm.ctrl_shift_paste_call_count(), 1);
        assert_eq!(win_wezterm.paste_call_count(), 0);

        // Windows Terminal, VS Code, and macOS terminals stay on PrimaryV (Ctrl+V / Cmd+V).
        let win_wt = MockBridge::new(PlatformCapabilities::windows_desktop(), [true, true])
            .with_foreground_app("WindowsTerminal.exe");
        assert!(
            restore_and_paste_with(
                &win_wt,
                ForegroundWindowToken(12),
                Duration::from_millis(20),
                Duration::from_millis(1),
                Duration::from_millis(0),
            )
            .is_ok()
        );
        assert_eq!(win_wt.paste_call_count(), 1);
        assert_eq!(win_wt.ctrl_shift_paste_call_count(), 0);

        let mac_kitty = MockBridge::new(PlatformCapabilities::macos_cocoa(true), [true, true])
            .with_foreground_app("kitty");
        assert!(
            restore_and_paste_with(
                &mac_kitty,
                ForegroundWindowToken(13),
                Duration::from_millis(20),
                Duration::from_millis(1),
                Duration::from_millis(0),
            )
            .is_ok()
        );
        assert_eq!(mac_kitty.paste_call_count(), 1);
        assert_eq!(mac_kitty.ctrl_shift_paste_call_count(), 0);
    }

    #[test]
    fn restore_and_paste_blocks_secure_input_and_missing_accessibility_permission() {
        let secure_input = MockBridge::new(PlatformCapabilities::macos_cocoa(true), [true, true])
            .with_secure_input(true);
        let err_secure = restore_and_paste_with(
            &secure_input,
            ForegroundWindowToken(88),
            Duration::from_millis(20),
            Duration::from_millis(1),
            Duration::from_millis(0),
        );
        assert!(matches!(err_secure, Err(PlatformError::SecureInputBlocked)));
        assert_eq!(secure_input.paste_call_count(), 0);

        let no_ax = MockBridge::new(PlatformCapabilities::macos_cocoa(false), [true, true]);
        let err_ax = restore_and_paste_with(
            &no_ax,
            ForegroundWindowToken(89),
            Duration::from_millis(20),
            Duration::from_millis(1),
            Duration::from_millis(0),
        );
        assert!(matches!(
            err_ax,
            Err(PlatformError::AccessibilityPermissionDenied)
        ));
        assert_eq!(no_ax.paste_call_count(), 0);
    }
}
