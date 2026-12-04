#![forbid(unsafe_code)]

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clipboard_rs::common::RustImage;
use clipboard_rs::{
    Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
    ContentFormat, RustImageData, WatcherShutdown,
};
use clipboardx_model::{
    CapturedClipboardEvent, ClipboardEventHandler, ClipboardPayload, PlatformError,
};
use clipboardx_platform_shared::{
    clipboard_read_backoff_ms_for_app, has_delay_saving_format, is_heavy_deferred_design_format,
};
use image::ImageFormat;
use sha2::{Digest, Sha256};

use crate::privacy::{CaptureGate, SelfWriteSuppressor};

const CLIPBOARD_LOCK_MAX_ATTEMPTS: usize = 6;
const CLIPBOARD_LOCK_RETRY_DELAY: Duration = Duration::from_millis(15);
const SEQUENCE_SUPPRESS_TTL: Duration = Duration::from_secs(5);
const FALLBACK_FINGERPRINT_TTL: Duration = Duration::from_millis(900);
const DELAY_SAVING_BACKOFF_MS: u64 = 100;

/// Hard byte ceiling (`16 MiB`) for text, HTML, and RTF clipboard payloads so huge Office /
/// Excel selections cannot stall the watcher thread or bloat SQLite (Ditto #181).
pub const MAX_CLIP_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Byte length threshold above which Wayland change probing hashes head/mid/tail slices
/// instead of hashing multi-megabyte raw image payloads in full.
#[cfg(any(target_os = "linux", test))]
const WAYLAND_SAMPLE_THRESHOLD: usize = 16 * 1024;
#[cfg(any(target_os = "linux", test))]
const WAYLAND_SAMPLE_SLICE: usize = 4 * 1024;

fn retry_clipboard_op<T, E, F>(mut op: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    retry_clipboard_op_with(
        CLIPBOARD_LOCK_MAX_ATTEMPTS,
        CLIPBOARD_LOCK_RETRY_DELAY,
        &mut op,
        thread::sleep,
    )
}

fn retry_clipboard_op_with<T, E, F, S>(
    max_attempts: usize,
    delay: Duration,
    mut op: F,
    mut sleep_fn: S,
) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
    S: FnMut(Duration),
{
    let attempts = max_attempts.max(1);
    let mut attempt = 0;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) => {
                attempt += 1;
                if attempt >= attempts {
                    return Err(err);
                }
                sleep_fn(delay);
            }
        }
    }
}

const fn next_watcher_backoff_ms(attempt: u32) -> u64 {
    match attempt {
        0 => 250,
        1 => 500,
        2 => 1_000,
        _ => 2_000,
    }
}

enum WatcherBackend {
    Native {
        stop_flag: Arc<AtomicBool>,
        shutdown_slot: Arc<Mutex<Option<WatcherShutdown>>>,
    },
    #[cfg(target_os = "linux")]
    WaylandPolling(Arc<AtomicBool>),
}

/// Guard handle that stops the background clipboard watcher when dropped.
pub struct ClipboardWatcherHandle {
    backend: Option<WatcherBackend>,
}

impl Drop for ClipboardWatcherHandle {
    fn drop(&mut self) {
        match self.backend.take() {
            Some(WatcherBackend::Native {
                stop_flag,
                shutdown_slot,
            }) => {
                stop_flag.store(true, Ordering::Release);
                if let Ok(mut slot) = shutdown_slot.lock()
                    && let Some(shutdown) = slot.take()
                {
                    shutdown.stop();
                }
            }
            #[cfg(target_os = "linux")]
            Some(WatcherBackend::WaylandPolling(stop_flag)) => {
                stop_flag.store(true, Ordering::Release);
            }
            None => {}
        }
    }
}

/// Synchronizes the clipboard baseline upon resuming from a paused state so items copied while
/// paused are never retroactively ingested into history (`CopyQ #3787`).
pub fn sync_resume_baseline(gate: &CaptureGate, suppressor: &SelfWriteSuppressor) {
    gate.sync_resume_baseline(suppressor);
}

fn clipboard_backoff_ms_for_window(app_name: Option<&str>, app_id: Option<&str>) -> u64 {
    let from_name = app_name.map(clipboard_read_backoff_ms_for_app).unwrap_or(0);
    let from_id = app_id.map(clipboard_read_backoff_ms_for_app).unwrap_or(0);
    from_name.max(from_id)
}

const fn is_clipboard_sequence_superseded(
    entry_seq: Option<u64>,
    current_seq: Option<u64>,
) -> bool {
    match (entry_seq, current_seq) {
        (Some(before), Some(after)) => after != before,
        _ => false,
    }
}

fn should_skip_deferred_image_read(deferred_word_link_object: bool, formats: &[String]) -> bool {
    deferred_word_link_object
        || formats
            .iter()
            .any(|fmt| is_heavy_deferred_design_format(fmt))
}

#[cfg(any(target_os = "windows", test))]
fn write_windows_png_with_fallback<E, MultiFn, FallbackFn>(
    mut write_multi: MultiFn,
    mut write_fallback: FallbackFn,
) -> Result<bool, E>
where
    MultiFn: FnMut() -> Result<(), E>,
    FallbackFn: FnMut() -> Result<(), E>,
{
    match write_multi() {
        Ok(()) => Ok(true),
        Err(_) => {
            write_fallback()?;
            Ok(false)
        }
    }
}

#[derive(Clone)]
struct HandlerAdapter {
    gate: CaptureGate,
    suppressor: SelfWriteSuppressor,
    on_event: Arc<ClipboardEventHandler>,
}

impl ClipboardHandler for HandlerAdapter {
    fn on_clipboard_change(&mut self) {
        // Fast-path 0: zero clipboard I/O while capture is paused.
        if self.gate.is_paused() {
            return;
        }

        // Fast-path 1: check exact OS clipboard sequence number before opening the clipboard or
        // decoding any large image payload so self-writes cost zero I/O or PNG work.
        let entry_seq = crate::clipboard_sequence_number();
        if self.suppressor.should_ignore_sequence(entry_seq) {
            return;
        }

        // Fast-path 2: honor one-shot "ignore next copy" armed by the user before reading payloads.
        if self.gate.take_ignore_next_once() {
            if let Some(seq) = entry_seq {
                self.suppressor
                    .suppress_sequence(seq, SEQUENCE_SUPPRESS_TTL);
            }
            return;
        }

        let win_info = crate::foreground_window_info();
        let app_backoff_ms = clipboard_backoff_ms_for_window(
            win_info.app_name.as_deref(),
            win_info.app_id.as_deref(),
        );
        if app_backoff_ms > 0 {
            thread::sleep(Duration::from_millis(app_backoff_ms));
            let after_seq = crate::clipboard_sequence_number();
            if is_clipboard_sequence_superseded(entry_seq, after_seq)
                || self.suppressor.should_ignore_sequence(after_seq)
            {
                return;
            }
        }

        let mut delay_saving_backed_off = app_backoff_ms > 0;
        let captured = retry_clipboard_op(|| {
            if self.gate.is_paused() {
                return Ok(None);
            }
            let ctx = ClipboardContext::new().map_err(|err| err.to_string())?;
            let formats = ctx.available_formats().unwrap_or_default();
            if !delay_saving_backed_off && has_delay_saving_format(&formats) {
                delay_saving_backed_off = true;
                drop(ctx);
                thread::sleep(Duration::from_millis(DELAY_SAVING_BACKOFF_MS));
                let after_seq = crate::clipboard_sequence_number();
                if is_clipboard_sequence_superseded(entry_seq, after_seq)
                    || self.suppressor.should_ignore_sequence(after_seq)
                {
                    return Ok(None);
                }
                return Err("delay-saving clipboard format backoff".to_owned());
            }
            if self.gate.should_skip_capture_for_window(
                win_info.app_name.as_deref(),
                win_info.app_id.as_deref(),
                win_info.window_title.as_deref(),
                &formats,
            ) {
                return Ok(None);
            }
            match read_clipboard_payload_outcome(
                &ctx,
                win_info.app_name.as_deref(),
                win_info.app_id.as_deref(),
                &formats,
            ) {
                ClipboardReadOutcome::Captured(payload, hash) => Ok(Some((payload, hash))),
                ClipboardReadOutcome::Skipped => Ok(None),
                ClipboardReadOutcome::Empty => {
                    if !formats.is_empty() {
                        Err("transient empty clipboard read while formats advertised".to_owned())
                    } else {
                        Ok(None)
                    }
                }
            }
        });

        let Ok(Some((payload, hash))) = captured else {
            return;
        };

        // Re-check pause/sequence after reading in case state changed concurrently, and check
        // content fingerprints for platforms without OS sequence counters (Linux).
        if self.gate.is_paused()
            || self
                .suppressor
                .should_ignore_sequence(crate::clipboard_sequence_number())
        {
            return;
        }
        let secondary_fp = secondary_payload_fingerprint(&payload);
        let ignored = match secondary_fp.as_deref() {
            Some(sec) => self.suppressor.should_ignore_any(&[hash.as_str(), sec]),
            None => self.suppressor.should_ignore(&hash),
        };
        if ignored {
            return;
        }

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        (self.on_event)(CapturedClipboardEvent {
            payload,
            source_app_name: win_info.app_name,
            source_app_id: win_info.app_id,
            captured_at_ms: now_ms,
        });
    }
}

fn sleep_interruptible(stop_flag: &AtomicBool, total_ms: u64) -> bool {
    const SLICE_MS: u64 = 50;
    let mut slept = 0u64;
    while slept < total_ms {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let step = (total_ms - slept).min(SLICE_MS);
        thread::sleep(Duration::from_millis(step));
        slept += step;
    }
    !stop_flag.load(Ordering::Acquire)
}

/// Starts the background OS clipboard watcher thread with automatic recovery if the OS watcher
/// exits unexpectedly (e.g. RDP switch, Explorer restart, or sleep/resume).
pub fn start_clipboard_watcher(
    gate: CaptureGate,
    suppressor: SelfWriteSuppressor,
    on_event: ClipboardEventHandler,
) -> Result<ClipboardWatcherHandle, PlatformError> {
    #[cfg(target_os = "linux")]
    if clipboardx_platform_shared::is_wayland_env_from_process()
        && let Ok(initial_ctx) = ClipboardContext::new()
    {
        return start_wayland_polling_watcher(initial_ctx, gate, suppressor, on_event);
    }

    let handler = HandlerAdapter {
        gate,
        suppressor,
        on_event: Arc::new(on_event),
    };
    let mut initial_watcher = ClipboardWatcherContext::new()
        .map_err(|err| PlatformError::Clipboard(format!("init clipboard watcher failed: {err}")))?;
    let initial_shutdown = initial_watcher.get_shutdown_channel();
    initial_watcher.add_handler(handler.clone());

    let stop_flag = Arc::new(AtomicBool::new(false));
    let shutdown_slot = Arc::new(Mutex::new(Some(initial_shutdown)));
    let worker_stop = Arc::clone(&stop_flag);
    let worker_shutdown = Arc::clone(&shutdown_slot);

    thread::Builder::new()
        .name("clipboardx-watcher".to_owned())
        .spawn(move || {
            let mut next_watcher = Some(initial_watcher);
            let mut restart_attempt: u32 = 0;

            while !worker_stop.load(Ordering::Acquire) {
                let mut watcher = match next_watcher.take() {
                    Some(w) => w,
                    None => match ClipboardWatcherContext::new() {
                        Ok(mut w) => {
                            let shutdown = w.get_shutdown_channel();
                            w.add_handler(handler.clone());
                            if let Ok(mut slot) = worker_shutdown.lock() {
                                *slot = Some(shutdown);
                            }
                            if worker_stop.load(Ordering::Acquire) {
                                if let Ok(mut slot) = worker_shutdown.lock()
                                    && let Some(s) = slot.take()
                                {
                                    s.stop();
                                }
                                break;
                            }
                            w
                        }
                        Err(err) => {
                            tracing::warn!(
                                attempt = restart_attempt,
                                error = %err,
                                "failed to reinitialize clipboard watcher; retrying"
                            );
                            let delay = next_watcher_backoff_ms(restart_attempt);
                            restart_attempt = restart_attempt.saturating_add(1);
                            if !sleep_interruptible(&worker_stop, delay) {
                                break;
                            }
                            continue;
                        }
                    },
                };

                let started_at = std::time::Instant::now();
                watcher.start_watch();

                if worker_stop.load(Ordering::Acquire) {
                    break;
                }

                // Reset backoff when the watcher ran stably for at least 10 seconds before exiting.
                if started_at.elapsed() >= Duration::from_secs(10) {
                    restart_attempt = 0;
                }
                let delay = next_watcher_backoff_ms(restart_attempt);
                restart_attempt = restart_attempt.saturating_add(1);
                tracing::warn!(
                    retry_delay_ms = delay,
                    "clipboard watcher exited unexpectedly; restarting"
                );
                if !sleep_interruptible(&worker_stop, delay) {
                    break;
                }
            }
        })
        .map_err(|err| PlatformError::Clipboard(format!("spawn watcher thread failed: {err}")))?;

    Ok(ClipboardWatcherHandle {
        backend: Some(WatcherBackend::Native {
            stop_flag,
            shutdown_slot,
        }),
    })
}

/// Adaptive throttle state for Wayland pure-image clipboard polling so stationary multi-megabyte
/// screenshots do not repeatedly haul raw `image/png` bytes over Wayland IPC every 350ms.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WaylandImagePollThrottle {
    unchanged_image_probes: u32,
    ticks_since_image_probe: u32,
}

#[cfg(any(target_os = "linux", test))]
impl WaylandImagePollThrottle {
    /// Returns the number of base ticks to wait between consecutive `image/png` buffer probes
    /// while the clipboard MIME list remains unchanged.
    const fn current_stride(&self) -> u32 {
        match self.unchanged_image_probes {
            0..=1 => 1, // 350ms right after a change so rapid back-to-back screenshots catch fast
            2..=5 => 3, // 1050ms once stationary
            _ => 6,     // 2100ms while idle on the same image
        }
    }

    fn should_probe_image_now(&mut self) -> bool {
        self.ticks_since_image_probe = self.ticks_since_image_probe.saturating_add(1);
        if self.ticks_since_image_probe >= self.current_stride() {
            self.ticks_since_image_probe = 0;
            true
        } else {
            false
        }
    }

    fn record_image_unchanged(&mut self) {
        self.unchanged_image_probes = self.unchanged_image_probes.saturating_add(1);
    }

    fn reset(&mut self) {
        self.unchanged_image_probes = 0;
        self.ticks_since_image_probe = 0;
    }
}

#[cfg(any(target_os = "linux", test))]
const fn should_resync_wayland_baseline(
    was_paused: bool,
    seen_epoch: u64,
    current_epoch: u64,
) -> bool {
    was_paused || current_epoch != seen_epoch
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WaylandProbeSnapshot {
    formats_hash: [u8; 32],
    light_fingerprint: Option<[u8; 32]>,
    image_fingerprint: Option<[u8; 32]>,
}

/// On Linux Wayland (`wlr-data-control` / `ext-data-control`), `clipboard-rs`'s built-in watcher
/// only compares MIME type lists and plain text, which misses consecutive copies of different
/// `image/png` images or `text/uri-list` file selections. This lightweight watcher probes MIME
/// lists and text-class payloads first, and throttles/samples pure-image `image/png` probes
/// without ever decoding PNG pixels when idle.
#[cfg(target_os = "linux")]
fn start_wayland_polling_watcher(
    initial_ctx: ClipboardContext,
    gate: CaptureGate,
    suppressor: SelfWriteSuppressor,
    on_event: ClipboardEventHandler,
) -> Result<ClipboardWatcherHandle, PlatformError> {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop_flag);
    let mut handler = HandlerAdapter {
        gate,
        suppressor,
        on_event: Arc::new(on_event),
    };

    thread::Builder::new()
        .name("clipboardx-wayland-watcher".to_owned())
        .spawn(move || {
            const POLL_INTERVAL_MS: u64 = 350;

            let mut throttle = WaylandImagePollThrottle::default();
            let mut was_paused = handler.gate.is_paused();
            let mut seen_resume_epoch = handler.gate.resume_baseline_epoch();
            let mut last_snapshot = if was_paused {
                None
            } else {
                probe_wayland_snapshot(&initial_ctx, None, &mut throttle)
            };
            drop(initial_ctx);

            while !stop_worker.load(Ordering::Acquire) {
                if !sleep_interruptible(&stop_worker, POLL_INTERVAL_MS) {
                    return;
                }

                // Zero clipboard I/O while paused.
                if handler.gate.is_paused() {
                    was_paused = true;
                    continue;
                }

                let current_epoch = handler.gate.resume_baseline_epoch();
                let Ok(ctx) = ClipboardContext::new() else {
                    continue;
                };
                if should_resync_wayland_baseline(was_paused, seen_resume_epoch, current_epoch) {
                    throttle.reset();
                    last_snapshot = probe_wayland_snapshot(&ctx, None, &mut throttle);
                    was_paused = false;
                    seen_resume_epoch = current_epoch;
                    continue;
                }

                let next_snapshot =
                    probe_wayland_snapshot(&ctx, last_snapshot.as_ref(), &mut throttle);
                if next_snapshot != last_snapshot {
                    let has_content = next_snapshot.is_some();
                    last_snapshot = next_snapshot;
                    throttle.reset();
                    if has_content {
                        handler.on_clipboard_change();
                    }
                }
            }
        })
        .map_err(|err| {
            PlatformError::Clipboard(format!("spawn wayland watcher thread failed: {err}"))
        })?;

    Ok(ClipboardWatcherHandle {
        backend: Some(WatcherBackend::WaylandPolling(stop_flag)),
    })
}

#[cfg(target_os = "linux")]
fn probe_wayland_snapshot(
    ctx: &ClipboardContext,
    previous: Option<&WaylandProbeSnapshot>,
    throttle: &mut WaylandImagePollThrottle,
) -> Option<WaylandProbeSnapshot> {
    let formats = ctx.available_formats().ok()?;
    let formats_hash = compute_formats_hash(&formats)?;
    let probe_mimes = collect_probe_mimes(&formats);

    let mut light_buffers: Vec<(&'static str, Vec<u8>)> = Vec::with_capacity(probe_mimes.len());
    let mut has_image_png = false;

    for mime in probe_mimes {
        if mime == "image/png" {
            has_image_png = true;
            continue;
        }
        let bytes = if mime == "text/plain" {
            ctx.get_text().ok().map(String::into_bytes)
        } else {
            ctx.get_buffer(mime).ok()
        };
        if let Some(data) = bytes {
            light_buffers.push((mime, data));
        }
    }

    let borrowed_light: Vec<(&str, &[u8])> = light_buffers
        .iter()
        .map(|(mime, data)| (*mime, data.as_slice()))
        .collect();
    let light_fingerprint = if borrowed_light.is_empty() {
        None
    } else {
        compute_probe_fingerprint(&formats, &borrowed_light)
    };

    let same_formats_and_light = previous.is_some_and(|prev| {
        prev.formats_hash == formats_hash && prev.light_fingerprint == light_fingerprint
    });

    // Only pull raw `image/png` bytes when `image/png` is advertised AND either:
    // - the MIME set / light payloads changed, OR
    // - no text/HTML/URI-list payload exists and the adaptive image throttle permits a probe.
    let image_fingerprint = if !has_image_png {
        None
    } else if !same_formats_and_light {
        throttle.reset();
        ctx.get_buffer("image/png")
            .ok()
            .and_then(|raw| compute_probe_fingerprint(&formats, &[("image/png", raw.as_slice())]))
    } else if !light_buffers.is_empty() {
        // Rich text / HTML / URI-list alongside an auxiliary bitmap: avoid pulling multi-MB PNGs
        // on every idle tick when the text/HTML representation is completely unchanged.
        previous.and_then(|prev| prev.image_fingerprint)
    } else if throttle.should_probe_image_now() {
        let next_img_fp = ctx
            .get_buffer("image/png")
            .ok()
            .and_then(|raw| compute_probe_fingerprint(&formats, &[("image/png", raw.as_slice())]));
        if previous.is_some_and(|prev| prev.image_fingerprint == next_img_fp) {
            throttle.record_image_unchanged();
        } else {
            throttle.reset();
        }
        next_img_fp
    } else {
        previous.and_then(|prev| prev.image_fingerprint)
    };

    Some(WaylandProbeSnapshot {
        formats_hash,
        light_fingerprint,
        image_fingerprint,
    })
}

#[cfg(any(target_os = "linux", test))]
fn collect_probe_mimes(formats: &[String]) -> Vec<&'static str> {
    let mut selected = Vec::with_capacity(5);
    if formats.iter().any(|f| f == "text/uri-list") {
        selected.push("text/uri-list");
    }
    if formats.iter().any(|f| f.starts_with("text/plain")) {
        selected.push("text/plain");
    }
    if formats.iter().any(|f| f == "text/html") {
        selected.push("text/html");
    }
    if formats.iter().any(|f| f == "text/rtf") {
        selected.push("text/rtf");
    }
    if formats.iter().any(|f| f == "image/png") {
        selected.push("image/png");
    }
    selected
}

#[cfg(any(target_os = "linux", test))]
fn compute_formats_hash(formats: &[String]) -> Option<[u8; 32]> {
    if formats.is_empty() {
        return None;
    }
    let mut sorted_formats: Vec<&str> = formats.iter().map(String::as_str).collect();
    sorted_formats.sort_unstable();
    sorted_formats.dedup();

    let mut hasher = Sha256::new();
    hasher.update(b"formats:");
    for fmt in sorted_formats {
        hasher.update((fmt.len() as u64).to_le_bytes());
        hasher.update(fmt.as_bytes());
    }
    Some(hasher.finalize().into())
}

#[cfg(any(target_os = "linux", test))]
fn update_sampled_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    if bytes.len() <= WAYLAND_SAMPLE_THRESHOLD {
        hasher.update(bytes);
        return;
    }
    let mid_start = bytes.len() / 2 - WAYLAND_SAMPLE_SLICE / 2;
    let tail_start = bytes.len() - WAYLAND_SAMPLE_SLICE;
    hasher.update(&bytes[..WAYLAND_SAMPLE_SLICE]);
    hasher.update(&bytes[mid_start..mid_start + WAYLAND_SAMPLE_SLICE]);
    hasher.update(&bytes[tail_start..]);
}

#[cfg(any(target_os = "linux", test))]
fn compute_probe_fingerprint(formats: &[String], buffers: &[(&str, &[u8])]) -> Option<[u8; 32]> {
    let formats_hash = compute_formats_hash(formats)?;

    let mut hasher = Sha256::new();
    hasher.update(b"formats_digest:");
    hasher.update(formats_hash);
    hasher.update(b"payloads:");
    for (mime, bytes) in buffers {
        hasher.update((mime.len() as u64).to_le_bytes());
        hasher.update(mime.as_bytes());
        update_sampled_bytes(&mut hasher, bytes);
    }
    Some(hasher.finalize().into())
}

pub fn read_payload_snapshot() -> Result<Option<ClipboardPayload>, PlatformError> {
    retry_clipboard_op(|| {
        let ctx = ClipboardContext::new()
            .map_err(|err| PlatformError::Clipboard(format!("open clipboard failed: {err}")))?;
        Ok(read_clipboard_payload(&ctx, None, None).map(|(payload, _)| payload))
    })
}

pub fn clear_clipboard() -> Result<(), PlatformError> {
    retry_clipboard_op(|| {
        let ctx = ClipboardContext::new()
            .map_err(|err| PlatformError::Clipboard(format!("open clipboard failed: {err}")))?;
        ctx.clear()
            .map_err(|err| PlatformError::Clipboard(format!("clear clipboard failed: {err}")))
    })
}

pub(crate) fn clear_clipboard_with_suppressor(
    suppressor: &SelfWriteSuppressor,
) -> Result<(), PlatformError> {
    let pre_seq = crate::clipboard_sequence_number();
    let _write_guard = pre_seq.map(|_| suppressor.begin_write());
    let result = clear_clipboard();
    if result.is_ok() && pre_seq.is_some() {
        let post_seq = crate::clipboard_sequence_number();
        suppressor.suppress_sequence_range(pre_seq, post_seq, SEQUENCE_SUPPRESS_TTL);
    }
    result
}

pub fn write_clipboard_payload(
    payload: &ClipboardPayload,
    suppressor: &SelfWriteSuppressor,
) -> Result<(), PlatformError> {
    let pre_seq = crate::clipboard_sequence_number();
    let _write_guard = pre_seq.map(|_| suppressor.begin_write());

    // On platforms without an OS clipboard sequence counter (Linux), arm precise content
    // fingerprints (never a blanket wildcard) before writing so self-capture is skipped without
    // swallowing unrelated user copies that follow immediately.
    let fallback_fingerprints = if pre_seq.is_none() {
        let primary = payload_hash(payload);
        let secondary = secondary_payload_fingerprint(payload);
        suppressor.suppress_for(primary.clone(), FALLBACK_FINGERPRINT_TTL);
        if let Some(ref sec) = secondary {
            suppressor.suppress_for(sec.clone(), FALLBACK_FINGERPRINT_TTL);
        }
        Some((primary, secondary))
    } else {
        None
    };

    let result = retry_clipboard_op(|| {
        let ctx = ClipboardContext::new()
            .map_err(|err| PlatformError::Clipboard(format!("open clipboard failed: {err}")))?;

        match payload {
            ClipboardPayload::Text { plain } => ctx
                .set_text(plain.clone())
                .map_err(|err| PlatformError::Clipboard(format!("set text failed: {err}")))?,
            ClipboardPayload::RichText { plain, html, rtf } => {
                let mut contents = vec![clipboard_rs::ClipboardContent::Text(plain.clone())];
                if let Some(h) = html {
                    let normalized = normalize_html_for_clipboard_write(h);
                    if !normalized.is_empty() {
                        contents.push(clipboard_rs::ClipboardContent::Html(normalized));
                    }
                }
                if let Some(r) = rtf {
                    contents.push(clipboard_rs::ClipboardContent::Rtf(r.clone()));
                }
                ctx.set(contents).map_err(|err| {
                    PlatformError::Clipboard(format!("set rich text failed: {err}"))
                })?;
            }
            ClipboardPayload::Image { png_bytes, .. } => {
                #[cfg(target_os = "windows")]
                {
                    let img = RustImageData::from_bytes(png_bytes).map_err(|err| {
                        PlatformError::Clipboard(format!("decode png failed: {err}"))
                    })?;
                    let mut multi_contents = Some(vec![
                        clipboard_rs::ClipboardContent::Other("PNG".to_owned(), png_bytes.clone()),
                        clipboard_rs::ClipboardContent::Image(img),
                    ]);
                    write_windows_png_with_fallback(
                        || {
                            let contents = multi_contents.take().ok_or_else(|| {
                                PlatformError::Clipboard("missing image payload".to_owned())
                            })?;
                            ctx.set(contents).map_err(|err| {
                                PlatformError::Clipboard(format!("set png+dib failed: {err}"))
                            })
                        },
                        || {
                            let fallback_img =
                                RustImageData::from_bytes(png_bytes).map_err(|err| {
                                    PlatformError::Clipboard(format!("decode png failed: {err}"))
                                })?;
                            ctx.set_image(fallback_img).map_err(|err| {
                                PlatformError::Clipboard(format!("set image failed: {err}"))
                            })
                        },
                    )?;
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let img = RustImageData::from_bytes(png_bytes).map_err(|err| {
                        PlatformError::Clipboard(format!("decode png failed: {err}"))
                    })?;
                    ctx.set_image(img).map_err(|err| {
                        PlatformError::Clipboard(format!("set image failed: {err}"))
                    })?;
                }
            }
            ClipboardPayload::Files { paths } => {
                ctx.set_files(paths.clone())
                    .map_err(|err| PlatformError::Clipboard(format!("set files failed: {err}")))?;
            }
        }

        Ok(())
    });

    if result.is_ok() {
        if pre_seq.is_some() {
            let post_seq = crate::clipboard_sequence_number();
            suppressor.suppress_sequence_range(pre_seq, post_seq, SEQUENCE_SUPPRESS_TTL);
        } else if let Some((primary, secondary)) = fallback_fingerprints {
            suppressor.suppress_for(primary, FALLBACK_FINGERPRINT_TTL);
            if let Some(sec) = secondary {
                suppressor.suppress_for(sec, FALLBACK_FINGERPRINT_TTL);
            }
        }
    }
    result
}

/// Native OS clipboard format identifier for raw PNG byte streams used on the zero-decode fast path.
#[cfg(target_os = "windows")]
const NATIVE_PNG_CLIPBOARD_FORMAT: &str = "PNG";
#[cfg(target_os = "macos")]
const NATIVE_PNG_CLIPBOARD_FORMAT: &str = "public.png";
#[cfg(target_os = "linux")]
const NATIVE_PNG_CLIPBOARD_FORMAT: &str = "image/png";
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
const NATIVE_PNG_CLIPBOARD_FORMAT: &str = "image/png";

/// Upper bound on single-line plain text length treated as auxiliary `alt`/filename metadata
/// alongside a pure single-`<img>` HTML wrapper copied from a browser.
const MAX_IMAGE_SHELL_ALT_CHARS: usize = 120;

#[derive(Debug, PartialEq, Eq)]
enum PngPassthroughResult {
    /// Valid PNG/IHDR header within anti-OOM bounds; returned zero-copy without pixel decode.
    Passthrough {
        payload: ClipboardPayload,
        hash: String,
    },
    /// Valid PNG/IHDR header whose declared dimensions exceed the anti-OOM budget;
    /// must be rejected immediately without falling back to `ctx.get_image()`.
    Oversized { width: u32, height: u32 },
    /// Raw bytes do not start with a valid PNG/IHDR header (e.g. DIB/TIFF/BMP);
    /// caller should fall back to `ctx.get_image()` decode and PNG encoding.
    Fallback,
}

/// Evaluates raw bytes read from the OS native PNG clipboard format.
/// Valid headers within anti-OOM bounds are wrapped zero-copy into `ClipboardPayload::Image`;
/// oversized headers are rejected immediately before any pixel decoder can allocate memory.
fn try_extract_passthrough_png_payload(raw_bytes: Vec<u8>) -> PngPassthroughResult {
    let Some((width, height)) = read_png_ihdr_dimensions(&raw_bytes) else {
        return PngPassthroughResult::Fallback;
    };
    if !dimensions_within_decode_budget(width, height) {
        return PngPassthroughResult::Oversized { width, height };
    }
    let payload = ClipboardPayload::Image {
        png_bytes: raw_bytes,
        width,
        height,
    };
    let hash = payload_hash(&payload);
    PngPassthroughResult::Passthrough { payload, hash }
}

fn resolve_clipboard_image_payload<F>(
    native_png_bytes: Option<Vec<u8>>,
    fallback_decode: F,
) -> Option<(ClipboardPayload, String)>
where
    F: FnOnce() -> Option<(ClipboardPayload, String)>,
{
    if let Some(raw_png) = native_png_bytes {
        match try_extract_passthrough_png_payload(raw_png) {
            PngPassthroughResult::Passthrough { payload, hash } => {
                return Some((payload, hash));
            }
            PngPassthroughResult::Oversized { width, height } => {
                tracing::warn!(
                    width,
                    height,
                    "skipping oversized native PNG clipboard payload before decode to prevent OOM"
                );
                return None;
            }
            PngPassthroughResult::Fallback => {}
        }
    }
    fallback_decode()
}

fn has_native_png_format(ctx: &ClipboardContext) -> bool {
    #[cfg(target_os = "linux")]
    {
        // On both Linux X11 and Wayland backends in `clipboard-rs`, `ContentFormat::Image`
        // already checks the `"image/png"` MIME target, avoiding a redundant IPC round-trip.
        let _ = ctx;
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        ctx.has(ContentFormat::Other(NATIVE_PNG_CLIPBOARD_FORMAT.to_owned()))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SingleImageHtmlShell {
    src: Option<String>,
    alt: Option<String>,
    title: Option<String>,
}

fn decode_basic_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input.as_bytes()[i] == b'&'
            && let Some(rel_semi) = input[i..].find(';')
        {
            let entity = &input[i + 1..i + rel_semi];
            let decoded = match entity {
                "amp" | "AMP" => Some('&'),
                "quot" | "QUOT" => Some('"'),
                "apos" | "APOS" | "#39" | "#x27" | "#X27" => Some('\''),
                "lt" | "LT" => Some('<'),
                "gt" | "GT" => Some('>'),
                "nbsp" | "NBSP" | "#160" | "#xa0" | "#xA0" | "#XA0" => Some(' '),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                i += rel_semi + 1;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_ignorable_html_whitespace_entity(entity: &str) -> bool {
    let lower = entity.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "nbsp"
            | "ensp"
            | "emsp"
            | "thinsp"
            | "zwnj"
            | "zwj"
            | "#9"
            | "#10"
            | "#13"
            | "#32"
            | "#160"
            | "#x9"
            | "#x09"
            | "#xa"
            | "#x0a"
            | "#xd"
            | "#x0d"
            | "#x20"
            | "#xa0"
            | "#x00a0"
            | "#8203"
            | "#x200b"
            | "#65279"
            | "#xfeff"
    )
}

fn find_html_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn find_closing_tag_end_ci(html: &str, start: usize, tag_name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let rel_lt = html[i..].find('<')?;
        let lt = i + rel_lt;
        if bytes.get(lt + 1) == Some(&b'/') {
            let mut name_start = lt + 2;
            while name_start < bytes.len() && bytes[name_start].is_ascii_whitespace() {
                name_start += 1;
            }
            let mut name_end = name_start;
            while name_end < bytes.len()
                && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
            {
                name_end += 1;
            }
            if html[name_start..name_end].eq_ignore_ascii_case(tag_name)
                && let Some(gt) = find_html_tag_end(html, name_end)
            {
                return Some(gt + 1);
            }
        }
        i = lt + 1;
    }
    None
}

fn parse_img_tag_attributes(attr_slice: &str, shell: &mut SingleImageHtmlShell) {
    let bytes = attr_slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &attr_slice[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let raw_val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let val = &attr_slice[val_start..i];
            if i < bytes.len() && bytes[i] == q {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &attr_slice[val_start..i]
        };

        if attr_name.eq_ignore_ascii_case("src") {
            shell.src = Some(decode_basic_html_entities(raw_val));
        } else if attr_name.eq_ignore_ascii_case("alt") {
            shell.alt = Some(decode_basic_html_entities(raw_val));
        } else if attr_name.eq_ignore_ascii_case("title") {
            shell.title = Some(decode_basic_html_entities(raw_val));
        }
    }
}

/// Detects browser "Copy Image" HTML fragments that wrap a single `<img>` element inside
/// boilerplate comments/tags (`<!--StartFragment-->`, `<html>`, `<body>`, `<meta>`, `<style>`,
/// `<a>`, `<figure>`, `<picture>`) with zero visible text outside tags and no table markup.
fn extract_single_image_html_shell(html: &str) -> Option<SingleImageHtmlShell> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut img_count = 0usize;
    let mut shell = SingleImageHtmlShell::default();

    while i < len {
        if bytes[i] == b'<' {
            // HTML comments: `<!--StartFragment-->`, `<!--EndFragment-->`, etc.
            if html[i..].starts_with("<!--") {
                if let Some(rel_end) = html[i + 4..].find("-->") {
                    i = i + 4 + rel_end + 3;
                    continue;
                }
                break;
            }

            let next = bytes.get(i + 1).copied();
            let starts_tag = matches!(
                next,
                Some(b'/' | b'!' | b'?') | Some(b'a'..=b'z') | Some(b'A'..=b'Z')
            );
            if starts_tag {
                let Some(tag_end) = find_html_tag_end(html, i + 1) else {
                    break;
                };
                if !matches!(next, Some(b'!' | b'?')) {
                    let is_closing = next == Some(b'/');
                    let mut name_start = if is_closing { i + 2 } else { i + 1 };
                    while name_start < tag_end && bytes[name_start].is_ascii_whitespace() {
                        name_start += 1;
                    }
                    let mut name_end = name_start;
                    while name_end < tag_end
                        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                    {
                        name_end += 1;
                    }
                    let tag_name = &html[name_start..name_end];
                    let is_self_closing = html[name_end..tag_end].trim_end().ends_with('/');

                    if !is_closing {
                        if tag_name.eq_ignore_ascii_case("table")
                            || tag_name.eq_ignore_ascii_case("tr")
                            || tag_name.eq_ignore_ascii_case("td")
                            || tag_name.eq_ignore_ascii_case("th")
                        {
                            return None;
                        }
                        if tag_name.eq_ignore_ascii_case("img") {
                            img_count += 1;
                            if img_count > 1 {
                                return None;
                            }
                            parse_img_tag_attributes(&html[name_end..tag_end], &mut shell);
                        } else if !is_self_closing
                            && (tag_name.eq_ignore_ascii_case("style")
                                || tag_name.eq_ignore_ascii_case("script")
                                || tag_name.eq_ignore_ascii_case("title"))
                        {
                            if let Some(after_close) =
                                find_closing_tag_end_ci(html, tag_end + 1, tag_name)
                            {
                                i = after_close;
                                continue;
                            }
                            break;
                        }
                    }
                }
                i = tag_end + 1;
                continue;
            }
        }

        // Skip whitespace-only HTML entities such as `&nbsp;` outside tags.
        if bytes[i] == b'&'
            && let Some(rel_semi) = html[i..].find(';')
            && rel_semi <= 10
            && is_ignorable_html_whitespace_entity(&html[i + 1..i + rel_semi])
        {
            i += rel_semi + 1;
            continue;
        }

        let Some(ch) = html[i..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() && ch != '\u{200B}' && ch != '\u{FEFF}' {
            // Visible text exists outside tags -> real rich-text selection, not an image shell.
            return None;
        }
        i += ch.len_utf8();
    }

    (img_count == 1).then_some(shell)
}

fn is_single_image_url_like(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:image/")
        || lower.starts_with("blob:")
        || lower.starts_with("file://")
}

fn is_image_shell_auxiliary_plain(plain: &str, shell: &SingleImageHtmlShell) -> bool {
    let trimmed = plain.trim();
    if trimmed.is_empty() || is_single_image_url_like(trimmed) {
        return true;
    }
    if let Some(src) = shell.src.as_deref()
        && !src.trim().is_empty()
        && trimmed == src.trim()
    {
        return true;
    }
    if let Some(alt) = shell.alt.as_deref()
        && !alt.trim().is_empty()
        && trimmed == alt.trim()
    {
        return true;
    }
    if let Some(title) = shell.title.as_deref()
        && !title.trim().is_empty()
        && trimmed == title.trim()
    {
        return true;
    }
    !trimmed.contains('\n')
        && !trimmed.contains('\r')
        && !trimmed.contains('\t')
        && trimmed.chars().count() <= MAX_IMAGE_SHELL_ALT_CHARS
}

/// Decides whether simultaneous `Text + (HTML | RTF)` clipboard representations (such as
/// spreadsheet cells copied from Excel/WPS or formatted Word/browser selections that also
/// place a fallback preview bitmap on the clipboard) should take precedence over `Image`.
///
/// Browser "Copy Image" actions often populate `Image` alongside a single-`<img>` HTML shell
/// (without `RTF`) and an image URL or short `alt` string as plain text; when `has_image` is
/// `true`, those shells yield to `ClipboardPayload::Image`.
fn prefer_rich_text_over_image(
    plain: Option<&str>,
    html: Option<&str>,
    rtf: Option<&str>,
    has_image: bool,
) -> bool {
    let Some(plain_text) = plain.filter(|p| !p.trim().is_empty()) else {
        return false;
    };
    if rtf.is_some() {
        return true;
    }
    let Some(html_text) = html else {
        return false;
    };
    if has_image
        && let Some(shell) = extract_single_image_html_shell(html_text)
        && is_image_shell_auxiliary_plain(plain_text, &shell)
    {
        return false;
    }
    true
}

/// Strips Windows `CF_HTML` metadata headers (`Version:0.9`, `StartHTML:`, `EndHTML:`, etc.)
/// before writing HTML back to the OS clipboard so `clipboard-rs` never double-wraps headers on
/// round-trip paste (`clipboard-rs #28/#32`).
///
/// Extracts the inner `<!--StartFragment-->...<!--EndFragment-->` fragment when present (or the
/// HTML body following the header block), unwrapping accidental nested `CF_HTML` wrappers while
/// leaving ordinary HTML untouched.
pub fn normalize_html_for_clipboard_write(html: &str) -> String {
    let mut current = html;
    for _ in 0..4 {
        match strip_single_cf_html_layer(current) {
            Some(inner) => current = inner,
            None => break,
        }
    }
    current.to_owned()
}

fn is_cf_html_header_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    let key = key.trim();
    key.eq_ignore_ascii_case("Version")
        || key.eq_ignore_ascii_case("StartHTML")
        || key.eq_ignore_ascii_case("EndHTML")
        || key.eq_ignore_ascii_case("StartFragment")
        || key.eq_ignore_ascii_case("EndFragment")
        || key.eq_ignore_ascii_case("StartSelection")
        || key.eq_ignore_ascii_case("EndSelection")
        || key.eq_ignore_ascii_case("SourceURL")
}

fn strip_single_cf_html_layer(input: &str) -> Option<&str> {
    let trimmed = input
        .strip_prefix('\u{FEFF}')
        .unwrap_or(input)
        .trim_start_matches([' ', '\t', '\r', '\n']);
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return None;
    }

    let mut offset = 0usize;
    let mut saw_version_or_start_first = false;
    let mut saw_start_html = false;
    let mut header_lines = 0usize;

    while offset < trimmed.len() {
        let rest = &trimmed[offset..];
        let (line, line_len) = match rest.find('\n') {
            Some(pos) => (&rest[..pos], pos + 1),
            None => (rest, rest.len()),
        };
        let clean_line = line.trim_end_matches('\r').trim();
        if clean_line.is_empty() {
            if header_lines > 0 {
                offset += line_len;
                break;
            }
            offset += line_len;
            continue;
        }
        if !is_cf_html_header_line(clean_line) {
            break;
        }
        if let Some((key, _)) = clean_line.split_once(':') {
            let key = key.trim();
            if header_lines == 0
                && (key.eq_ignore_ascii_case("Version") || key.eq_ignore_ascii_case("StartHTML"))
            {
                saw_version_or_start_first = true;
            }
            if key.eq_ignore_ascii_case("StartHTML") {
                saw_start_html = true;
            }
        }
        header_lines += 1;
        offset += line_len;
    }

    if !saw_version_or_start_first || !saw_start_html {
        return None;
    }

    let body = trimmed[offset..].trim_start_matches(['\r', '\n']);
    if let Some(fragment) = extract_cf_html_fragment(body) {
        Some(fragment)
    } else {
        Some(body)
    }
}

fn extract_cf_html_fragment(body: &str) -> Option<&str> {
    const START_MARKER: &str = "<!--StartFragment-->";
    const END_MARKER: &str = "<!--EndFragment-->";
    let start_pos = body.find(START_MARKER)?;
    let content_start = start_pos + START_MARKER.len();
    let rel_end = body[content_start..].rfind(END_MARKER)?;
    let fragment = &body[content_start..content_start + rel_end];
    Some(fragment)
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

fn apply_text_budget(
    plain: Option<String>,
    html: Option<String>,
    rtf: Option<String>,
    max_bytes: usize,
) -> (Option<String>, Option<String>, Option<String>) {
    let bounded_html = html.and_then(|h| {
        if h.len() > max_bytes {
            tracing::warn!(
                bytes = h.len(),
                limit = max_bytes,
                "dropping oversized clipboard HTML payload to protect memory and database"
            );
            None
        } else {
            Some(h)
        }
    });
    let bounded_rtf = rtf.and_then(|r| {
        if r.len() > max_bytes {
            tracing::warn!(
                bytes = r.len(),
                limit = max_bytes,
                "dropping oversized clipboard RTF payload to protect memory and database"
            );
            None
        } else {
            Some(r)
        }
    });
    let bounded_plain = plain.map(|p| {
        if p.len() > max_bytes {
            tracing::warn!(
                bytes = p.len(),
                limit = max_bytes,
                "truncating oversized clipboard plain text payload at UTF-8 boundary"
            );
            truncate_utf8_bytes(&p, max_bytes)
        } else {
            p
        }
    });
    (bounded_plain, bounded_html, bounded_rtf)
}

/// Returns `true` when `html` contains visible non-whitespace text outside markup tags, comments,
/// `<head>`/`<style>`/`<script>`/`<title>` blocks, and ignorable whitespace entities (`&nbsp;`).
fn has_substantive_html(html: &str) -> bool {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'<' {
            if html[i..].starts_with("<!--") {
                if let Some(rel_end) = html[i + 4..].find("-->") {
                    i = i + 4 + rel_end + 3;
                    continue;
                }
                break;
            }
            let next = bytes.get(i + 1).copied();
            let starts_tag = matches!(
                next,
                Some(b'/' | b'!' | b'?') | Some(b'a'..=b'z') | Some(b'A'..=b'Z')
            );
            if starts_tag {
                let Some(tag_end) = find_html_tag_end(html, i + 1) else {
                    break;
                };
                if !matches!(next, Some(b'!' | b'?' | b'/')) {
                    let mut name_start = i + 1;
                    while name_start < tag_end && bytes[name_start].is_ascii_whitespace() {
                        name_start += 1;
                    }
                    let mut name_end = name_start;
                    while name_end < tag_end
                        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                    {
                        name_end += 1;
                    }
                    let tag_name = &html[name_start..name_end];
                    let is_self_closing = html[name_end..tag_end].trim_end().ends_with('/');
                    if !is_self_closing
                        && (tag_name.eq_ignore_ascii_case("style")
                            || tag_name.eq_ignore_ascii_case("script")
                            || tag_name.eq_ignore_ascii_case("title")
                            || tag_name.eq_ignore_ascii_case("head"))
                    {
                        if let Some(after_close) =
                            find_closing_tag_end_ci(html, tag_end + 1, tag_name)
                        {
                            i = after_close;
                            continue;
                        }
                        break;
                    }
                }
                i = tag_end + 1;
                continue;
            }
        }

        if bytes[i] == b'&'
            && let Some(rel_semi) = html[i..].find(';')
            && rel_semi <= 10
            && is_ignorable_html_whitespace_entity(&html[i + 1..i + rel_semi])
        {
            i += rel_semi + 1;
            continue;
        }

        let Some(ch) = html[i..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() && ch != '\u{200B}' && ch != '\u{FEFF}' {
            return true;
        }
        i += ch.len_utf8();
    }

    false
}

fn is_rtf_metadata_destination(word: &str) -> bool {
    matches!(
        word,
        "fonttbl"
            | "colortbl"
            | "stylesheet"
            | "info"
            | "pict"
            | "object"
            | "header"
            | "footer"
            | "headerl"
            | "headerr"
            | "headerf"
            | "footerl"
            | "footerr"
            | "footerf"
            | "listtable"
            | "listoverridetable"
            | "rsidtbl"
            | "generator"
            | "themedata"
            | "colorschememapping"
            | "datastore"
            | "latentstyles"
            | "mmathPr"
            | "xmlnstbl"
    )
}

/// Returns `true` when `rtf` contains visible non-whitespace text after stripping RTF control
/// words, braces, and metadata destination groups (`\fonttbl`, `\colortbl`, `\*`, etc.).
fn has_substantive_rtf(rtf: &str) -> bool {
    let bytes = rtf.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut skip_group_depth: Option<usize> = None;
    let mut just_opened_group = false;

    while i < len {
        let b = bytes[i];
        match b {
            b'{' => {
                depth = depth.saturating_add(1);
                just_opened_group = true;
                i += 1;
            }
            b'}' => {
                if skip_group_depth == Some(depth) {
                    skip_group_depth = None;
                }
                depth = depth.saturating_sub(1);
                just_opened_group = false;
                i += 1;
            }
            b'\\' => {
                let in_skip = skip_group_depth.is_some();
                i += 1;
                if i >= len {
                    break;
                }
                let next = bytes[i];
                if next == b'*' {
                    if just_opened_group && skip_group_depth.is_none() {
                        skip_group_depth = Some(depth);
                    }
                    just_opened_group = false;
                    i += 1;
                } else if matches!(next, b'\\' | b'{' | b'}' | b'_') {
                    just_opened_group = false;
                    if !in_skip {
                        return true;
                    }
                    i += 1;
                } else if next == b'\'' {
                    just_opened_group = false;
                    if i + 2 < len
                        && let (Some(hi), Some(lo)) =
                            (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
                    {
                        let decoded = (hi << 4) | lo;
                        if !in_skip && decoded > 0x20 && decoded != 0xA0 {
                            return true;
                        }
                        i += 3;
                    } else {
                        i += 1;
                    }
                } else if next.is_ascii_alphabetic() {
                    let word_start = i;
                    while i < len && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let word = &rtf[word_start..i];
                    let num_start = i;
                    if i < len && bytes[i] == b'-' {
                        i += 1;
                    }
                    while i < len && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let num_slice = &rtf[num_start..i];
                    // Optional single space delimiter terminating an RTF control word.
                    if i < len && bytes[i] == b' ' {
                        i += 1;
                    }
                    if just_opened_group
                        && skip_group_depth.is_none()
                        && is_rtf_metadata_destination(word)
                    {
                        skip_group_depth = Some(depth);
                    } else if !in_skip
                        && word == "u"
                        && let Ok(raw_code) = num_slice.parse::<i32>()
                    {
                        let code_unit = if raw_code < 0 {
                            raw_code.wrapping_add(65_536) as u32
                        } else {
                            raw_code as u32
                        };
                        if let Some(ch) = char::from_u32(code_unit)
                            && !ch.is_whitespace()
                            && ch != '\u{00A0}'
                            && ch != '\u{200B}'
                            && ch != '\u{FEFF}'
                        {
                            return true;
                        }
                    }
                    just_opened_group = false;
                } else {
                    // Single-symbol control character such as `\~`, `\-`, `\r`, `\n`.
                    just_opened_group = false;
                    i += 1;
                }
            }
            _ => {
                let Some(ch) = rtf[i..].chars().next() else {
                    break;
                };
                if !ch.is_whitespace() {
                    just_opened_group = false;
                    if skip_group_depth.is_none() && ch != '\u{200B}' && ch != '\u{FEFF}' {
                        return true;
                    }
                }
                i += ch.len_utf8();
            }
        }
    }

    false
}

#[derive(Debug, PartialEq, Eq)]
enum ClipboardReadOutcome {
    Captured(ClipboardPayload, String),
    Skipped,
    Empty,
}

fn resolve_clipboard_text_or_image_payload<F>(
    plain: Option<String>,
    html: Option<String>,
    rtf: Option<String>,
    has_image: bool,
    deferred_word_link_object: bool,
    max_text_bytes: usize,
    read_image: F,
) -> ClipboardReadOutcome
where
    F: FnOnce() -> Option<(ClipboardPayload, String)>,
{
    let had_any_input = plain.is_some() || html.is_some() || rtf.is_some() || has_image;
    let (plain, html, rtf) = apply_text_budget(plain, html, rtf, max_text_bytes);
    let allow_image_read = has_image && !deferred_word_link_object;

    // 2. Structured RichText (non-empty text + HTML/RTF, e.g. Excel/WPS cells or rich documents)
    // takes precedence over auxiliary preview bitmaps placed alongside it.
    if prefer_rich_text_over_image(
        plain.as_deref(),
        html.as_deref(),
        rtf.as_deref(),
        allow_image_read,
    ) {
        let payload = ClipboardPayload::RichText {
            plain: plain.unwrap_or_default(),
            html,
            rtf,
        };
        let hash = payload_hash(&payload);
        return ClipboardReadOutcome::Captured(payload, hash);
    }

    // 3. Pure Image data (screenshots, copied images, canvas exports).
    // Skipped when macOS Microsoft Word advertises deferred link-object promises (Maccy #613/#770).
    if allow_image_read && let Some((payload, hash)) = read_image() {
        return ClipboardReadOutcome::Captured(payload, hash);
    }

    // 4. Plain Text or HTML/RTF without plain text, filtering whitespace-only ghost entries (CopyQ #1728).
    match (plain, html, rtf) {
        (Some(p), None, None) => {
            if p.trim().is_empty() {
                ClipboardReadOutcome::Skipped
            } else {
                let payload = ClipboardPayload::Text { plain: p };
                let hash = payload_hash(&payload);
                ClipboardReadOutcome::Captured(payload, hash)
            }
        }
        (p_opt, h_opt, r_opt) if h_opt.is_some() || r_opt.is_some() => {
            let has_plain_content = p_opt.as_deref().is_some_and(|p| !p.trim().is_empty());
            let has_html_content = h_opt.as_deref().is_some_and(has_substantive_html);
            let has_rtf_content = r_opt.as_deref().is_some_and(has_substantive_rtf);
            if !has_plain_content && !has_html_content && !has_rtf_content {
                return ClipboardReadOutcome::Skipped;
            }
            let payload = ClipboardPayload::RichText {
                plain: p_opt.unwrap_or_default(),
                html: h_opt,
                rtf: r_opt,
            };
            let hash = payload_hash(&payload);
            ClipboardReadOutcome::Captured(payload, hash)
        }
        _ => {
            if had_any_input {
                ClipboardReadOutcome::Skipped
            } else {
                ClipboardReadOutcome::Empty
            }
        }
    }
}

fn read_clipboard_payload(
    ctx: &ClipboardContext,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
) -> Option<(ClipboardPayload, String)> {
    let formats = ctx.available_formats().unwrap_or_default();
    match read_clipboard_payload_outcome(ctx, source_app_name, source_app_id, &formats) {
        ClipboardReadOutcome::Captured(payload, hash) => Some((payload, hash)),
        ClipboardReadOutcome::Skipped | ClipboardReadOutcome::Empty => None,
    }
}

fn read_clipboard_payload_outcome(
    ctx: &ClipboardContext,
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
    formats: &[String],
) -> ClipboardReadOutcome {
    let skip_deferred_image =
        should_skip_deferred_image_read(crate::has_deferred_word_link_object(), formats);

    // 1. Files copied from Explorer/Finder or IM apps (WeChat/QQ/Feishu/DingTalk/Telegram).
    // Only promote a single local image file into `ClipboardPayload::Image` when it originates
    // from an IM/collaboration app (or its local image cache folder). File manager operations
    // (Explorer/Finder bulk or single-file copy/move) stay lightweight `ClipboardPayload::Files`
    // path references with zero file I/O or memory duplication.
    if ctx.has(ContentFormat::Files)
        && let Ok(files) = ctx.get_files()
        && !files.is_empty()
    {
        if files.len() == 1
            && let Some(img_path) = normalize_local_file_path(&files[0])
            && should_promote_image_file_to_image(source_app_name, source_app_id, &img_path)
        {
            if let Some((png_bytes, width, height)) = load_image_file_as_png_with_dims(&img_path) {
                let payload = ClipboardPayload::Image {
                    png_bytes,
                    width,
                    height,
                };
                let hash = payload_hash(&payload);
                return ClipboardReadOutcome::Captured(payload, hash);
            }
            if !skip_deferred_image && let Some((payload, hash)) = read_clipboard_image_payload(ctx)
            {
                return ClipboardReadOutcome::Captured(payload, hash);
            }
        }
        if is_file_manager_app(source_app_name, source_app_id) {
            return ClipboardReadOutcome::Skipped;
        }
        let payload = ClipboardPayload::Files { paths: files };
        let hash = payload_hash(&payload);
        return ClipboardReadOutcome::Captured(payload, hash);
    }

    let plain = if ctx.has(ContentFormat::Text) {
        ctx.get_text().ok()
    } else {
        None
    };
    let html = if ctx.has(ContentFormat::Html) {
        ctx.get_html().ok().filter(|s| !s.is_empty())
    } else {
        None
    };
    let rtf = if ctx.has(ContentFormat::Rtf) {
        ctx.get_rich_text().ok().filter(|s| !s.is_empty())
    } else {
        None
    };
    let has_image = ctx.has(ContentFormat::Image);

    resolve_clipboard_text_or_image_payload(
        plain,
        html,
        rtf,
        has_image,
        skip_deferred_image,
        MAX_CLIP_TEXT_BYTES,
        || read_clipboard_image_payload(ctx),
    )
}

fn read_clipboard_image_payload(ctx: &ClipboardContext) -> Option<(ClipboardPayload, String)> {
    if !ctx.has(ContentFormat::Image) {
        return None;
    }

    let native_png = if has_native_png_format(ctx) {
        ctx.get_buffer(NATIVE_PNG_CLIPBOARD_FORMAT).ok()
    } else {
        None
    };

    resolve_clipboard_image_payload(native_png, || {
        let img = ctx.get_image().ok()?;
        if img.is_empty() {
            return None;
        }
        let dyn_img = img.get_dynamic_image().ok()?;
        let width = dyn_img.width();
        let height = dyn_img.height();
        if !dimensions_within_decode_budget(width, height) {
            tracing::warn!(
                width,
                height,
                "skipping oversized clipboard image payload to prevent OOM"
            );
            return None;
        }
        let mut cursor = Cursor::new(Vec::new());
        dyn_img.write_to(&mut cursor, ImageFormat::Png).ok()?;
        let png_bytes = cursor.into_inner();
        let payload = ClipboardPayload::Image {
            png_bytes,
            width,
            height,
        };
        let hash = payload_hash(&payload);
        Some((payload, hash))
    })
}

/// Hard byte cap for promoting a local IM cache image file into an encrypted clipboard image.
/// Larger files remain path references (`ClipKind::Files`) to avoid memory spikes.
const MAX_IMAGE_FILE_OCR_BYTES: u64 = 16 * 1024 * 1024;
/// Hard decoded pixel count ceiling (`25 MP`, ~100 MiB RGBA peak) to prevent decompression bombs.
const MAX_IMAGE_DECODE_PIXELS: u64 = 25_000_000;
/// Hard single-axis pixel ceiling before refusing decode.
const MAX_IMAGE_DECODE_DIMENSION: u32 = 12_000;
/// Hard allocator ceiling passed to `image::Limits` (`128 MiB`) as a defense-in-depth OOM guard.
const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum stored edge length when re-encoding non-PNG camera/chat photos (JPG/WebP/BMP/GIF)
/// into PNG so 4K/tall chat photos stay crisp for OCR while shrinking RAM/disk footprint ~75%.
const MAX_REENCODED_IMAGE_EDGE: u32 = 2560;
const PNG_MAGIC_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const IMAGE_FILE_READ_ATTEMPTS: usize = 3;
const IMAGE_FILE_READ_RETRY_DELAY: Duration = Duration::from_millis(35);

const IM_APP_KEYWORDS: &[&str] = &[
    "wechat", "weixin", "wxwork", "wecom", "qq", "qqnt", "tim", "feishu", "lark", "dingtalk",
    "telegram", "discord", "slack", "whatsapp", "line",
];

const IM_CACHE_PATH_HINTS: &[&str] = &[
    "xwechat_files",
    "wechat files",
    "tencent files",
    "wxwork",
    "larkshell",
    "feishu",
    "dingtalk",
    "telegram desktop",
];

const FILE_MANAGER_APP_KEYWORDS: &[&str] = &[
    "explorer",
    "finder",
    "nautilus",
    "dolphin",
    "thunar",
    "nemo",
    "pcmanfm",
    "totalcmd",
    "dopus",
    "q-dir",
    "xyplorer",
    "onecommander",
];

/// Returns `true` when the active source window is an OS/desktop file manager whose file
/// copy/paste operations (`ContentFormat::Files`) should not pollute clipboard history.
pub fn is_file_manager_app(source_app_name: Option<&str>, source_app_id: Option<&str>) -> bool {
    [source_app_name, source_app_id]
        .into_iter()
        .flatten()
        .any(|raw| {
            let lower = raw.trim().to_ascii_lowercase();
            let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
            FILE_MANAGER_APP_KEYWORDS.iter().any(|kw| {
                stem == *kw
                    || stem.ends_with(&format!("\\{kw}"))
                    || stem.ends_with(&format!("/{kw}"))
            })
        })
}

/// Returns `true` when a single copied image file originates from an IM/collaboration app
/// (or its local cache directory) and should be promoted into `ClipboardPayload::Image`.
/// Explorer/Finder file copies return `false` so bulk/single file transfers never bloat RAM/disk.
pub fn should_promote_image_file_to_image(
    source_app_name: Option<&str>,
    source_app_id: Option<&str>,
    path: &std::path::Path,
) -> bool {
    let matches_im_app = [source_app_name, source_app_id]
        .into_iter()
        .flatten()
        .any(|s| {
            let lower = s.to_ascii_lowercase();
            IM_APP_KEYWORDS.iter().any(|kw| lower.contains(kw))
        });
    if matches_im_app {
        return true;
    }
    let path_lower = path.to_string_lossy().to_ascii_lowercase();
    IM_CACHE_PATH_HINTS
        .iter()
        .any(|hint| path_lower.contains(hint))
}

/// Returns `true` when `path` carries a common raster image extension copied by IM apps
/// (QQ, WeChat, Feishu/Lark, DingTalk, Enterprise WeChat, Telegram, Explorer, etc.).
pub fn is_supported_image_file_path(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
    )
}

fn percent_decode_uri_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_local_file_path(raw: &str) -> Option<std::path::PathBuf> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let decoded;
    let cleaned = if let Some(rest) = trimmed.strip_prefix("file:///") {
        let raw_slice = if rest.as_bytes().get(1) == Some(&b':') {
            rest
        } else {
            &trimmed["file://".len()..]
        };
        decoded = percent_decode_uri_path(raw_slice);
        decoded.as_str()
    } else if let Some(rest) = trimmed.strip_prefix("file://") {
        decoded = percent_decode_uri_path(rest);
        decoded.as_str()
    } else {
        trimmed
    };
    let path = std::path::PathBuf::from(cleaned);
    if is_supported_image_file_path(&path) {
        Some(path)
    } else {
        None
    }
}

/// Extracts a single local image file path from a clipboard payload so file-backed images
/// copied from QQ, WeChat, Feishu/Lark, DingTalk, and similar apps automatically run OCR.
pub fn single_image_file_path_from_payload(
    payload: &ClipboardPayload,
) -> Option<std::path::PathBuf> {
    match payload {
        ClipboardPayload::Files { paths } if paths.len() == 1 => {
            normalize_local_file_path(&paths[0])
        }
        ClipboardPayload::Text { plain } => {
            let path = normalize_local_file_path(plain)?;
            path.is_file().then_some(path)
        }
        _ => None,
    }
}

fn read_png_ihdr_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 24 || !raw.starts_with(PNG_MAGIC_HEADER) || &raw[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
    let h = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

fn read_bounded_image_file_bytes(path: &std::path::Path) -> Option<Vec<u8>> {
    for attempt in 0..IMAGE_FILE_READ_ATTEMPTS {
        if let Ok(meta) = std::fs::metadata(path) {
            if !meta.is_file() || meta.len() > MAX_IMAGE_FILE_OCR_BYTES {
                return None;
            }
            if meta.len() > 0
                && let Ok(raw) = std::fs::read(path)
                && !raw.is_empty()
            {
                return Some(raw);
            }
        }
        if attempt + 1 < IMAGE_FILE_READ_ATTEMPTS {
            thread::sleep(IMAGE_FILE_READ_RETRY_DELAY);
        }
    }
    None
}

/// Validates decoded dimensions against anti-OOM decompression-bomb bounds.
fn dimensions_within_decode_budget(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_IMAGE_DECODE_DIMENSION
        && height <= MAX_IMAGE_DECODE_DIMENSION
        && u64::from(width).saturating_mul(u64::from(height)) <= MAX_IMAGE_DECODE_PIXELS
}

/// Reads a local image file (`<= 16 MiB`, `<= 25 MP`) with strict OOM decode guards and returns
/// PNG-encoded bytes along with `(width, height)`. Valid PNG files are returned zero-copy;
/// oversized non-PNG chat photos are downscaled within `MAX_REENCODED_IMAGE_EDGE` to keep
/// memory and encrypted storage compact while preserving OCR legibility.
pub fn load_image_file_as_png_with_dims(path: &std::path::Path) -> Option<(Vec<u8>, u32, u32)> {
    if !is_supported_image_file_path(path) {
        return None;
    }
    let raw = read_bounded_image_file_bytes(path)?;
    if let Some((w, h)) = read_png_ihdr_dimensions(&raw) {
        return dimensions_within_decode_budget(w, h).then_some((raw, w, h));
    }

    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);

    let mut header_reader = image::ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .ok()?;
    header_reader.limits(limits.clone());
    let (raw_w, raw_h) = header_reader.into_dimensions().ok()?;
    if !dimensions_within_decode_budget(raw_w, raw_h) {
        tracing::warn!(
            width = raw_w,
            height = raw_h,
            "skipping oversized image file decode to prevent OOM"
        );
        return None;
    }

    let mut decode_reader = image::ImageReader::new(Cursor::new(&raw))
        .with_guessed_format()
        .ok()?;
    decode_reader.limits(limits);
    let mut dyn_img = decode_reader.decode().ok()?;
    if dyn_img.width().max(dyn_img.height()) > MAX_REENCODED_IMAGE_EDGE {
        dyn_img = dyn_img.resize(
            MAX_REENCODED_IMAGE_EDGE,
            MAX_REENCODED_IMAGE_EDGE,
            image::imageops::FilterType::Triangle,
        );
    }
    let width = dyn_img.width();
    let height = dyn_img.height();
    let mut cursor = Cursor::new(Vec::new());
    dyn_img.write_to(&mut cursor, ImageFormat::Png).ok()?;
    Some((cursor.into_inner(), width, height))
}

/// Reads a local image file (`<= 16 MiB`) and returns PNG-encoded bytes suitable for OCR.
/// Valid PNG files are returned zero-copy without re-encoding.
pub fn load_image_file_as_png_bytes(path: &std::path::Path) -> Option<Vec<u8>> {
    load_image_file_as_png_with_dims(path).map(|(bytes, _, _)| bytes)
}

/// Secondary re-encode-resilient fingerprint used only on platforms without OS clipboard
/// sequence counters (Linux) so self-written images/rich text never require a blanket wildcard.
fn secondary_payload_fingerprint(payload: &ClipboardPayload) -> Option<String> {
    match payload {
        ClipboardPayload::RichText { plain, .. } if !plain.is_empty() => {
            let mut hasher = Sha256::new();
            hasher.update(b"rich_plain:");
            hasher.update(plain.as_bytes());
            Some(format!("rich_plain:{}", hex::encode(hasher.finalize())))
        }
        ClipboardPayload::Image { width, height, .. } if *width > 0 && *height > 0 => {
            Some(format!("img_dims:{width}x{height}"))
        }
        _ => None,
    }
}

fn payload_hash(payload: &ClipboardPayload) -> String {
    let mut hasher = Sha256::new();
    match payload {
        ClipboardPayload::Text { plain } => {
            hasher.update(b"text:");
            hasher.update(plain.as_bytes());
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            hasher.update(b"rich:");
            hasher.update(plain.as_bytes());
            if let Some(h) = html {
                hasher.update(h.as_bytes());
            }
            if let Some(r) = rtf {
                hasher.update(r.as_bytes());
            }
        }
        ClipboardPayload::Image { png_bytes, .. } => {
            hasher.update(b"img:");
            hasher.update(png_bytes);
        }
        ClipboardPayload::Files { paths } => {
            hasher.update(b"files:");
            for p in paths {
                hasher.update(p.as_bytes());
                hasher.update(b"\n");
            }
        }
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_image_file_path_detects_im_image_files_and_rejects_multi_or_non_image() {
        let single_jpg = ClipboardPayload::Files {
            paths: vec![r"C:\Users\Demo\WeChat Files\img_001.JPG".to_owned()],
        };
        assert_eq!(
            single_image_file_path_from_payload(&single_jpg),
            Some(std::path::PathBuf::from(
                r"C:\Users\Demo\WeChat Files\img_001.JPG"
            ))
        );

        let single_file_uri = ClipboardPayload::Files {
            paths: vec!["file:///C:/Users/Demo/Lark/%E6%88%AA%E5%9B%BE%2001.webp".to_owned()],
        };
        assert_eq!(
            single_image_file_path_from_payload(&single_file_uri),
            Some(std::path::PathBuf::from("C:/Users/Demo/Lark/截图 01.webp"))
        );

        let multi = ClipboardPayload::Files {
            paths: vec!["a.png".to_owned(), "b.png".to_owned()],
        };
        assert!(single_image_file_path_from_payload(&multi).is_none());

        let pdf = ClipboardPayload::Files {
            paths: vec![r"C:\Docs\report.pdf".to_owned()],
        };
        assert!(single_image_file_path_from_payload(&pdf).is_none());
    }

    #[test]
    fn loads_single_local_jpeg_and_png_image_files_with_dimensions() {
        let dir =
            std::env::temp_dir().join(format!("clipboardx-img-file-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let jpg_path = dir.join("chat_photo.jpg");
        let png_path = dir.join("chat_shot.png");

        let img = image::RgbImage::from_pixel(12, 8, image::Rgb([40, 120, 240]));
        assert!(img.save_with_format(&jpg_path, ImageFormat::Jpeg).is_ok());
        assert!(img.save_with_format(&png_path, ImageFormat::Png).is_ok());

        let loaded_jpg = load_image_file_as_png_with_dims(&jpg_path);
        assert!(loaded_jpg.is_some());
        if let Some((png_bytes, w, h)) = loaded_jpg {
            assert!(png_bytes.starts_with(PNG_MAGIC_HEADER));
            assert_eq!((w, h), (12, 8));
        }

        let loaded_png = load_image_file_as_png_with_dims(&png_path);
        assert!(loaded_png.is_some());
        if let Some((png_bytes, w, h)) = loaded_png {
            assert!(png_bytes.starts_with(PNG_MAGIC_HEADER));
            assert_eq!((w, h), (12, 8));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn promotes_only_im_chat_images_and_guards_decompression_bombs() {
        let im_path = std::path::Path::new(r"E:\xwechat_files\wxid_demo\photo.jpg");
        let explorer_path = std::path::Path::new(r"C:\Users\Demo\Pictures\holiday.jpg");

        assert!(should_promote_image_file_to_image(
            Some("Weixin"),
            None,
            explorer_path
        ));
        assert!(should_promote_image_file_to_image(
            Some("QQ"),
            None,
            explorer_path
        ));
        assert!(should_promote_image_file_to_image(
            Some("Feishu"),
            None,
            explorer_path
        ));
        assert!(should_promote_image_file_to_image(None, None, im_path));
        assert!(!should_promote_image_file_to_image(
            Some("explorer"),
            None,
            explorer_path
        ));
        assert!(is_file_manager_app(Some("explorer"), None));
        assert!(is_file_manager_app(Some("Explorer.exe"), None));
        assert!(is_file_manager_app(Some("Finder"), None));
        assert!(!is_file_manager_app(Some("Weixin"), None));
        assert!(!is_file_manager_app(Some("Code"), None));

        assert!(dimensions_within_decode_budget(3840, 2160));
        assert!(!dimensions_within_decode_budget(10_000, 10_000));
        assert!(!dimensions_within_decode_budget(15_000, 100));
    }

    #[test]
    fn prefers_rich_text_for_spreadsheet_cells_while_preserving_pure_screenshots() {
        assert!(prefer_rich_text_over_image(
            Some("A1\tB1\n10\t20"),
            Some("<table><tr><td>A1</td><td>B1</td></tr></table>"),
            None,
            true,
        ));
        assert!(!prefer_rich_text_over_image(None, None, None, true));
        assert!(!prefer_rich_text_over_image(
            Some(""),
            Some("<img src='x'>"),
            None,
            true,
        ));
    }

    fn make_synthetic_png_with_ihdr(width: u32, height: u32, extra_payload: &[u8]) -> Vec<u8> {
        let mut raw = Vec::with_capacity(33 + extra_payload.len());
        raw.extend_from_slice(PNG_MAGIC_HEADER);
        raw.extend_from_slice(&13u32.to_be_bytes());
        raw.extend_from_slice(b"IHDR");
        raw.extend_from_slice(&width.to_be_bytes());
        raw.extend_from_slice(&height.to_be_bytes());
        raw.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        raw.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // synthetic CRC
        raw.extend_from_slice(extra_payload);
        raw
    }

    #[test]
    fn native_png_passthrough_returns_exact_bytes_without_decode_or_reencode() {
        // Distinctive sentinel trailing bytes prove zero re-encoding occurred.
        let original = make_synthetic_png_with_ihdr(1920, 1080, b"exact-original-chunk-sentinel");
        let expected_bytes = original.clone();

        let mut fallback_called = false;
        let resolved = resolve_clipboard_image_payload(Some(original), || {
            fallback_called = true;
            None
        });

        assert!(
            !fallback_called,
            "valid native PNG must bypass fallback image decoding"
        );
        let expected_payload = ClipboardPayload::Image {
            png_bytes: expected_bytes,
            width: 1920,
            height: 1080,
        };
        let expected_hash = payload_hash(&expected_payload);
        assert_eq!(resolved, Some((expected_payload, expected_hash)));
    }

    #[test]
    fn native_png_passthrough_rejects_over_25mp_bomb_before_fallback_decode() {
        // 6000 x 5000 = 30 MP (> 25 MP budget) with tiny raw byte footprint.
        let bomb_mp = make_synthetic_png_with_ihdr(6_000, 5_000, b"tiny-compressed-bomb");
        assert_eq!(
            try_extract_passthrough_png_payload(bomb_mp.clone()),
            PngPassthroughResult::Oversized {
                width: 6_000,
                height: 5_000,
            }
        );

        let mut fallback_called = false;
        let resolved = resolve_clipboard_image_payload(Some(bomb_mp), || {
            fallback_called = true;
            Some((
                ClipboardPayload::Image {
                    png_bytes: vec![1, 2, 3],
                    width: 1,
                    height: 1,
                },
                "unexpected-fallback".to_owned(),
            ))
        });
        assert!(resolved.is_none());
        assert!(
            !fallback_called,
            "oversized PNG bomb must be rejected immediately and never enter fallback decode"
        );

        // Single-axis ceiling (> 12,000 px) must also be blocked without fallback.
        let bomb_axis = make_synthetic_png_with_ihdr(15_000, 100, b"wide-bomb");
        assert_eq!(
            try_extract_passthrough_png_payload(bomb_axis),
            PngPassthroughResult::Oversized {
                width: 15_000,
                height: 100,
            }
        );
    }

    #[test]
    fn native_png_passthrough_falls_back_on_non_png_or_invalid_header() {
        let bmp_bytes = b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00".to_vec();
        let tiff_bytes = b"II*\x00\x08\x00\x00\x00not-a-png-header-at-all".to_vec();
        let zero_dim_png = make_synthetic_png_with_ihdr(0, 100, b"");
        let truncated_png = PNG_MAGIC_HEADER.to_vec();

        assert_eq!(
            try_extract_passthrough_png_payload(bmp_bytes.clone()),
            PngPassthroughResult::Fallback
        );
        assert_eq!(
            try_extract_passthrough_png_payload(tiff_bytes),
            PngPassthroughResult::Fallback
        );
        assert_eq!(
            try_extract_passthrough_png_payload(zero_dim_png),
            PngPassthroughResult::Fallback
        );
        assert_eq!(
            try_extract_passthrough_png_payload(truncated_png),
            PngPassthroughResult::Fallback
        );

        let mut fallback_called = false;
        let fallback_payload = ClipboardPayload::Image {
            png_bytes: vec![0x89, b'P', b'N', b'G'],
            width: 32,
            height: 24,
        };
        let expected_hash = payload_hash(&fallback_payload);
        let resolved = resolve_clipboard_image_payload(Some(bmp_bytes), || {
            fallback_called = true;
            Some((fallback_payload.clone(), expected_hash.clone()))
        });
        assert!(fallback_called);
        assert_eq!(resolved, Some((fallback_payload, expected_hash)));
    }

    #[test]
    fn browser_copy_image_single_img_html_shells_yield_to_image_payload() {
        // Chrome / Edge Windows CF_HTML fragment with URL as plain text.
        let chrome_html = concat!(
            "<html>\r\n<body>\r\n",
            "<!--StartFragment-->",
            "<img src=\"https://cdn.example.com/assets/hero.png?w=1200\" alt=\"Hero Banner\"/>",
            "<!--EndFragment-->\r\n</body>\r\n</html>"
        );
        assert!(!prefer_rich_text_over_image(
            Some("https://cdn.example.com/assets/hero.png?w=1200"),
            Some(chrome_html),
            None,
            true,
        ));
        // Same Chrome shell with alt text as plain text.
        assert!(!prefer_rich_text_over_image(
            Some("Hero Banner"),
            Some(chrome_html),
            None,
            true,
        ));

        // Firefox copy image with `<meta>` header, non-ASCII alt, and optional `&nbsp;`.
        let firefox_html = concat!(
            "<meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\">",
            "<img id=\"preview\" src=\"https://example.org/cat.jpg\" alt=\"小猫 &amp; 夕阳\">",
            "&nbsp;"
        );
        assert!(!prefer_rich_text_over_image(
            Some("小猫 & 夕阳"),
            Some(firefox_html),
            None,
            true,
        ));

        // Edge / Chromium copy linked image wrapped in `<a>` and `<style>`.
        let wrapped_html = concat!(
            "<html><head><style>img { max-width: 100%; }</style></head>",
            "<body><!--StartFragment--><a href=\"https://example.com\">",
            "<img src=\"data:image/png;base64,iVBORw0KGgo=\" title=\"Preview\">",
            "</a><!--EndFragment--></body></html>"
        );
        assert!(!prefer_rich_text_over_image(
            Some("data:image/png;base64,iVBORw0KGgo="),
            Some(wrapped_html),
            None,
            true,
        ));
        assert!(!prefer_rich_text_over_image(
            Some("Preview"),
            Some(wrapped_html),
            None,
            true,
        ));

        // When no image is present on the clipboard, keep RichText instead of yielding.
        assert!(prefer_rich_text_over_image(
            Some("https://cdn.example.com/assets/hero.png?w=1200"),
            Some(chrome_html),
            None,
            false,
        ));
    }

    #[test]
    fn mixed_rich_text_selections_spreadsheets_and_rtf_stay_rich_text() {
        // Mixed web selection containing substantive prose + inline image.
        let article_html = concat!(
            "<html><body><!--StartFragment-->",
            "<p>Architecture overview:</p>",
            "<img src=\"https://example.com/diagram.png\" alt=\"diagram\"/>",
            "<!--EndFragment--></body></html>"
        );
        assert!(prefer_rich_text_over_image(
            Some("Architecture overview:"),
            Some(article_html),
            None,
            true,
        ));

        // Chinese figcaption alongside image has visible text outside tags.
        let figure_html = "<figure><img src=\"https://example.com/a.png\"><figcaption>图 1：系统架构</figcaption></figure>";
        assert!(prefer_rich_text_over_image(
            Some("图 1：系统架构"),
            Some(figure_html),
            None,
            true,
        ));

        // Excel / WPS spreadsheet HTML (even if a cell embeds a tiny icon `<img>`).
        let excel_html = concat!(
            "<html><body><!--StartFragment-->",
            "<table><tr><td>Revenue</td><td>12800</td></tr></table>",
            "<!--EndFragment--></body></html>"
        );
        assert!(prefer_rich_text_over_image(
            Some("Revenue\t12800"),
            Some(excel_html),
            None,
            true,
        ));
        let excel_with_icon_html =
            "<table><tr><td><img src=\"https://example.com/icon.png\"></td></tr></table>";
        assert!(prefer_rich_text_over_image(
            Some("icon"),
            Some(excel_with_icon_html),
            None,
            true,
        ));

        // RTF present alongside image always stays RichText (Word / WPS / Pages).
        assert!(prefer_rich_text_over_image(
            Some("Styled title"),
            Some("<img src=\"https://example.com/a.png\">"),
            Some(r"{\rtf1\ansi Styled title}"),
            true,
        ));

        // Multi-line substantive plain text must not be swallowed even if HTML is a lone `<img>`.
        assert!(prefer_rich_text_over_image(
            Some("First paragraph line\nSecond paragraph line"),
            Some("<img src=\"https://example.com/a.png\">"),
            None,
            true,
        ));
    }

    #[test]
    fn wayland_fingerprint_detects_consecutive_different_png_images_including_large_buffers() {
        let formats = vec!["image/png".to_owned()];
        assert_eq!(collect_probe_mimes(&formats), vec!["image/png"]);

        let png_a = b"\x89PNG\r\n\x1a\nfirst-screenshot-bytes";
        let png_b = b"\x89PNG\r\n\x1a\nsecond-screenshot-bytes";

        let fp_a1 = compute_probe_fingerprint(&formats, &[("image/png", png_a)]);
        let fp_a2 = compute_probe_fingerprint(&formats, &[("image/png", png_a)]);
        let fp_b = compute_probe_fingerprint(&formats, &[("image/png", png_b)]);

        assert!(fp_a1.is_some());
        assert_eq!(fp_a1, fp_a2);
        assert_ne!(fp_a1, fp_b);

        // Oversized (>16KiB) buffers sample length + head + mid + tail without full-buffer hashing.
        let mut big_a = vec![0x42u8; 64 * 1024];
        let mut big_b = big_a.clone();
        big_b[32 * 1024] = 0x99;
        let big_fp_a = compute_probe_fingerprint(&formats, &[("image/png", &big_a)]);
        let big_fp_b = compute_probe_fingerprint(&formats, &[("image/png", &big_b)]);
        assert_ne!(big_fp_a, big_fp_b);

        big_a.push(0x00);
        let big_fp_len_changed = compute_probe_fingerprint(&formats, &[("image/png", &big_a)]);
        assert_ne!(big_fp_a, big_fp_len_changed);
    }

    #[test]
    fn wayland_image_poll_throttle_backs_off_when_stationary_and_resets_on_change() {
        let mut throttle = WaylandImagePollThrottle::default();
        assert_eq!(throttle.current_stride(), 1);
        assert!(throttle.should_probe_image_now());
        throttle.record_image_unchanged();
        assert!(throttle.should_probe_image_now());
        throttle.record_image_unchanged();

        // Now stationary: stride expands to 3 ticks.
        assert_eq!(throttle.current_stride(), 3);
        assert!(!throttle.should_probe_image_now());
        assert!(!throttle.should_probe_image_now());
        assert!(throttle.should_probe_image_now());

        for _ in 0..5 {
            throttle.record_image_unchanged();
        }
        assert_eq!(throttle.current_stride(), 6);

        throttle.reset();
        assert_eq!(throttle.current_stride(), 1);
        assert!(throttle.should_probe_image_now());
    }

    #[test]
    fn wayland_fingerprint_detects_consecutive_different_files_and_rich_text() {
        let file_formats = vec!["text/uri-list".to_owned()];
        let f1 =
            compute_probe_fingerprint(&file_formats, &[("text/uri-list", b"file:///tmp/a.png")]);
        let f2 =
            compute_probe_fingerprint(&file_formats, &[("text/uri-list", b"file:///tmp/b.png")]);
        assert_ne!(f1, f2);

        let rich_formats = vec![
            "text/plain;charset=utf-8".to_owned(),
            "text/html".to_owned(),
        ];
        assert_eq!(
            collect_probe_mimes(&rich_formats),
            vec!["text/plain", "text/html"]
        );
        let r1 = compute_probe_fingerprint(
            &rich_formats,
            &[("text/plain", b"hello"), ("text/html", b"<b>hello</b>")],
        );
        let r2 = compute_probe_fingerprint(
            &rich_formats,
            &[("text/plain", b"hello"), ("text/html", b"<i>hello</i>")],
        );
        assert_ne!(r1, r2);
        assert!(compute_probe_fingerprint(&[], &[]).is_none());
    }

    #[test]
    fn wayland_fingerprint_is_format_order_invariant_and_detects_single_byte_png_change() {
        let formats_a = vec![
            "text/html".to_owned(),
            "image/png".to_owned(),
            "text/plain;charset=utf-8".to_owned(),
        ];
        let formats_b = vec![
            "text/plain;charset=utf-8".to_owned(),
            "image/png".to_owned(),
            "text/html".to_owned(),
            "image/png".to_owned(),
        ];
        let png_one = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDRpayload-01";
        let png_two = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDRpayload-02";

        let fp_order_a = compute_probe_fingerprint(
            &formats_a,
            &[("text/plain", b"cap"), ("image/png", png_one)],
        );
        let fp_order_b = compute_probe_fingerprint(
            &formats_b,
            &[("text/plain", b"cap"), ("image/png", png_one)],
        );
        assert_eq!(fp_order_a, fp_order_b);

        let fp_changed_png = compute_probe_fingerprint(
            &formats_a,
            &[("text/plain", b"cap"), ("image/png", png_two)],
        );
        assert_ne!(fp_order_a, fp_changed_png);

        let collision_a = compute_probe_fingerprint(&formats_a, &[("a", b"bc")]);
        let collision_b = compute_probe_fingerprint(&formats_a, &[("ab", b"c")]);
        assert_ne!(collision_a, collision_b);
    }

    #[test]
    fn secondary_fingerprints_cover_reencoded_rich_text_and_images() {
        let img = ClipboardPayload::Image {
            png_bytes: vec![1, 2, 3],
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            secondary_payload_fingerprint(&img).as_deref(),
            Some("img_dims:1920x1080")
        );

        let rich = ClipboardPayload::RichText {
            plain: "hello".to_owned(),
            html: Some("<b>hello</b>".to_owned()),
            rtf: None,
        };
        assert!(
            secondary_payload_fingerprint(&rich)
                .as_deref()
                .is_some_and(|s| s.starts_with("rich_plain:"))
        );

        let text = ClipboardPayload::Text {
            plain: "plain".to_owned(),
        };
        assert_eq!(secondary_payload_fingerprint(&text), None);
    }

    #[test]
    fn clipboard_retry_recovers_from_transient_lock_and_bounds_attempts() {
        let mut calls = 0usize;
        let mut sleeps = Vec::new();
        let ok = retry_clipboard_op_with(
            CLIPBOARD_LOCK_MAX_ATTEMPTS,
            CLIPBOARD_LOCK_RETRY_DELAY,
            || {
                calls += 1;
                if calls < 4 { Err("busy") } else { Ok("ready") }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(ok, Ok("ready"));
        assert_eq!(calls, 4);
        assert_eq!(sleeps, vec![CLIPBOARD_LOCK_RETRY_DELAY; 3]);

        let mut fail_calls = 0usize;
        let mut fail_sleeps = 0usize;
        let err: Result<(), &str> = retry_clipboard_op_with(
            CLIPBOARD_LOCK_MAX_ATTEMPTS,
            CLIPBOARD_LOCK_RETRY_DELAY,
            || {
                fail_calls += 1;
                Err("locked")
            },
            |_| fail_sleeps += 1,
        );
        assert_eq!(err, Err("locked"));
        assert_eq!(fail_calls, CLIPBOARD_LOCK_MAX_ATTEMPTS);
        assert_eq!(fail_sleeps, CLIPBOARD_LOCK_MAX_ATTEMPTS - 1);
    }

    #[test]
    fn watcher_restart_backoff_scales_and_caps() {
        assert_eq!(next_watcher_backoff_ms(0), 250);
        assert_eq!(next_watcher_backoff_ms(1), 500);
        assert_eq!(next_watcher_backoff_ms(2), 1_000);
        assert_eq!(next_watcher_backoff_ms(3), 2_000);
        assert_eq!(next_watcher_backoff_ms(99), 2_000);
    }

    #[test]
    fn whitespace_only_plain_and_rich_ghost_entries_are_filtered_out() {
        assert_eq!(
            resolve_clipboard_text_or_image_payload(
                Some("   \t\r\n\u{00A0}  ".to_owned()),
                None,
                None,
                false,
                false,
                MAX_CLIP_TEXT_BYTES,
                || None,
            ),
            ClipboardReadOutcome::Skipped
        );

        let ghost_html = "<html><head><style>body { color: red; }</style></head><body><!--StartFragment--><p>&nbsp;  </p><br><!--EndFragment--></body></html>";
        assert!(!has_substantive_html(ghost_html));
        assert_eq!(
            resolve_clipboard_text_or_image_payload(
                Some(" \n\t ".to_owned()),
                Some(ghost_html.to_owned()),
                None,
                false,
                false,
                MAX_CLIP_TEXT_BYTES,
                || None,
            ),
            ClipboardReadOutcome::Skipped
        );

        let ghost_rtf = r"{\rtf1\ansi\deff0 {\fonttbl{\f0 Arial;}} {\colortbl;\red0\green0\blue0;} \par \tab \'20 \'a0 }";
        assert!(!has_substantive_rtf(ghost_rtf));
        assert_eq!(
            resolve_clipboard_text_or_image_payload(
                Some("   ".to_owned()),
                None,
                Some(ghost_rtf.to_owned()),
                false,
                false,
                MAX_CLIP_TEXT_BYTES,
                || None,
            ),
            ClipboardReadOutcome::Skipped
        );

        // Substantive HTML or RTF with empty plain text is preserved.
        assert!(has_substantive_html("<div><b>Hello</b></div>"));
        assert!(has_substantive_rtf(r"{\rtf1\ansi Hello}"));
        assert!(has_substantive_rtf(r"{\rtf1\ansi \u20013?}"));
        assert!(matches!(
            resolve_clipboard_text_or_image_payload(
                Some("  ".to_owned()),
                Some("<div><b>Hello</b></div>".to_owned()),
                None,
                false,
                false,
                MAX_CLIP_TEXT_BYTES,
                || None,
            ),
            ClipboardReadOutcome::Captured(ClipboardPayload::RichText { .. }, _)
        ));
    }

    #[test]
    fn oversized_office_html_rtf_are_dropped_and_plain_text_truncates_on_utf8_boundary() {
        assert_eq!(MAX_CLIP_TEXT_BYTES, 16 * 1024 * 1024);

        // Multi-byte UTF-8 boundary: "你好世界" = 12 bytes (3 bytes each); cap at 7 -> "你好" (6 bytes).
        assert_eq!(truncate_utf8_bytes("你好世界", 7), "你好");
        assert_eq!(truncate_utf8_bytes("你好世界", 6), "你好");
        assert_eq!(truncate_utf8_bytes("你好世界", 12), "你好世界");

        // Oversized HTML + RTF drop down to bounded plain text (`ClipboardPayload::Text`).
        let outcome = resolve_clipboard_text_or_image_payload(
            Some("你好世界😀".to_owned()),
            Some("<table><tr><td>oversized-html-table</td></tr></table>".to_owned()),
            Some(r"{\rtf1\ansi oversized-rtf-document-content}".to_owned()),
            false,
            false,
            10,
            || None,
        );
        let expected_payload = ClipboardPayload::Text {
            plain: "你好世".to_owned(),
        };
        let expected_hash = payload_hash(&expected_payload);
        assert_eq!(
            outcome,
            ClipboardReadOutcome::Captured(expected_payload, expected_hash)
        );

        // Oversized HTML with no plain text at all is skipped cleanly instead of bloating storage.
        let html_only_oversized = resolve_clipboard_text_or_image_payload(
            None,
            Some("<div>oversized-html-only</div>".to_owned()),
            None,
            false,
            false,
            8,
            || None,
        );
        assert_eq!(html_only_oversized, ClipboardReadOutcome::Skipped);
    }

    #[test]
    fn deferred_word_link_object_skips_image_materialization_while_keeping_text() {
        let mut image_reader_called = false;
        let with_text = resolve_clipboard_text_or_image_payload(
            Some("Bookmarked paragraph".to_owned()),
            Some("<img src=\"cid:word-preview\">".to_owned()),
            None,
            true,
            true,
            MAX_CLIP_TEXT_BYTES,
            || {
                image_reader_called = true;
                Some((
                    ClipboardPayload::Image {
                        png_bytes: vec![1, 2, 3],
                        width: 10,
                        height: 10,
                    },
                    "should-not-happen".to_owned(),
                ))
            },
        );
        assert!(
            !image_reader_called,
            "deferred Word link-object clipboard must never invoke image materialization"
        );
        assert!(matches!(
            with_text,
            ClipboardReadOutcome::Captured(ClipboardPayload::RichText { .. }, _)
        ));

        let mut pure_img_reader_called = false;
        let pure_deferred_image = resolve_clipboard_text_or_image_payload(
            None,
            None,
            None,
            true,
            true,
            MAX_CLIP_TEXT_BYTES,
            || {
                pure_img_reader_called = true;
                None
            },
        );
        assert!(!pure_img_reader_called);
        assert_eq!(pure_deferred_image, ClipboardReadOutcome::Skipped);
    }

    #[test]
    fn normalize_html_for_clipboard_write_strips_cf_html_headers_without_double_wrapping() {
        let cf_html = concat!(
            "Version:0.9\r\n",
            "StartHTML:0000000105\r\n",
            "EndHTML:0000000240\r\n",
            "StartFragment:0000000141\r\n",
            "EndFragment:0000000204\r\n",
            "SourceURL:https://example.com\r\n",
            "<html>\r\n<body>\r\n",
            "<!--StartFragment--><b>Hello &amp; <i>World</i></b><!--EndFragment-->\r\n",
            "</body>\r\n</html>"
        );
        assert_eq!(
            normalize_html_for_clipboard_write(cf_html),
            "<b>Hello &amp; <i>World</i></b>"
        );

        // Nested double-wrapped CF_HTML from prior corrupted round-trips is also unwrapped cleanly.
        let double_wrapped = format!(
            "Version:0.9\r\nStartHTML:0000000097\r\nEndHTML:0000000500\r\nStartFragment:0000000133\r\nEndFragment:0000000460\r\n<html><body><!--StartFragment-->{cf_html}<!--EndFragment--></body></html>"
        );
        assert_eq!(
            normalize_html_for_clipboard_write(&double_wrapped),
            "<b>Hello &amp; <i>World</i></b>"
        );

        // CF_HTML without fragment markers still strips metadata headers and returns clean HTML.
        let header_only = "Version:0.9\r\nStartHTML:0000000060\r\nEndHTML:0000000110\r\n<html><body><p>Body</p></body></html>";
        assert_eq!(
            normalize_html_for_clipboard_write(header_only),
            "<html><body><p>Body</p></body></html>"
        );

        // Ordinary HTML (even mentioning Version:0.9 in text) passes through untouched.
        let plain_html = "<p>Version:0.9 StartHTML:0000000105</p>";
        assert_eq!(normalize_html_for_clipboard_write(plain_html), plain_html);
    }

    #[test]
    fn heavy_deferred_design_formats_skip_bitmap_rasterization_while_keeping_valid_text() {
        let ps_formats = vec!["Adobe Photoshop Image".to_owned(), "CF_DIB".to_owned()];
        assert!(should_skip_deferred_image_read(false, &ps_formats));

        let mut img_called = false;
        let ps_object_only = resolve_clipboard_text_or_image_payload(
            None,
            None,
            None,
            true,
            should_skip_deferred_image_read(false, &ps_formats),
            MAX_CLIP_TEXT_BYTES,
            || {
                img_called = true;
                None
            },
        );
        assert!(!img_called);
        assert_eq!(ps_object_only, ClipboardReadOutcome::Skipped);

        // Copying text from a Photoshop/AutoCAD text box still captures the plain text cleanly.
        let cad_formats = vec!["AutoCAD.r24".to_owned(), "CF_UNICODETEXT".to_owned()];
        let mut cad_img_called = false;
        let cad_text = resolve_clipboard_text_or_image_payload(
            Some("DIMENSION_LABEL_42".to_owned()),
            None,
            None,
            true,
            should_skip_deferred_image_read(false, &cad_formats),
            MAX_CLIP_TEXT_BYTES,
            || {
                cad_img_called = true;
                None
            },
        );
        assert!(!cad_img_called);
        assert!(matches!(
            cad_text,
            ClipboardReadOutcome::Captured(ClipboardPayload::Text { ref plain }, _)
                if plain == "DIMENSION_LABEL_42"
        ));
    }

    #[test]
    fn windows_png_alpha_write_prefers_multi_format_and_falls_back_cleanly() {
        let mut fallback_called = false;
        let ok_multi = write_windows_png_with_fallback::<&str, _, _>(
            || Ok(()),
            || {
                fallback_called = true;
                Ok(())
            },
        );
        assert_eq!(ok_multi, Ok(true));
        assert!(!fallback_called);

        let mut fallback_called_2 = false;
        let ok_fallback = write_windows_png_with_fallback::<&str, _, _>(
            || Err("multi-format unsupported"),
            || {
                fallback_called_2 = true;
                Ok(())
            },
        );
        assert_eq!(ok_fallback, Ok(false));
        assert!(fallback_called_2);

        let both_failed = write_windows_png_with_fallback::<&str, _, _>(
            || Err("multi failed"),
            || Err("fallback failed"),
        );
        assert_eq!(both_failed, Err("fallback failed"));
    }

    #[test]
    fn backoff_sequence_supersede_and_wayland_resume_resync_behave_accurately() {
        assert_eq!(clipboard_backoff_ms_for_window(Some("mstsc.exe"), None), 80);
        assert_eq!(
            clipboard_backoff_ms_for_window(None, Some(r"C:\Windows\System32\SnippingTool.exe")),
            100
        );
        assert_eq!(
            clipboard_backoff_ms_for_window(Some("soffice.bin"), None),
            60
        );
        assert_eq!(clipboard_backoff_ms_for_window(Some("Notepad"), None), 0);

        assert!(is_clipboard_sequence_superseded(Some(10), Some(11)));
        assert!(!is_clipboard_sequence_superseded(Some(10), Some(10)));
        assert!(!is_clipboard_sequence_superseded(None, Some(11)));

        // Resuming from pause or advancing baseline epoch forces silent Wayland resync.
        assert!(!should_resync_wayland_baseline(false, 2, 2));
        assert!(should_resync_wayland_baseline(true, 2, 2));
        assert!(should_resync_wayland_baseline(false, 2, 3));
    }
}
