//! macOS heterogeneous multi-display geometry and cursor queries (`DisplayBackend`).
//!
//! Reads each `NSScreen`'s independent `backingScaleFactor`, `frame`, and `visibleFrame`,
//! stitching them through [`clipboardx_platform_shared::CocoaMultiDisplaySpace`] so mixed
//! Retina (2x) + external (1x) monitor setups map cleanly between Cocoa logical points and
//! global physical pixel coordinates without overlap or 2x/1x coordinate drift.

use std::ptr::null;

use clipboardx_platform_shared::{
    CocoaMultiDisplaySpace, CocoaScreenMetrics, DisplayBackend, ScreenPoint, ScreenRect,
    WindowBackend, cocoa_rect_to_top_left, sanitize_backing_scale, select_work_area_for_point,
    top_left_to_cocoa_origin,
};

use crate::MacOsBackend;
use crate::objc_bridge::{
    AutoreleasePool, CGDisplayBounds, CGEventCreate, CGEventGetLocation, CGMainDisplayID, CfGuard,
    CgPoint, CgRect, CgSize, cls, msg_f64_0, msg_ptr0, msg_ptr1_usize, msg_rect0, msg_usize0, sel,
};

pub(crate) fn cursor_location_pts() -> Option<CgPoint> {
    // SAFETY: `CGEventCreate(NULL)` creates an owned temporary event holding global cursor coords.
    let ev = unsafe { CGEventCreate(null()) };
    // SAFETY: `ev` is a newly created CoreFoundation object owned by this function.
    let guard = unsafe { CfGuard::from_owned(ev.cast()) }?;
    // SAFETY: `guard.as_ptr()` is a valid live `CGEventRef`.
    let loc = unsafe { CGEventGetLocation(guard.as_ptr()) };
    Some(loc)
}

fn primary_display_height_pts() -> f64 {
    // SAFETY: `CGMainDisplayID` and `CGDisplayBounds` are read-only CoreGraphics queries.
    let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
    if bounds.size.height > 1.0 {
        bounds.size.height
    } else {
        1080.0
    }
}

/// Captures a live snapshot of `(primary_height_pts, CocoaMultiDisplaySpace)` across all active
/// `NSScreen` displays, preserving each monitor's own `backingScaleFactor`.
pub(crate) fn snapshot_display_space() -> (f64, CocoaMultiDisplaySpace) {
    let _pool = AutoreleasePool::new();
    let mut primary_h = primary_display_height_pts();
    let mut raw_screens = Vec::new();

    // SAFETY: Enumerates `[NSScreen screens]` and reads `frame`, `visibleFrame`, and
    // `backingScaleFactor` for each screen within an active autorelease pool.
    unsafe {
        let screens = msg_ptr0(cls(c"NSScreen"), sel(c"screens"));
        let count = msg_usize0(screens, sel(c"count"));
        let obj_at = sel(c"objectAtIndex:");
        let frame_sel = sel(c"frame");
        let vis_sel = sel(c"visibleFrame");
        let scale_sel = sel(c"backingScaleFactor");

        if count > 0 {
            let first = msg_ptr1_usize(screens, obj_at, 0);
            if !first.is_null() {
                let first_frame = msg_rect0(first, frame_sel);
                if first_frame.size.height > 1.0 {
                    primary_h = first_frame.size.height;
                }
            }
        }

        for i in 0..count {
            let scr = msg_ptr1_usize(screens, obj_at, i);
            if scr.is_null() {
                continue;
            }
            let frame = msg_rect0(scr, frame_sel);
            if frame.size.width <= 1.0 || frame.size.height <= 1.0 {
                continue;
            }
            let vf = msg_rect0(scr, vis_sel);
            let visible = if vf.size.width > 1.0 && vf.size.height > 1.0 {
                vf
            } else {
                frame
            };
            let backing_scale = sanitize_backing_scale(msg_f64_0(scr, scale_sel));
            raw_screens.push(CocoaScreenMetrics::from_cocoa_frames(
                primary_h,
                (
                    frame.origin.x,
                    frame.origin.y,
                    frame.size.width,
                    frame.size.height,
                ),
                (
                    visible.origin.x,
                    visible.origin.y,
                    visible.size.width,
                    visible.size.height,
                ),
                backing_scale,
            ));
        }
    }

    (primary_h, CocoaMultiDisplaySpace::new(&raw_screens))
}

/// Converts a bottom-left Cocoa `NSRect` into stitched physical pixels using the hosting
/// display's independent `backingScaleFactor`.
pub(crate) fn cocoa_frame_to_phys_rect(frame: CgRect) -> ScreenRect {
    let (primary_h, space) = snapshot_display_space();
    let rect_pts = cocoa_rect_to_top_left(
        primary_h,
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    );
    space.rect_pts_to_phys(rect_pts).unwrap_or(rect_pts)
}

/// Converts a global top-left logical point rectangle (such as `AXBoundsForRange` caret rects)
/// into stitched physical pixels using the display hosting the rectangle's center.
pub(crate) fn top_left_pts_rect_to_phys(x: f64, y: f64, width: f64, height: f64) -> ScreenRect {
    let (_, space) = snapshot_display_space();
    let clamped_w = width.max(1.0);
    let clamped_h = height.max(1.0);
    let center_x = x + clamped_w * 0.5;
    let center_y = y + clamped_h * 0.5;
    let scale = space.scale_for_point_pts(center_x, center_y);
    let (l, t) = space
        .point_pts_to_phys(x, y)
        .unwrap_or((x.round() as i32, y.round() as i32));
    let phys_w = (clamped_w * scale).round().max(1.0) as i32;
    let phys_h = (clamped_h * scale).round().max(1.0) as i32;
    (l, t, l + phys_w, t + phys_h)
}

/// Converts a stitched physical pixel window rectangle back into a bottom-left Cocoa `NSRect`
/// using the target display's independent `backingScaleFactor`.
pub(crate) fn phys_rect_to_cocoa_frame(
    phys_x: i32,
    phys_y: i32,
    phys_w: i32,
    phys_h: i32,
) -> CgRect {
    let (primary_h, space) = snapshot_display_space();
    let safe_w = phys_w.max(24);
    let safe_h = phys_h.max(24);
    if let Some((cx, cy, cw, ch)) =
        space.rect_phys_to_cocoa_frame(primary_h, phys_x, phys_y, safe_w, safe_h)
    {
        return CgRect {
            origin: CgPoint { x: cx, y: cy },
            size: CgSize {
                width: cw.max(24.0),
                height: ch.max(24.0),
            },
        };
    }

    let (cx, cy) = top_left_to_cocoa_origin(primary_h, phys_x, phys_y, safe_h);
    CgRect {
        origin: CgPoint { x: cx, y: cy },
        size: CgSize {
            width: f64::from(safe_w),
            height: f64::from(safe_h),
        },
    }
}

impl DisplayBackend for MacOsBackend {
    fn cursor_screen_pos() -> Option<ScreenPoint> {
        let loc = cursor_location_pts()?;
        let (_, space) = snapshot_display_space();
        Some(
            space
                .point_pts_to_phys(loc.x, loc.y)
                .unwrap_or((loc.x.round() as i32, loc.y.round() as i32)),
        )
    }

    fn cursor_screen_y() -> Option<i32> {
        Self::cursor_screen_pos().map(|(_, y)| y)
    }

    fn own_window_monitor_work_area() -> Option<ScreenRect> {
        let (l, t, r, b) = Self::own_window_visual_rect()?;
        Self::monitor_work_area_at(l + (r - l) / 2, t + (b - t) / 2)
    }

    fn cursor_monitor_work_area() -> Option<ScreenRect> {
        let (cx, cy) = Self::cursor_screen_pos()?;
        Self::monitor_work_area_at(cx, cy)
    }

    fn monitor_work_area_at(phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        let (_, space) = snapshot_display_space();
        space.work_area_at_phys(phys_x, phys_y).or_else(|| {
            let areas = space.all_work_areas_phys();
            select_work_area_for_point(&areas, phys_x, phys_y)
        })
    }

    fn all_monitor_work_areas() -> Vec<ScreenRect> {
        snapshot_display_space().1.all_work_areas_phys()
    }
}
