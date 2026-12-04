#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clipboardx_model::AppConfig;
use clipboardx_platform_shared::{
    is_linux_confidential_target_name, is_macos_confidential_pasteboard_type,
    is_windows_presence_confidential_format,
};

const MAX_TRACKED_SEQUENCES: usize = 32;
const MAX_TRACKED_FINGERPRINTS: usize = 16;
const MAX_SEQUENCE_SPAN: u64 = 16;

/// Prevents self-capture infinite loops when ClipboardX writes a history item
/// or autofill credential back to the OS clipboard.
///
/// Uses a dual-layer defense:
/// 1. **OS Clipboard Sequence Channel** (Windows `GetClipboardSequenceNumber`, macOS
///    `NSPasteboard.changeCount`): suppresses exact self-written sequence numbers so any
///    subsequent user copy immediately increments the sequence and is captured with zero loss.
/// 2. **Content Fingerprint Fallback** (Linux / platforms without sequence counters): suppresses
///    matching payload hashes and normalized content fingerprints without a blanket wildcard.
#[derive(Debug, Clone, Default)]
pub struct SelfWriteSuppressor {
    inner: Arc<Mutex<SuppressorState>>,
}

#[derive(Debug, Default)]
struct SuppressorState {
    writing_in_progress: usize,
    sequences: Vec<(u64, Instant)>,
    hashes: Vec<SuppressedEntry>,
    wildcard_until: Option<Instant>,
}

#[derive(Debug, Clone)]
struct SuppressedEntry {
    hash: String,
    expires_at: Instant,
}

/// RAII guard marking an active self-write critical section so racing OS clipboard-change
/// notifications that arrive before `finish_write` registers `post_seq` are never misclassified.
pub struct SelfWriteInProgressGuard {
    inner: Arc<Mutex<SuppressorState>>,
}

impl Drop for SelfWriteInProgressGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.writing_in_progress = guard.writing_in_progress.saturating_sub(1);
        }
    }
}

impl SelfWriteSuppressor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the beginning of an OS clipboard write critical section until the returned guard drops.
    pub fn begin_write(&self) -> SelfWriteInProgressGuard {
        if let Ok(mut guard) = self.inner.lock() {
            guard.writing_in_progress = guard.writing_in_progress.saturating_add(1);
        }
        SelfWriteInProgressGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Registers an exact OS clipboard sequence number as self-written for `ttl`.
    pub fn suppress_sequence(&self, seq: u64, ttl: Duration) {
        let now = Instant::now();
        let expires_at = now + ttl;
        if let Ok(mut guard) = self.inner.lock() {
            guard.sequences.retain(|(_, exp)| *exp > now);
            if let Some((_, existing_exp)) = guard.sequences.iter_mut().find(|(s, _)| *s == seq) {
                *existing_exp = (*existing_exp).max(expires_at);
            } else {
                if guard.sequences.len() >= MAX_TRACKED_SEQUENCES {
                    guard.sequences.remove(0);
                }
                guard.sequences.push((seq, expires_at));
            }
        }
    }

    /// Registers every OS clipboard sequence number transitioned during a single atomic self-write
    /// (for example `EmptyClipboard` + `SetClipboardData` advancing the sequence by 2).
    pub fn suppress_sequence_range(
        &self,
        pre_seq: Option<u64>,
        post_seq: Option<u64>,
        ttl: Duration,
    ) {
        let Some(end) = post_seq else {
            return;
        };
        if let Some(start) = pre_seq
            && end > start
            && end - start <= MAX_SEQUENCE_SPAN
        {
            for seq in (start + 1)..=end {
                self.suppress_sequence(seq, ttl);
            }
        } else {
            self.suppress_sequence(end, ttl);
        }
    }

    /// Returns `true` if a clipboard change event observed at `current_seq` belongs to an in-flight
    /// or recently registered ClipboardX self-write.
    pub fn should_ignore_sequence(&self, current_seq: Option<u64>) -> bool {
        let now = Instant::now();
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        guard.sequences.retain(|(_, exp)| *exp > now);
        if guard.writing_in_progress > 0 {
            return true;
        }
        let Some(seq) = current_seq else {
            return false;
        };
        guard.sequences.iter().any(|(s, _)| *s == seq)
    }

    /// Marks `hash` (or a content fingerprint) as originating from ClipboardX for the next `ttl`.
    pub fn suppress_for(&self, hash: String, ttl: Duration) {
        if hash == "*" {
            self.suppress_all_for(ttl);
            return;
        }
        let now = Instant::now();
        let expires_at = now + ttl;
        if let Ok(mut guard) = self.inner.lock() {
            guard.hashes.retain(|entry| entry.expires_at > now);
            if let Some(existing) = guard.hashes.iter_mut().find(|entry| entry.hash == hash) {
                existing.expires_at = existing.expires_at.max(expires_at);
            } else {
                if guard.hashes.len() >= MAX_TRACKED_FINGERPRINTS {
                    guard.hashes.remove(0);
                }
                guard.hashes.push(SuppressedEntry { hash, expires_at });
            }
        }
    }

    /// Suppresses all incoming clipboard events unconditionally for `ttl` (used during credential autofill).
    pub fn suppress_all_for(&self, ttl: Duration) {
        let expires_at = Instant::now() + ttl;
        if let Ok(mut guard) = self.inner.lock() {
            guard.wildcard_until = Some(match guard.wildcard_until {
                Some(existing) => existing.max(expires_at),
                None => expires_at,
            });
        }
    }

    /// Clears any active blanket wildcard window while preserving exact sequence/hash entries.
    pub fn clear_wildcard(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.wildcard_until = None;
        }
    }

    /// Returns `true` if an incoming clipboard event with `hash` should be ignored.
    pub fn should_ignore(&self, hash: &str) -> bool {
        self.should_ignore_any(&[hash])
    }

    /// Returns `true` if an incoming clipboard event matching any candidate fingerprint should be ignored.
    pub fn should_ignore_any(&self, fingerprints: &[&str]) -> bool {
        let now = Instant::now();
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        if let Some(until) = guard.wildcard_until {
            if now <= until {
                return true;
            }
            guard.wildcard_until = None;
        }
        guard.hashes.retain(|entry| entry.expires_at > now);
        fingerprints
            .iter()
            .any(|fp| guard.hashes.iter().any(|entry| entry.hash == *fp))
    }
}

/// Runtime privacy and pause gate consulted before persisting any clipboard capture.
#[derive(Debug, Clone)]
pub struct CaptureGate {
    paused_until: Arc<Mutex<Option<PausedState>>>,
    blacklist: Arc<Mutex<Vec<String>>>,
    ignore_confidential: Arc<Mutex<bool>>,
}

#[derive(Debug, Clone, Copy)]
enum PausedState {
    Indefinite,
    Until(Instant),
}

impl CaptureGate {
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            paused_until: Arc::new(Mutex::new(None)),
            blacklist: Arc::new(Mutex::new(config.app_blacklist.clone())),
            ignore_confidential: Arc::new(Mutex::new(config.ignore_confidential_clipboard)),
        }
    }

    pub fn update_from_config(&self, config: &AppConfig) {
        if let Ok(mut bl) = self.blacklist.lock() {
            *bl = config.app_blacklist.clone();
        }
        if let Ok(mut ic) = self.ignore_confidential.lock() {
            *ic = config.ignore_confidential_clipboard;
        }
    }

    pub fn pause_indefinitely(&self) {
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = Some(PausedState::Indefinite);
        }
    }

    pub fn pause_for(&self, duration: Duration) {
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = Some(PausedState::Until(Instant::now() + duration));
        }
    }

    pub fn resume(&self) {
        if let Ok(mut guard) = self.paused_until.lock() {
            *guard = None;
        }
    }

    pub fn is_paused(&self) -> bool {
        let Ok(mut guard) = self.paused_until.lock() else {
            return false;
        };
        match *guard {
            None => false,
            Some(PausedState::Indefinite) => true,
            Some(PausedState::Until(until)) => {
                if Instant::now() >= until {
                    *guard = None;
                    false
                } else {
                    true
                }
            }
        }
    }

    /// Evaluates whether capture should be skipped due to pause, OS confidentiality,
    /// or application blacklist rules.
    pub fn should_skip_capture(
        &self,
        source_app_name: Option<&str>,
        source_app_id: Option<&str>,
        formats: &[String],
    ) -> bool {
        self.should_skip_capture_with_os_marker(
            source_app_name,
            source_app_id,
            formats,
            crate::has_confidential_clipboard_marker(),
        )
    }

    fn should_skip_capture_with_os_marker(
        &self,
        source_app_name: Option<&str>,
        source_app_id: Option<&str>,
        formats: &[String],
        os_confidential: bool,
    ) -> bool {
        if self.is_paused() {
            return true;
        }

        let check_confidential = self.ignore_confidential.lock().map(|g| *g).unwrap_or(true);

        if check_confidential {
            if os_confidential {
                return true;
            }
            // Cross-platform SSOT privacy format check (macOS NSPasteboard / Linux X11 & Wayland
            // / Windows presence-only formats; Windows DWORD-flag formats are probed by OS backend).
            for fmt in formats {
                if is_macos_confidential_pasteboard_type(fmt)
                    || is_linux_confidential_target_name(fmt)
                    || is_windows_presence_confidential_format(fmt)
                {
                    return true;
                }
                let low = fmt.to_ascii_lowercase();
                if low.contains("concealedtype")
                    || low.contains("transienttype")
                    || low.contains("autogeneratedtype")
                    || low.contains("onepassword")
                    || low.contains("passwordmanagerhint")
                    || low.contains("excludeclipboardcontent")
                {
                    return true;
                }
            }
        }

        if let Ok(bl) = self.blacklist.lock() {
            for blocked in bl.iter() {
                let b_low = blocked.trim().to_ascii_lowercase();
                if b_low.is_empty() {
                    continue;
                }
                if let Some(name) = source_app_name
                    && name.to_ascii_lowercase().contains(&b_low)
                {
                    return true;
                }
                if let Some(id) = source_app_id
                    && id.to_ascii_lowercase().contains(&b_low)
                {
                    return true;
                }
            }
        }

        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppressor_tracks_exact_sequences_without_swallowing_next_user_copy() {
        let sup = SelfWriteSuppressor::new();
        {
            let _guard = sup.begin_write();
            assert!(sup.should_ignore_sequence(Some(101)));
            assert!(sup.should_ignore_sequence(None));
        }

        sup.suppress_sequence_range(Some(100), Some(102), Duration::from_secs(2));
        assert!(!sup.should_ignore_sequence(Some(100)));
        assert!(sup.should_ignore_sequence(Some(101)));
        assert!(sup.should_ignore_sequence(Some(102)));
        // Immediate next user copy bumps sequence to 103 and must NOT be swallowed.
        assert!(!sup.should_ignore_sequence(Some(103)));
        assert!(!sup.should_ignore_sequence(None));
    }

    #[test]
    fn suppressor_ignores_matching_hashes_fingerprints_and_explicit_wildcard() {
        let sup = SelfWriteSuppressor::new();
        sup.suppress_for("abc123".to_owned(), Duration::from_secs(2));
        sup.suppress_for("img_dims:800x600".to_owned(), Duration::from_secs(2));
        assert!(sup.should_ignore("abc123"));
        assert!(sup.should_ignore_any(&["different_hash", "img_dims:800x600"]));
        assert!(!sup.should_ignore("other"));

        sup.suppress_all_for(Duration::from_secs(2));
        assert!(sup.should_ignore("anything"));
        sup.clear_wildcard();
        assert!(!sup.should_ignore("anything"));
        assert!(sup.should_ignore("abc123"));
    }

    #[test]
    fn capture_gate_skips_blacklisted_and_confidential() {
        let cfg = AppConfig {
            app_blacklist: vec!["SecretVaultApp".to_owned()],
            ..Default::default()
        };
        let gate = CaptureGate::from_config(&cfg);
        assert!(gate.should_skip_capture_with_os_marker(Some("SecretVaultApp"), None, &[], false));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Notes"),
            None,
            &["org.nspasteboard.ConcealedType".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Notes"),
            None,
            &["de.petermaurer.TransientPasteboardType".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Notes"),
            None,
            &["x-kde-passwordManagerHint".to_owned()],
            false
        ));
        assert!(gate.should_skip_capture_with_os_marker(
            Some("Editor"),
            None,
            &["CF_UNICODETEXT".to_owned()],
            true
        ));
        assert!(!gate.should_skip_capture_with_os_marker(
            Some("Editor"),
            None,
            &["CF_UNICODETEXT".to_owned()],
            false
        ));
    }
}
