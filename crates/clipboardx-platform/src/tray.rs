#![forbid(unsafe_code)]

use clipboardx_model::PlatformError;
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const BRAND_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/tray_icon_64.png");

/// Actions triggered from the system tray icon or the custom GPUI tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowOrHide,
    OpenMenu { x: i32, y: i32 },
    TogglePause,
    OpenSettings,
    Quit,
}

/// Manages the persistent minimalist desktop tray icon, routing left-click to direct panel
/// toggle and right-click to our custom borderless GPUI tray context menu.
pub struct TrayService {
    _tray: TrayIcon,
}

impl TrayService {
    pub fn create(
        _show_label: &str,
        _pause_label: &str,
        _settings_label: &str,
        _quit_label: &str,
    ) -> Result<Self, PlatformError> {
        let icon = build_brand_tray_icon()?;
        let tray = TrayIconBuilder::new()
            .with_tooltip("ClipboardX")
            .with_icon(icon)
            .build()
            .map_err(|err| PlatformError::Tray(format!("create tray icon failed: {err}")))?;

        Ok(Self { _tray: tray })
    }

    pub fn set_paused_label(&self, _label: &str) {
        // The custom GPUI tray menu reads live pause status directly on render.
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button,
                button_state: MouseButtonState::Up,
                position,
                ..
            } = ev
            {
                match button {
                    MouseButton::Left => return Some(TrayAction::ShowOrHide),
                    MouseButton::Right => {
                        return Some(TrayAction::OpenMenu {
                            x: position.x.round() as i32,
                            y: position.y.round() as i32,
                        });
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

/// Decodes the embedded 64x64 ClipboardX brand tray icon derived from `assets/brand/app_icon.svg`.
fn build_brand_tray_icon() -> Result<Icon, PlatformError> {
    let decoded = image::load_from_memory(BRAND_TRAY_ICON_PNG)
        .map_err(|err| PlatformError::Tray(format!("decode brand tray icon failed: {err}")))?
        .to_rgba8();
    let (width, height) = decoded.dimensions();
    Icon::from_rgba(decoded.into_raw(), width, height)
        .map_err(|err| PlatformError::Tray(format!("build tray icon pixels failed: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_brand_tray_icon_decodes_to_64x64_rgba() {
        let decoded = image::load_from_memory(BRAND_TRAY_ICON_PNG);
        assert!(decoded.is_ok());
        if let Ok(img) = decoded {
            let rgba = img.to_rgba8();
            assert_eq!(rgba.dimensions(), (64, 64));
        }
    }
}
