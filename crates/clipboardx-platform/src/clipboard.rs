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
use image::ImageFormat;
use sha2::{Digest, Sha256};

use crate::ffi;
use crate::privacy::{CaptureGate, SelfWriteSuppressor};

const CLIPBOARD_LOCK_MAX_ATTEMPTS: usize = 6;
const CLIPBOARD_LOCK_RETRY_DELAY: Duration = Duration::from_millis(15);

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

#[derive(Clone)]
struct HandlerAdapter {
    gate: CaptureGate,
    suppressor: SelfWriteSuppressor,
    on_event: Arc<ClipboardEventHandler>,
}

impl ClipboardHandler for HandlerAdapter {
    fn on_clipboard_change(&mut self) {
        let win_info = ffi::query_active_window_info();
        let captured = retry_clipboard_op(|| {
            let ctx = ClipboardContext::new().map_err(|err| err.to_string())?;
            let formats = ctx.available_formats().unwrap_or_default();
            if self.gate.should_skip_capture(
                win_info.app_name.as_deref(),
                win_info.app_id.as_deref(),
                &formats,
            ) {
                return Ok(None);
            }
            let payload_and_hash = read_clipboard_payload(&ctx);
            if payload_and_hash.is_none() && !formats.is_empty() {
                return Err("transient empty clipboard read while formats advertised".to_owned());
            }
            Ok(payload_and_hash)
        });

        let Ok(Some((payload, hash))) = captured else {
            return;
        };

        if self.suppressor.should_ignore(&hash) {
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
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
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

/// On Linux Wayland (`wlr-data-control` / `ext-data-control`), `clipboard-rs`'s built-in watcher
/// only compares MIME type lists and plain text, which misses consecutive copies of different
/// `image/png` images or `text/uri-list` file selections. This watcher hashes the raw bytes of
/// offered payload formats (without decoding PNG pixels) to reliably detect every change.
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
            const SLEEP_SLICE_MS: u64 = 50;

            let mut last_fp = probe_wayland_fingerprint(&initial_ctx);
            drop(initial_ctx);

            while !stop_worker.load(Ordering::Acquire) {
                let mut slept = 0u64;
                while slept < POLL_INTERVAL_MS {
                    if stop_worker.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(SLEEP_SLICE_MS));
                    slept += SLEEP_SLICE_MS;
                }

                let Ok(ctx) = ClipboardContext::new() else {
                    continue;
                };
                let next_fp = probe_wayland_fingerprint(&ctx);
                if next_fp != last_fp {
                    last_fp = next_fp;
                    if last_fp.is_some() {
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
fn probe_wayland_fingerprint(ctx: &ClipboardContext) -> Option<[u8; 32]> {
    let formats = ctx.available_formats().ok()?;
    if formats.is_empty() {
        return None;
    }

    let probe_mimes = collect_probe_mimes(&formats);
    let mut owned_buffers: Vec<(&'static str, Vec<u8>)> = Vec::with_capacity(probe_mimes.len());
    for mime in probe_mimes {
        let bytes = if mime == "text/plain" {
            ctx.get_text().ok().map(String::into_bytes)
        } else {
            ctx.get_buffer(mime).ok()
        };
        if let Some(data) = bytes {
            owned_buffers.push((mime, data));
        }
    }

    let borrowed: Vec<(&str, &[u8])> = owned_buffers
        .iter()
        .map(|(mime, data)| (*mime, data.as_slice()))
        .collect();
    compute_probe_fingerprint(&formats, &borrowed)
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
fn compute_probe_fingerprint(formats: &[String], buffers: &[(&str, &[u8])]) -> Option<[u8; 32]> {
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
    hasher.update(b"payloads:");
    for (mime, bytes) in buffers {
        hasher.update((mime.len() as u64).to_le_bytes());
        hasher.update(mime.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    Some(hasher.finalize().into())
}

pub fn read_payload_snapshot() -> Result<Option<ClipboardPayload>, PlatformError> {
    retry_clipboard_op(|| {
        let ctx = ClipboardContext::new()
            .map_err(|err| PlatformError::Clipboard(format!("open clipboard failed: {err}")))?;
        Ok(read_clipboard_payload(&ctx).map(|(payload, _)| payload))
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

pub fn write_clipboard_payload(
    payload: &ClipboardPayload,
    suppressor: &SelfWriteSuppressor,
) -> Result<(), PlatformError> {
    let hash = payload_hash(payload);
    suppressor.suppress_for(hash, Duration::from_millis(800));

    retry_clipboard_op(|| {
        let ctx = ClipboardContext::new()
            .map_err(|err| PlatformError::Clipboard(format!("open clipboard failed: {err}")))?;

        match payload {
            ClipboardPayload::Text { plain } => ctx
                .set_text(plain.clone())
                .map_err(|err| PlatformError::Clipboard(format!("set text failed: {err}")))?,
            ClipboardPayload::RichText { plain, html, rtf } => {
                let mut contents = vec![clipboard_rs::ClipboardContent::Text(plain.clone())];
                if let Some(h) = html {
                    contents.push(clipboard_rs::ClipboardContent::Html(h.clone()));
                }
                if let Some(r) = rtf {
                    contents.push(clipboard_rs::ClipboardContent::Rtf(r.clone()));
                }
                ctx.set(contents).map_err(|err| {
                    PlatformError::Clipboard(format!("set rich text failed: {err}"))
                })?;
            }
            ClipboardPayload::Image { png_bytes, .. } => {
                let img = RustImageData::from_bytes(png_bytes)
                    .map_err(|err| PlatformError::Clipboard(format!("decode png failed: {err}")))?;
                ctx.set_image(img)
                    .map_err(|err| PlatformError::Clipboard(format!("set image failed: {err}")))?;
            }
            ClipboardPayload::Files { paths } => {
                ctx.set_files(paths.clone())
                    .map_err(|err| PlatformError::Clipboard(format!("set files failed: {err}")))?;
            }
        }

        Ok(())
    })
}

/// Decides whether simultaneous `Text + (HTML | RTF)` clipboard representations (such as
/// spreadsheet cells copied from Excel/WPS or formatted Word/browser selections that also
/// place a fallback preview bitmap on the clipboard) should take precedence over `Image`.
fn prefer_rich_text_over_image(plain: Option<&str>, html: Option<&str>, rtf: Option<&str>) -> bool {
    plain.is_some_and(|p| !p.trim().is_empty()) && (html.is_some() || rtf.is_some())
}

fn read_clipboard_payload(ctx: &ClipboardContext) -> Option<(ClipboardPayload, String)> {
    // 1. Files take precedence when Explorer/Finder puts path lists + text representation.
    if ctx.has(ContentFormat::Files)
        && let Ok(files) = ctx.get_files()
        && !files.is_empty()
    {
        let payload = ClipboardPayload::Files { paths: files };
        let hash = payload_hash(&payload);
        return Some((payload, hash));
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

    // 2. Structured RichText (non-empty text + HTML/RTF, e.g. Excel/WPS cells or rich documents)
    // takes precedence over auxiliary preview bitmaps placed alongside it.
    if prefer_rich_text_over_image(plain.as_deref(), html.as_deref(), rtf.as_deref()) {
        let payload = ClipboardPayload::RichText {
            plain: plain.unwrap_or_default(),
            html,
            rtf,
        };
        let hash = payload_hash(&payload);
        return Some((payload, hash));
    }

    // 3. Pure Image data (screenshots, copied images, canvas exports).
    if ctx.has(ContentFormat::Image)
        && let Ok(img) = ctx.get_image()
        && !img.is_empty()
        && let Ok(dyn_img) = img.get_dynamic_image()
    {
        let width = dyn_img.width();
        let height = dyn_img.height();
        let mut cursor = Cursor::new(Vec::new());
        if dyn_img.write_to(&mut cursor, ImageFormat::Png).is_ok() {
            let png_bytes = cursor.into_inner();
            let payload = ClipboardPayload::Image {
                png_bytes,
                width,
                height,
            };
            let hash = payload_hash(&payload);
            return Some((payload, hash));
        }
    }

    // 4. Plain Text or HTML/RTF without plain text.
    match (plain, html, rtf) {
        (Some(p), None, None) if !p.is_empty() => {
            let payload = ClipboardPayload::Text { plain: p };
            let hash = payload_hash(&payload);
            Some((payload, hash))
        }
        (p_opt, h_opt, r_opt) if h_opt.is_some() || r_opt.is_some() => {
            let plain = p_opt.unwrap_or_default();
            let payload = ClipboardPayload::RichText {
                plain,
                html: h_opt,
                rtf: r_opt,
            };
            let hash = payload_hash(&payload);
            Some((payload, hash))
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
    fn prefers_rich_text_for_spreadsheet_cells_while_preserving_pure_screenshots() {
        // Excel/WPS copies TSV plain text + HTML table + preview bitmap -> RichText wins
        assert!(prefer_rich_text_over_image(
            Some("A1\tB1\n10\t20"),
            Some("<table><tr><td>A1</td><td>B1</td></tr></table>"),
            None
        ));
        // Pure screenshot or "Copy Image" has no structured HTML+plain combo -> Image wins
        assert!(!prefer_rich_text_over_image(None, None, None));
        assert!(!prefer_rich_text_over_image(
            Some(""),
            Some("<img src='x'>"),
            None
        ));
    }

    #[test]
    fn wayland_fingerprint_detects_consecutive_different_png_images() {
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
        // Same MIME set reported in different orders or with duplicates must hash identically.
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

        // Changing a single trailing byte in the raw PNG must yield a distinct SHA-256 fingerprint.
        let fp_changed_png = compute_probe_fingerprint(
            &formats_a,
            &[("text/plain", b"cap"), ("image/png", png_two)],
        );
        assert_ne!(fp_order_a, fp_changed_png);

        // Length-prefixed framing prevents boundary concatenation collisions.
        let collision_a = compute_probe_fingerprint(&formats_a, &[("a", b"bc")]);
        let collision_b = compute_probe_fingerprint(&formats_a, &[("ab", b"c")]);
        assert_ne!(collision_a, collision_b);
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
}
