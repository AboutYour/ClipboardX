//! macOS AppKit `NSDraggingSession` native drag-out export (`DragBackend`).
//!
//! Registers an immortal process-lifetime `ClipboardXDragSource` Objective-C class implementing
//! `NSDraggingSource`, synthesizes `NSLeftMouseDragged` events when async executors drain
//! `[NSApp currentEvent]`, attaches Finder file icons for file/image payloads, and tracks the
//! asynchronous drag lifecycle via [`clipboardx_platform_shared::ActiveNativeDragGuard`].

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use clipboardx_platform_shared::{
    ActiveNativeDragGuard, DragBackend, InputBackend, NativeDragData, NativeDragOutcome,
    is_http_url, mark_native_drag_finished,
};

use crate::MacOsBackend;
use crate::objc_bridge::{
    AutoreleasePool, CgPoint, CgRect, CgSize, class_addMethod, cls, msg_bool0, msg_bool2_ptr,
    msg_convert_point, msg_f64_0, msg_isize0, msg_make_mouse_event, msg_point0, msg_ptr0,
    msg_ptr1_ptr, msg_ptr1_usize, msg_ptr3_ptr, msg_set_dragging_frame, msg_usize0,
    nsstring_from_str, objc_allocateClassPair, objc_registerClassPair, sel, shared_application,
    shared_workspace,
};

const NS_EVENT_TYPE_LEFT_MOUSE_DOWN: usize = 1;
const NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED: usize = 6;
const NS_DRAG_OPERATION_COPY: usize = 1;
const NS_DRAG_OPERATION_GENERIC: usize = 4;

static MACOS_DRAG_IS_FILES: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn dragging_source_operation_mask(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _session: *mut c_void,
    _context: isize,
) -> usize {
    if MACOS_DRAG_IS_FILES.load(Ordering::Acquire) {
        // Strictly advertise Copy for files/images so Finder never moves or deletes originals.
        NS_DRAG_OPERATION_COPY
    } else {
        NS_DRAG_OPERATION_COPY | NS_DRAG_OPERATION_GENERIC
    }
}

unsafe extern "C" fn dragging_session_ended(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _session: *mut c_void,
    _screen_point: CgPoint,
    _operation: usize,
) {
    mark_native_drag_finished();
}

/// Returns a process-lifetime retained singleton `ClipboardXDragSource` instance so AppKit's
/// non-retaining `NSDraggingSource` reference stays valid across the entire async drag session.
fn drag_source_singleton() -> *mut c_void {
    static SINGLETON_ADDR: OnceLock<usize> = OnceLock::new();
    let addr = *SINGLETON_ADDR.get_or_init(|| {
        // SAFETY: Dynamically registers an `NSObject` subclass implementing `NSDraggingSource`
        // and allocates one immortal instance intentionally retained for process lifetime.
        unsafe {
            let mut src_cls = cls(c"ClipboardXDragSource");
            if src_cls.is_null() {
                let nsobject = cls(c"NSObject");
                if nsobject.is_null() {
                    return 0;
                }
                let pair = objc_allocateClassPair(nsobject, c"ClipboardXDragSource".as_ptr(), 0);
                if pair.is_null() {
                    return 0;
                }
                let _ = class_addMethod(
                    pair,
                    sel(c"draggingSession:sourceOperationMaskForDraggingContext:"),
                    dragging_source_operation_mask as *const c_void,
                    c"Q@:@q".as_ptr(),
                );
                let _ = class_addMethod(
                    pair,
                    sel(c"draggingSession:endedAtPoint:operation:"),
                    dragging_session_ended as *const c_void,
                    c"v@:@{CGPoint=dd}Q".as_ptr(),
                );
                objc_registerClassPair(pair);
                src_cls = pair;
            }
            let inst = msg_ptr0(msg_ptr0(src_cls, sel(c"alloc")), sel(c"init"));
            inst as usize
        }
    });
    addr as *mut c_void
}

unsafe fn synthesize_left_drag_event(window: *mut c_void, win_pt: CgPoint) -> *mut c_void {
    // SAFETY: Builds an autoreleased `NSEvent` of type `NSLeftMouseDragged` anchored at `win_pt`
    // when `[NSApp currentEvent]` has already drained on an async executor tick.
    unsafe {
        let nsevent_cls = cls(c"NSEvent");
        if nsevent_cls.is_null() {
            return null_mut();
        }
        let win_num = msg_isize0(window, sel(c"windowNumber"));
        let proc_info = msg_ptr0(cls(c"NSProcessInfo"), sel(c"processInfo"));
        let timestamp = if proc_info.is_null() {
            0.0
        } else {
            msg_f64_0(proc_info, sel(c"systemUptime"))
        };
        msg_make_mouse_event(
            nsevent_cls,
            NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED,
            win_pt,
            timestamp,
            win_num,
        )
    }
}

unsafe fn resolve_drag_window(app: *mut c_void) -> *mut c_void {
    // SAFETY: Picks `keyWindow`, falling back to `mainWindow` or first visible window.
    unsafe {
        let key = msg_ptr0(app, sel(c"keyWindow"));
        if !key.is_null() {
            return key;
        }
        let main = msg_ptr0(app, sel(c"mainWindow"));
        if !main.is_null() {
            return main;
        }
        let windows = msg_ptr0(app, sel(c"windows"));
        let count = msg_usize0(windows, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let is_vis = sel(c"isVisible");
        for i in 0..count {
            let win = msg_ptr1_usize(windows, obj_at, i);
            if !win.is_null() && msg_bool0(win, is_vis) {
                return win;
            }
        }
        null_mut()
    }
}

impl DragBackend for MacOsBackend {
    fn start_native_drag(data: &NativeDragData) -> NativeDragOutcome {
        match data {
            NativeDragData::Text(text) if text.is_empty() => return NativeDragOutcome::Cancelled,
            NativeDragData::Files(paths) if paths.iter().all(|p| p.as_os_str().is_empty()) => {
                return NativeDragOutcome::Cancelled;
            }
            _ => {}
        }

        // Verify the physical left button is still held before starting an AppKit dragging session.
        if !Self::is_left_mouse_button_down() {
            return NativeDragOutcome::Cancelled;
        }

        let _pool = AutoreleasePool::new();
        // SAFETY: Runs AppKit dragging APIs on the UI thread using validated ObjC classes/selectors.
        unsafe {
            let app = shared_application();
            if app.is_null() {
                return NativeDragOutcome::Unsupported;
            }
            let window = resolve_drag_window(app);
            if window.is_null() {
                return NativeDragOutcome::Unsupported;
            }
            let content_view = msg_ptr0(window, sel(c"contentView"));
            if content_view.is_null() {
                return NativeDragOutcome::Unsupported;
            }

            let win_mouse_pt = msg_point0(window, sel(c"mouseLocationOutsideOfEventStream"));
            let mut event = msg_ptr0(app, sel(c"currentEvent"));
            let ev_type = if event.is_null() {
                0
            } else {
                msg_usize0(event, sel(c"type"))
            };
            if event.is_null()
                || (ev_type != NS_EVENT_TYPE_LEFT_MOUSE_DOWN
                    && ev_type != NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED)
            {
                event = synthesize_left_drag_event(window, win_mouse_pt);
            }
            if event.is_null() {
                return NativeDragOutcome::Cancelled;
            }

            let view_pt = msg_convert_point(
                content_view,
                sel(c"convertPoint:fromView:"),
                win_mouse_pt,
                null_mut(),
            );
            let drag_frame = CgRect {
                origin: CgPoint {
                    x: (view_pt.x - 16.0).max(0.0),
                    y: (view_pt.y - 16.0).max(0.0),
                },
                size: CgSize {
                    width: 32.0,
                    height: 32.0,
                },
            };

            let items = msg_ptr0(cls(c"NSMutableArray"), sel(c"array"));
            if items.is_null() {
                return NativeDragOutcome::Unsupported;
            }

            let pb_item_cls = cls(c"NSPasteboardItem");
            let drag_item_cls = cls(c"NSDraggingItem");
            let url_cls = cls(c"NSURL");
            let ws = shared_workspace();
            let alloc_sel = sel(c"alloc");
            let init_sel = sel(c"init");
            let autorelease_sel = sel(c"autorelease");
            let set_str_sel = sel(c"setString:forType:");
            let init_writer_sel = sel(c"initWithPasteboardWriter:");
            let set_frame_sel = sel(c"setDraggingFrame:contents:");
            let add_obj_sel = sel(c"addObject:");
            let icon_for_file_sel = sel(c"iconForFile:");

            match data {
                NativeDragData::Text(text) => {
                    MACOS_DRAG_IS_FILES.store(false, Ordering::Release);
                    let pb_item = msg_ptr0(
                        msg_ptr0(msg_ptr0(pb_item_cls, alloc_sel), init_sel),
                        autorelease_sel,
                    );
                    let ns_text = nsstring_from_str(text);
                    let uti_text = nsstring_from_str("public.utf8-plain-text");
                    let _ = msg_bool2_ptr(pb_item, set_str_sel, ns_text, uti_text);
                    let trimmed = text.trim();
                    if is_http_url(trimmed) {
                        let ns_url_str = nsstring_from_str(trimmed);
                        let uti_url = nsstring_from_str("public.url");
                        let _ = msg_bool2_ptr(pb_item, set_str_sel, ns_url_str, uti_url);
                    }
                    let drag_item = msg_ptr0(
                        msg_ptr1_ptr(msg_ptr0(drag_item_cls, alloc_sel), init_writer_sel, pb_item),
                        autorelease_sel,
                    );
                    msg_set_dragging_frame(drag_item, set_frame_sel, drag_frame, null_mut());
                    let _ = msg_ptr1_ptr(items, add_obj_sel, drag_item);
                }
                NativeDragData::Files(paths) => {
                    MACOS_DRAG_IS_FILES.store(true, Ordering::Release);
                    let file_url_sel = sel(c"fileURLWithPath:");
                    for path in paths {
                        let raw = path.as_os_str().to_string_lossy();
                        if raw.is_empty() {
                            continue;
                        }
                        let ns_path = nsstring_from_str(&raw);
                        let ns_url = msg_ptr1_ptr(url_cls, file_url_sel, ns_path);
                        if ns_url.is_null() {
                            continue;
                        }
                        let icon = msg_ptr1_ptr(ws, icon_for_file_sel, ns_path);
                        let drag_item = msg_ptr0(
                            msg_ptr1_ptr(
                                msg_ptr0(drag_item_cls, alloc_sel),
                                init_writer_sel,
                                ns_url,
                            ),
                            autorelease_sel,
                        );
                        msg_set_dragging_frame(drag_item, set_frame_sel, drag_frame, icon);
                        let _ = msg_ptr1_ptr(items, add_obj_sel, drag_item);
                    }
                }
            }

            let item_count = msg_usize0(items, sel(c"count"));
            if item_count == 0 {
                return NativeDragOutcome::Cancelled;
            }
            let source = drag_source_singleton();
            if source.is_null() {
                return NativeDragOutcome::Unsupported;
            }

            let drag_guard = ActiveNativeDragGuard::enter();
            let session = msg_ptr3_ptr(
                content_view,
                sel(c"beginDraggingSessionWithItems:event:source:"),
                items,
                event,
                source,
            );
            if session.is_null() {
                tracing::debug!(item_count, "macOS AppKit drag session failed to start");
                // Dropping `drag_guard` immediately clears the active drag flag.
                drop(drag_guard);
                NativeDragOutcome::Cancelled
            } else {
                // Ownership of clearing the active drag flag transfers to the async
                // `draggingSession:endedAtPoint:operation:` callback (with 30s stale timeout).
                std::mem::forget(drag_guard);
                tracing::debug!(item_count, "macOS AppKit drag session started");
                NativeDragOutcome::Dropped
            }
        }
    }
}
