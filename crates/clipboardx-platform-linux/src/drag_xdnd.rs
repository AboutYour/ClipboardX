//! Linux X11 XDND v5 [`DragBackend`] implementation.
//!
//! Migrates the full native X11 XDND drag-out protocol: `XdndProxy` bidirectional validation,
//! `XdndAware` negotiation (v3..=v5), initial `XdndEnter`/`XdndPosition` seeding, real event
//! timestamp propagation on `XdndDrop`, `SelectionRequest` payload serving (`TARGETS`,
//! `text/uri-list`, UTF-8/plain text MIME types), `XQueryKeymap` `Esc` cancellation, right-click
//! cancellation, and [`ActiveNativeDragGuard`] lifetime tracking.

use std::time::Duration;

use clipboardx_platform_shared::{DragBackend, NativeDragData, NativeDragOutcome};

use crate::LinuxBackend;

/// Maximum time to keep serving `SelectionRequest` after sending `XdndDrop` while waiting for
/// the target application's `XdndFinished` confirmation (immediate exit once `XdndFinished` arrives).
pub const XDND_DROP_FINISH_TIMEOUT: Duration = Duration::from_millis(2_500);

/// Packs signed root pointer coordinates `(x, y)` into the XDND `XdndPosition` `data.l[2]`
/// `(x << 16) | y` 32-bit unsigned word, clamping each axis to `0..=0xFFFF` to prevent negative
/// or out-of-range multi-monitor coordinates from corrupting adjacent bit fields.
pub fn pack_xdnd_position_xy(x: i32, y: i32) -> u32 {
    let clamped_x = x.clamp(0, 0xFFFF) as u32;
    let clamped_y = y.clamp(0, 0xFFFF) as u32;
    (clamped_x << 16) | clamped_y
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(unsafe_code)]
mod imp {
    use std::ffi::{CString, c_int, c_long, c_uint, c_ulong, c_void};
    use std::ptr::null;
    use std::time::{Duration, Instant};

    use clipboardx_platform_shared::{
        ActiveNativeDragGuard, NativeDragData, NativeDragOutcome, encode_uri_list, is_http_url,
        x11_keymap_has_keycode,
    };

    use super::{XDND_DROP_FINISH_TIMEOUT, pack_xdnd_position_xy};
    use crate::x11_dl::{
        ANY_PROPERTY_TYPE, BUTTON_PRESS, BUTTON_PRESS_MASK, BUTTON_RELEASE, BUTTON_RELEASE_MASK,
        BUTTON1_MASK, CLIENT_MESSAGE, CURRENT_TIME, GRAB_MODE_ASYNC, MOTION_NOTIFY, NONE,
        POINTER_MOTION_MASK, PROP_MODE_REPLACE, SELECTION_NOTIFY, SELECTION_REQUEST, X11Api,
        XA_ATOM, XA_WINDOW, XClientMessageData, XClientMessageEvent, XEvent, XSelectionEvent,
        XSelectionRequestEvent, clong_to_ulong, i64_to_clong, read_single_long_prop_raw,
        u32_to_clong, ulong_to_clong, x11,
    };

    const XK_ESCAPE: c_ulong = 0xFF1B;

    /// RAII cleanup guard ensuring X11 pointer grab, source window, and private Display are
    /// always released regardless of how the XDND drag loop exits.
    struct XdndSessionCleanup<'a> {
        api: &'a X11Api,
        dpy: *mut c_void,
        src_win: c_ulong,
        pointer_grabbed: bool,
    }

    impl Drop for XdndSessionCleanup<'_> {
        fn drop(&mut self) {
            // SAFETY: Releases only resources acquired on this private `Display*`.
            unsafe {
                if self.pointer_grabbed {
                    let _ = (self.api.ungrab_pointer)(self.dpy, CURRENT_TIME);
                }
                if self.src_win != NONE {
                    let _ = (self.api.destroy_window)(self.dpy, self.src_win);
                }
                if !self.dpy.is_null() {
                    let _ = (self.api.close_display)(self.dpy);
                }
            }
        }
    }

    unsafe fn intern_atom(api: &X11Api, dpy: *mut c_void, name: &str) -> c_ulong {
        let Ok(cstr) = CString::new(name) else {
            return NONE;
        };
        // SAFETY: `dpy` is an open X11 Display connection and `cstr` is NUL-terminated.
        unsafe { (api.intern_atom)(dpy, cstr.as_ptr(), 0) }
    }

    unsafe fn xdnd_aware_version(
        api: &X11Api,
        dpy: *mut c_void,
        win: c_ulong,
        aware_atom: c_ulong,
    ) -> Option<c_long> {
        let min_ver = i64_to_clong(3);
        // SAFETY: Reads `XdndAware` property safely on `win` via `read_unaligned`.
        unsafe {
            read_single_long_prop_raw(api, dpy, win, aware_atom, ANY_PROPERTY_TYPE)
                .filter(|&v| v >= min_ver)
        }
    }

    unsafe fn resolve_xdnd_proxy(
        api: &X11Api,
        dpy: *mut c_void,
        win: c_ulong,
        proxy_atom: c_ulong,
    ) -> Option<c_ulong> {
        // SAFETY: Per XDND v5 spec, a proxy window must also point `XdndProxy` back to itself.
        unsafe {
            let proxy = clong_to_ulong(read_single_long_prop_raw(
                api, dpy, win, proxy_atom, XA_WINDOW,
            )?);
            if proxy == NONE {
                return None;
            }
            let check = clong_to_ulong(read_single_long_prop_raw(
                api, dpy, proxy, proxy_atom, XA_WINDOW,
            )?);
            if check == proxy { Some(proxy) } else { None }
        }
    }

    unsafe fn find_xdnd_target(
        api: &X11Api,
        dpy: *mut c_void,
        root: c_ulong,
        root_x: c_int,
        root_y: c_int,
        aware_atom: c_ulong,
        proxy_atom: c_ulong,
    ) -> Option<(c_ulong, c_long)> {
        let max_ver = i64_to_clong(5);
        let mut cur = root;
        let mut best: Option<(c_ulong, c_long)> = None;
        for _ in 0..16 {
            let mut dst_x = 0;
            let mut dst_y = 0;
            let mut child: c_ulong = 0;
            // SAFETY: Walks down the X11 window hierarchy beneath `(root_x, root_y)`.
            let ok = unsafe {
                (api.translate_coordinates)(
                    dpy, root, cur, root_x, root_y, &mut dst_x, &mut dst_y, &mut child,
                )
            };
            if ok == 0 || child == NONE {
                break;
            }
            // SAFETY: Validates optional `XdndProxy` first, then reads `XdndAware`.
            unsafe {
                let target = resolve_xdnd_proxy(api, dpy, child, proxy_atom).unwrap_or(child);
                if let Some(ver) = xdnd_aware_version(api, dpy, target, aware_atom) {
                    best = Some((target, ver.min(max_ver)));
                }
            }
            cur = child;
        }
        best
    }

    unsafe fn is_keycode_pressed(api: &X11Api, dpy: *mut c_void, keycode: u8) -> bool {
        if keycode == 0 {
            return false;
        }
        let mut keymap = [0u8; 32];
        // SAFETY: `XQueryKeymap` writes 32 key-state bytes into `keymap`.
        unsafe {
            let _ = (api.query_keymap)(dpy, keymap.as_mut_ptr().cast());
        }
        x11_keymap_has_keycode(&keymap, keycode)
    }

    unsafe fn send_client_msg(
        api: &X11Api,
        dpy: *mut c_void,
        target: c_ulong,
        msg_type: c_ulong,
        data: [c_long; 5],
    ) {
        let mut ev = XEvent {
            client: XClientMessageEvent {
                event_type: CLIENT_MESSAGE,
                _serial: 0,
                _send_event: 1,
                _display: dpy,
                _window: target,
                message_type: msg_type,
                _format: 32,
                data: XClientMessageData { l: data },
            },
        };
        // SAFETY: Sends a fully initialized 32-bit XDND `ClientMessage` to `target`.
        unsafe {
            let _ = (api.send_event)(dpy, target, 0, 0, &mut ev);
            let _ = (api.flush)(dpy);
        }
    }

    pub(super) fn start_xdnd_drag(data: &NativeDragData) -> NativeDragOutcome {
        let (payload_bytes, uri_list_bytes, is_files) = match data {
            NativeDragData::Text(text) => {
                if text.is_empty() {
                    return NativeDragOutcome::Cancelled;
                }
                let trimmed = text.trim();
                let url_uri = is_http_url(trimmed).then(|| format!("{trimmed}\r\n").into_bytes());
                (text.as_bytes().to_vec(), url_uri, false)
            }
            NativeDragData::Files(paths) => {
                if paths.iter().all(|p| p.as_os_str().is_empty()) {
                    return NativeDragOutcome::Cancelled;
                }
                let encoded = encode_uri_list(paths);
                (encoded.clone(), Some(encoded), true)
            }
        };

        let Some(api) = x11() else {
            return NativeDragOutcome::Unsupported;
        };

        // SAFETY: Opens a private X11 connection for the synchronous XDND drag loop;
        // `XdndSessionCleanup` guarantees pointer ungrab, window destruction, and Display close.
        unsafe {
            let dpy = (api.open_display)(null());
            if dpy.is_null() {
                return NativeDragOutcome::Unsupported;
            }
            let mut cleanup = XdndSessionCleanup {
                api,
                dpy,
                src_win: NONE,
                pointer_grabbed: false,
            };

            let root = (api.default_root_window)(dpy);
            let mut qr_root: c_ulong = 0;
            let mut qr_child: c_ulong = 0;
            let mut rx = 0;
            let mut ry = 0;
            let mut wx = 0;
            let mut wy = 0;
            let mut mask: c_uint = 0;
            let ptr_ok = (api.query_pointer)(
                dpy,
                root,
                &mut qr_root,
                &mut qr_child,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            );
            if ptr_ok == 0 || (mask & BUTTON1_MASK) == 0 {
                return NativeDragOutcome::Cancelled;
            }

            let _drag_flag_guard = ActiveNativeDragGuard::enter();

            let xdnd_aware = intern_atom(api, dpy, "XdndAware");
            let xdnd_proxy = intern_atom(api, dpy, "XdndProxy");
            let xdnd_selection = intern_atom(api, dpy, "XdndSelection");
            let xdnd_enter = intern_atom(api, dpy, "XdndEnter");
            let xdnd_type_list = intern_atom(api, dpy, "XdndTypeList");
            let xdnd_position = intern_atom(api, dpy, "XdndPosition");
            let xdnd_status = intern_atom(api, dpy, "XdndStatus");
            let xdnd_leave = intern_atom(api, dpy, "XdndLeave");
            let xdnd_drop = intern_atom(api, dpy, "XdndDrop");
            let xdnd_finished = intern_atom(api, dpy, "XdndFinished");
            let xdnd_action_copy = intern_atom(api, dpy, "XdndActionCopy");
            let targets_atom = intern_atom(api, dpy, "TARGETS");
            let uri_list_atom = intern_atom(api, dpy, "text/uri-list");

            let mime_atoms: Vec<c_ulong> = if is_files {
                vec![uri_list_atom]
            } else {
                let mut atoms = vec![
                    intern_atom(api, dpy, "UTF8_STRING"),
                    intern_atom(api, dpy, "text/plain;charset=utf-8"),
                    intern_atom(api, dpy, "text/plain;charset=UTF-8"),
                    intern_atom(api, dpy, "text/plain"),
                    intern_atom(api, dpy, "STRING"),
                ];
                if uri_list_bytes.is_some() {
                    atoms.push(uri_list_atom);
                }
                atoms
            };

            let src_win = (api.create_simple_window)(dpy, root, -10, -10, 1, 1, 0, 0, 0);
            if src_win == NONE {
                return NativeDragOutcome::Unsupported;
            }
            cleanup.src_win = src_win;

            let _ = (api.change_property)(
                dpy,
                src_win,
                xdnd_type_list,
                XA_ATOM,
                32,
                PROP_MODE_REPLACE,
                mime_atoms.as_ptr().cast(),
                mime_atoms.len() as c_int,
            );
            let _ = (api.set_selection_owner)(dpy, xdnd_selection, src_win, CURRENT_TIME);
            let grab_status = (api.grab_pointer)(
                dpy,
                root,
                0,
                (BUTTON_PRESS_MASK | BUTTON_RELEASE_MASK | POINTER_MOTION_MASK) as c_uint,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                NONE,
                NONE,
                CURRENT_TIME,
            );
            if grab_status != 0 {
                return NativeDragOutcome::Cancelled;
            }
            cleanup.pointer_grabbed = true;

            let esc_keycode = (api.keysym_to_keycode)(dpy, XK_ESCAPE);
            let mut current_target: Option<(c_ulong, c_long)> = None;
            let mut target_accepts = false;
            let mut drop_sent_at: Option<Instant> = None;
            let mut last_event_time: c_ulong = CURRENT_TIME;
            let mut outcome = NativeDragOutcome::Cancelled;
            let loop_started = Instant::now();

            let update_target_and_position =
                |mx: c_int,
                 my: c_int,
                 event_time: c_ulong,
                 current_target: &mut Option<(c_ulong, c_long)>,
                 target_accepts: &mut bool| {
                    let next_target =
                        find_xdnd_target(api, dpy, root, mx, my, xdnd_aware, xdnd_proxy);
                    if next_target.map(|t| t.0) != current_target.map(|t| t.0) {
                        if let Some((prev_win, _)) = *current_target {
                            send_client_msg(
                                api,
                                dpy,
                                prev_win,
                                xdnd_leave,
                                [ulong_to_clong(src_win), 0, 0, 0, 0],
                            );
                        }
                        *current_target = next_target;
                        *target_accepts = false;
                        if let Some((new_win, ver)) = *current_target {
                            let has_more: c_long = if mime_atoms.len() > 3 { 1 } else { 0 };
                            let flags = ((ver & 0xFF) << 24) | has_more;
                            send_client_msg(
                                api,
                                dpy,
                                new_win,
                                xdnd_enter,
                                [
                                    ulong_to_clong(src_win),
                                    flags,
                                    ulong_to_clong(mime_atoms.first().copied().unwrap_or(0)),
                                    ulong_to_clong(mime_atoms.get(1).copied().unwrap_or(0)),
                                    ulong_to_clong(mime_atoms.get(2).copied().unwrap_or(0)),
                                ],
                            );
                        }
                    }
                    if let Some((target_win, _)) = *current_target {
                        let packed_xy = u32_to_clong(pack_xdnd_position_xy(mx, my));
                        send_client_msg(
                            api,
                            dpy,
                            target_win,
                            xdnd_position,
                            [
                                ulong_to_clong(src_win),
                                0,
                                packed_xy,
                                ulong_to_clong(event_time),
                                ulong_to_clong(xdnd_action_copy),
                            ],
                        );
                    }
                };

            // Seed initial target immediately so releasing without additional motion still drops.
            update_target_and_position(
                rx,
                ry,
                CURRENT_TIME,
                &mut current_target,
                &mut target_accepts,
            );

            let handle_selection_request = |req: XSelectionRequestEvent| {
                let prop = if req.property == NONE {
                    req.target
                } else {
                    req.property
                };
                let mut reply_prop = NONE;
                if req.target == targets_atom {
                    let mut supported = vec![targets_atom];
                    supported.extend_from_slice(&mime_atoms);
                    let _ = (api.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        XA_ATOM,
                        32,
                        PROP_MODE_REPLACE,
                        supported.as_ptr().cast(),
                        supported.len() as c_int,
                    );
                    reply_prop = prop;
                } else if req.target == uri_list_atom
                    && let Some(uri_bytes) = uri_list_bytes.as_ref()
                {
                    let _ = (api.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        req.target,
                        8,
                        PROP_MODE_REPLACE,
                        uri_bytes.as_ptr(),
                        uri_bytes.len() as c_int,
                    );
                    reply_prop = prop;
                } else if mime_atoms.contains(&req.target) {
                    let _ = (api.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        req.target,
                        8,
                        PROP_MODE_REPLACE,
                        payload_bytes.as_ptr(),
                        payload_bytes.len() as c_int,
                    );
                    reply_prop = prop;
                }
                let mut notify = XEvent {
                    sel_notify: XSelectionEvent {
                        event_type: SELECTION_NOTIFY,
                        _serial: 0,
                        _send_event: 1,
                        _display: dpy,
                        _requestor: req.requestor,
                        _selection: req.selection,
                        _target: req.target,
                        property: reply_prop,
                        _time: req.time,
                    },
                };
                let _ = (api.send_event)(dpy, req.requestor, 0, 0, &mut notify);
                let _ = (api.flush)(dpy);
            };

            loop {
                if loop_started.elapsed() > Duration::from_secs(60) {
                    break;
                }
                if let Some(sent_at) = drop_sent_at
                    && sent_at.elapsed() > XDND_DROP_FINISH_TIMEOUT
                {
                    break;
                }

                if (api.pending)(dpy) == 0 {
                    if drop_sent_at.is_none() {
                        // Poll `Esc` via `XQueryKeymap` without stealing global keyboard grab.
                        if is_keycode_pressed(api, dpy, esc_keycode) {
                            if let Some((target_win, _)) = current_target {
                                send_client_msg(
                                    api,
                                    dpy,
                                    target_win,
                                    xdnd_leave,
                                    [ulong_to_clong(src_win), 0, 0, 0, 0],
                                );
                            }
                            outcome = NativeDragOutcome::Cancelled;
                            break;
                        }
                        // Safety fallback if a WM drops `ButtonRelease`: verify left button is still held.
                        let mut pmask: c_uint = 0;
                        let ok = (api.query_pointer)(
                            dpy,
                            root,
                            &mut qr_root,
                            &mut qr_child,
                            &mut rx,
                            &mut ry,
                            &mut wx,
                            &mut wy,
                            &mut pmask,
                        );
                        if ok != 0 && (pmask & BUTTON1_MASK) == 0 {
                            let _ = (api.ungrab_pointer)(dpy, CURRENT_TIME);
                            cleanup.pointer_grabbed = false;
                            if let Some((target_win, _)) = current_target {
                                if target_accepts {
                                    send_client_msg(
                                        api,
                                        dpy,
                                        target_win,
                                        xdnd_drop,
                                        [
                                            ulong_to_clong(src_win),
                                            0,
                                            ulong_to_clong(last_event_time),
                                            0,
                                            0,
                                        ],
                                    );
                                    drop_sent_at = Some(Instant::now());
                                    outcome = NativeDragOutcome::Dropped;
                                } else {
                                    send_client_msg(
                                        api,
                                        dpy,
                                        target_win,
                                        xdnd_leave,
                                        [ulong_to_clong(src_win), 0, 0, 0, 0],
                                    );
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                    continue;
                }

                let mut ev = std::mem::zeroed::<XEvent>();
                let _ = (api.next_event)(dpy, &mut ev);
                match ev.event_type {
                    MOTION_NOTIFY if drop_sent_at.is_none() => {
                        last_event_time = ev.motion.time;
                        update_target_and_position(
                            ev.motion.x_root,
                            ev.motion.y_root,
                            ev.motion.time,
                            &mut current_target,
                            &mut target_accepts,
                        );
                    }
                    BUTTON_PRESS if drop_sent_at.is_none() && ev.button.button == 3 => {
                        if let Some((target_win, _)) = current_target {
                            send_client_msg(
                                api,
                                dpy,
                                target_win,
                                xdnd_leave,
                                [ulong_to_clong(src_win), 0, 0, 0, 0],
                            );
                        }
                        outcome = NativeDragOutcome::Cancelled;
                        break;
                    }
                    BUTTON_RELEASE if drop_sent_at.is_none() && ev.button.button == 1 => {
                        let drop_ts = if ev.button.time != NONE {
                            ev.button.time
                        } else {
                            last_event_time
                        };
                        let _ = (api.ungrab_pointer)(dpy, CURRENT_TIME);
                        cleanup.pointer_grabbed = false;
                        if let Some((target_win, _)) = current_target {
                            if target_accepts {
                                send_client_msg(
                                    api,
                                    dpy,
                                    target_win,
                                    xdnd_drop,
                                    [ulong_to_clong(src_win), 0, ulong_to_clong(drop_ts), 0, 0],
                                );
                                drop_sent_at = Some(Instant::now());
                                outcome = NativeDragOutcome::Dropped;
                            } else {
                                send_client_msg(
                                    api,
                                    dpy,
                                    target_win,
                                    xdnd_leave,
                                    [ulong_to_clong(src_win), 0, 0, 0, 0],
                                );
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    CLIENT_MESSAGE => {
                        if ev.client.message_type == xdnd_status {
                            target_accepts = (ev.client.data.l[1] & 1) != 0;
                        } else if ev.client.message_type == xdnd_finished {
                            if (ev.client.data.l[1] & 1) != 0 || drop_sent_at.is_some() {
                                outcome = NativeDragOutcome::Dropped;
                            }
                            break;
                        }
                    }
                    SELECTION_REQUEST => {
                        handle_selection_request(ev.sel_req);
                    }
                    _ => {}
                }
            }

            tracing::debug!(is_files, ?outcome, "Linux X11 XDND drag finished");
            outcome
        }
    }
}

impl DragBackend for LinuxBackend {
    fn start_native_drag(data: &NativeDragData) -> NativeDragOutcome {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            imp::start_xdnd_drag(data)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            match data {
                NativeDragData::Text(text) if text.is_empty() => NativeDragOutcome::Cancelled,
                NativeDragData::Files(paths) if paths.iter().all(|p| p.as_os_str().is_empty()) => {
                    NativeDragOutcome::Cancelled
                }
                _ => NativeDragOutcome::Unsupported,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdnd_position_packing_clamps_negative_and_overflow_coordinates() {
        assert_eq!(pack_xdnd_position_xy(1920, 1080), (1920u32 << 16) | 1080);
        assert_eq!(pack_xdnd_position_xy(0, 0), 0);
        // Negative coordinates must clamp to 0 instead of wrapping into 0xFFFF and polluting bits.
        assert_eq!(pack_xdnd_position_xy(-120, -45), 0);
        assert_eq!(pack_xdnd_position_xy(-1, 512), 512);
        assert_eq!(pack_xdnd_position_xy(800, -5), 800u32 << 16);
        // Oversized coordinates clamp to 0xFFFF without overflowing into the neighbor half-word.
        assert_eq!(pack_xdnd_position_xy(70_000, 99_999), 0xFFFF_FFFF);
        assert_eq!(pack_xdnd_position_xy(0x1_0001, 42), (0xFFFF << 16) | 42);
    }

    #[test]
    fn xdnd_drop_finish_timeout_gives_slow_targets_2500ms_budget() {
        assert_eq!(XDND_DROP_FINISH_TIMEOUT, Duration::from_millis(2_500));
    }
}
