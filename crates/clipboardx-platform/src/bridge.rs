#![forbid(unsafe_code)]

#[cfg(all(unix, not(target_os = "macos")))]
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clipboardx_model::{
    ClipboardPayload, ForegroundWindowToken, PlatformBridge, PlatformError, SimulatedKey,
};
#[cfg(all(unix, not(target_os = "macos")))]
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

use crate::clipboard::{clear_clipboard, read_payload_snapshot, write_clipboard_payload};
use crate::ffi;
use crate::privacy::SelfWriteSuppressor;

/// Production desktop implementation of `clipboardx_model::PlatformBridge`.
#[derive(Clone)]
pub struct DesktopPlatformBridge {
    suppressor: SelfWriteSuppressor,
    #[cfg(all(unix, not(target_os = "macos")))]
    enigo: Arc<Mutex<Option<Enigo>>>,
}

impl DesktopPlatformBridge {
    pub fn new(suppressor: SelfWriteSuppressor) -> Self {
        Self {
            suppressor,
            #[cfg(all(unix, not(target_os = "macos")))]
            enigo: Arc::new(Mutex::new(None)),
        }
    }

    pub fn suppressor(&self) -> &SelfWriteSuppressor {
        &self.suppressor
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn with_enigo<F>(&self, f: F) -> Result<(), PlatformError>
    where
        F: FnOnce(&mut Enigo) -> Result<(), PlatformError>,
    {
        let mut guard = self
            .enigo
            .lock()
            .map_err(|_| PlatformError::InputSimulation("enigo mutex poisoned".to_owned()))?;
        if guard.is_none() {
            let instance = Enigo::new(&Settings::default()).map_err(|err| {
                PlatformError::InputSimulation(format!("init enigo failed: {err}"))
            })?;
            *guard = Some(instance);
        }
        let Some(enigo) = guard.as_mut() else {
            return Err(PlatformError::InputSimulation(
                "enigo unavailable".to_owned(),
            ));
        };
        f(enigo)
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
        clear_clipboard()
    }

    fn capture_foreground_window(&self) -> Option<ForegroundWindowToken> {
        ffi::capture_foreground_window()
    }

    fn restore_foreground_window(&self, token: ForegroundWindowToken) -> Result<(), PlatformError> {
        ffi::restore_foreground_window(token)
    }

    fn simulate_paste(&self) -> Result<(), PlatformError> {
        if self.is_restricted_wayland() {
            return Err(PlatformError::Unsupported(
                "Wayland session blocks synthetic paste".to_owned(),
            ));
        }

        // Wait up to 220ms for any held physical shortcut modifiers (Alt / Shift / Win) to
        // release so synthetic Ctrl+V never collides into Ctrl+Alt+V or Ctrl+Shift+V.
        let deadline = Instant::now() + Duration::from_millis(220);
        while ffi::are_any_modifiers_held() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(8));
        }

        // Prefer OS-native atomic virtual-key injection on Windows (`SendInput`) and macOS
        // (`CGEventCreateKeyboardEvent`) so active IME composition cannot swallow `v`, modifier
        // keys cannot get stuck, and background threads never trip macOS HIToolbox queue asserts.
        if let Some(native_res) = ffi::send_native_paste() {
            return native_res;
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            self.with_enigo(|enigo| {
                let modifier = Key::Control;

                enigo
                    .key(modifier, Direction::Press)
                    .map_err(|e| PlatformError::InputSimulation(e.to_string()))?;
                let click_res = enigo
                    .key(Key::Unicode('v'), Direction::Click)
                    .map_err(|e| PlatformError::InputSimulation(e.to_string()));
                let release_res = enigo
                    .key(modifier, Direction::Release)
                    .map_err(|e| PlatformError::InputSimulation(e.to_string()));
                click_res?;
                release_res
            })
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            Err(PlatformError::Unsupported(
                "native OS paste backend unavailable".to_owned(),
            ))
        }
    }

    fn simulate_key_tap(&self, key: SimulatedKey) -> Result<(), PlatformError> {
        if self.is_restricted_wayland() {
            return Err(PlatformError::Unsupported(
                "Wayland session blocks synthetic key taps".to_owned(),
            ));
        }

        if let Some(native_res) = ffi::send_native_key_tap(key) {
            return native_res;
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let target = match key {
                SimulatedKey::Tab => Key::Tab,
                SimulatedKey::Enter => Key::Return,
            };

            self.with_enigo(|enigo| {
                enigo
                    .key(target, Direction::Click)
                    .map_err(|e| PlatformError::InputSimulation(e.to_string()))
            })
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            Err(PlatformError::Unsupported(
                "native OS key-tap backend unavailable".to_owned(),
            ))
        }
    }

    fn is_hotkey_modifier_held(&self, hotkey_spec: &str) -> bool {
        ffi::is_hotkey_modifier_held(hotkey_spec)
    }

    fn is_restricted_wayland(&self) -> bool {
        ffi::is_restricted_wayland()
    }
}
