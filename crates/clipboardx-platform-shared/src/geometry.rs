//! Pure-Rust display geometry, rounded-box hit testing, multi-monitor work-area clamping,
//! hover/tray popup placement, DPI conversion, and heterogeneous per-screen Cocoa coordinate math.

use std::collections::VecDeque;

use crate::types::{HoverPopupPlacement, ScreenPoint, ScreenRect};

/// Standard 100% reference DPI (96 DPI on Windows/X11).
pub const BASE_DPI: u32 = 96;

/// Converts a physical pixel length at `dpi` into fixed-point logical pixels (`× 100`).
/// Falls back cleanly to [`BASE_DPI`] when `dpi == 0`.
pub const fn phys_to_logical_x100(phys: i32, dpi: u32) -> i32 {
    let safe_dpi = if dpi == 0 {
        BASE_DPI as i64
    } else {
        dpi as i64
    };
    let non_neg = if phys < 0 { 0i64 } else { phys as i64 };
    let numer = non_neg * (BASE_DPI as i64) * 100 + safe_dpi / 2;
    (numer / safe_dpi) as i32
}

/// Converts a fixed-point logical length (`× 100`) back into physical pixels at `dpi`.
/// Falls back cleanly to [`BASE_DPI`] when `dpi == 0`.
pub const fn logical_x100_to_phys(logical_x100: i32, dpi: u32) -> i32 {
    let safe_dpi = if dpi == 0 {
        BASE_DPI as i64
    } else {
        dpi as i64
    };
    let denom = (BASE_DPI as i64) * 100;
    let non_neg = if logical_x100 < 0 {
        0i64
    } else {
        logical_x100 as i64
    };
    let numer = non_neg * safe_dpi + denom / 2;
    (numer / denom) as i32
}

/// Returns `true` when `(px, py)` falls inside the half-open screen rectangle `(l, t, r, b)`.
pub const fn point_in_rect(rect: ScreenRect, px: i32, py: i32) -> bool {
    px >= rect.0 && px < rect.2 && py >= rect.1 && py < rect.3
}

/// Returns `true` when `window` covers the entire `display` bounds within `tolerance` pixels
/// (used by macOS/Linux fullscreen app detection to hide transient overlays cleanly).
pub const fn rect_covers_display(window: ScreenRect, display: ScreenRect, tolerance: i32) -> bool {
    let dw = display.2.saturating_sub(display.0);
    let dh = display.3.saturating_sub(display.1);
    let ww = window.2.saturating_sub(window.0);
    let wh = window.3.saturating_sub(window.1);
    if dw <= 0 || dh <= 0 || ww <= 0 || wh <= 0 {
        return false;
    }
    let tol = if tolerance < 0 { 0 } else { tolerance };
    window.0 <= display.0.saturating_add(tol)
        && window.1 <= display.1.saturating_add(tol)
        && window.2 >= display.2.saturating_sub(tol)
        && window.3 >= display.3.saturating_sub(tol)
}

/// Axis-aligned screen box with uniform corner radius for hit-testing custom transparent windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundedBox {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub radius: i32,
}

impl RoundedBox {
    /// Constructs a [`RoundedBox`] from a [`ScreenRect`] and corner radius.
    pub const fn from_rect(rect: ScreenRect, radius: i32) -> Self {
        Self {
            left: rect.0,
            top: rect.1,
            right: rect.2,
            bottom: rect.3,
            radius,
        }
    }

    /// Tests whether `(screen_x, screen_y)` lies inside the rounded box (excluding exterior corner arcs).
    /// Returns `degenerate_result` when the box has non-positive width or height.
    pub const fn contains_point(
        self,
        screen_x: i32,
        screen_y: i32,
        degenerate_result: bool,
    ) -> bool {
        if self.right <= self.left || self.bottom <= self.top {
            return degenerate_result;
        }
        if screen_x < self.left
            || screen_x >= self.right
            || screen_y < self.top
            || screen_y >= self.bottom
        {
            return false;
        }
        let w = self.right - self.left;
        let h = self.bottom - self.top;
        let max_r = if w / 2 < h / 2 { w / 2 } else { h / 2 };
        let r = if self.radius <= 0 {
            0
        } else if self.radius > max_r {
            max_r
        } else {
            self.radius
        };
        if r <= 0 {
            return true;
        }
        let lx = screen_x - self.left;
        let ly = screen_y - self.top;
        let dx = if lx < r {
            r - lx
        } else if lx >= w - r {
            lx - (w - r) + 1
        } else {
            0
        };
        let dy = if ly < r {
            r - ly
        } else if ly >= h - r {
            ly - (h - r) + 1
        } else {
            0
        };
        if dx == 0 || dy == 0 {
            return true;
        }
        let dx64 = dx as i64;
        let dy64 = dy as i64;
        let r64 = r as i64;
        (dx64 * dx64 + dy64 * dy64) <= (r64 * r64)
    }
}

/// Picks the monitor work area containing `(px, py)`, or the nearest monitor by clamped Manhattan distance.
pub fn select_work_area_for_point(areas: &[ScreenRect], px: i32, py: i32) -> Option<ScreenRect> {
    if let Some(&hit) = areas.iter().find(|&&r| point_in_rect(r, px, py)) {
        return Some(hit);
    }
    areas.iter().copied().min_by_key(|&(l, t, r, b)| {
        let cx = px.clamp(l, r.max(l));
        let cy = py.clamp(t, b.max(t));
        i64::from((px - cx).abs()) + i64::from((py - cy).abs())
    })
}

/// Clamps a desired `(visual_w, visual_h)` visual origin strictly within `work_area` with `edge_margin`.
pub fn clamp_origin_in_work_area(
    work_area: ScreenRect,
    visual_w: i32,
    visual_h: i32,
    preferred: ScreenPoint,
    edge_margin: i32,
) -> ScreenPoint {
    let (wl, wt, wr, wb) = work_area;
    let margin = edge_margin.max(0);
    let min_x = wl + margin;
    let max_x = (wr - visual_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - visual_h - margin).max(min_y);
    (
        preferred.0.clamp(min_x, max_x),
        preferred.1.clamp(min_y, max_y),
    )
}

/// Intersects an individual monitor rectangle with a global work area (e.g. X11 `_NET_WORKAREA`)
/// so primary-monitor docks/panels are excluded while secondary monitors retain their usable bounds.
pub fn intersect_monitor_with_workarea(monitor: ScreenRect, workarea: ScreenRect) -> ScreenRect {
    let l = monitor.0.max(workarea.0);
    let t = monitor.1.max(workarea.1);
    let r = monitor.2.min(workarea.2);
    let b = monitor.3.min(workarea.3);
    if r > l && b > t {
        (l, t, r, b)
    } else {
        monitor
    }
}

/// Computes hover-preview popup outer visual origin `(x, y)`, `on_left` orientation, and
/// interactive card screen rectangle `(l, t, r, b)` relative to the main panel and monitor bounds.
pub fn compute_hover_popup_layout(
    main_rect: ScreenRect,
    work_area: ScreenRect,
    placement: HoverPopupPlacement,
) -> (ScreenPoint, bool, ScreenRect) {
    let (ml, mt, mr, mb) = main_rect;
    let (wl, wt, wr, wb) = work_area;
    let gap = placement.gap_phys.max(0);
    let card_w = placement
        .phys_card_w
        .clamp(24, placement.phys_canvas_w.max(24));
    let card_h = placement
        .phys_card_h
        .clamp(24, placement.phys_canvas_h.max(24));
    let canvas_w = placement.phys_canvas_w.max(card_w);
    let canvas_h = placement.phys_canvas_h.max(card_h);

    let space_left = ml - wl - gap;
    let space_right = wr - mr - gap;
    let on_left = if space_left >= card_w {
        true
    } else if space_right >= card_w {
        false
    } else {
        space_left >= space_right
    };

    let card_l = if on_left {
        (ml - gap - card_w).max(wl + 4)
    } else {
        (mr + gap).min((wr - card_w - 4).max(wl + 4))
    };
    let anchor_y = placement.phys_row_center_y.clamp(mt, mb.max(mt));
    let min_card_t = wt + 4;
    let max_card_t = (wb - card_h - 4).max(min_card_t);
    let card_t = (anchor_y - card_h / 2).clamp(min_card_t, max_card_t);

    let canvas_x = if on_left {
        card_l + card_w - canvas_w
    } else {
        card_l
    };
    let canvas_y = card_t - (canvas_h - card_h) / 2;

    (
        (canvas_x, canvas_y),
        on_left,
        (card_l, card_t, card_l + card_w, card_t + card_h),
    )
}

/// Computes transient popup (tray menu) top-left visual origin beside `(anchor_x, anchor_y)`.
pub fn compute_transient_popup_origin(
    anchor_x: i32,
    anchor_y: i32,
    visual_w: i32,
    visual_h: i32,
    work_area: ScreenRect,
    margin: i32,
) -> ScreenPoint {
    let (wl, wt, wr, wb) = work_area;
    let margin = margin.max(4);
    let min_x = wl + margin;
    let max_x = (wr - visual_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - visual_h - margin).max(min_y);
    let x = (anchor_x - visual_w / 2).clamp(min_x, max_x);
    let y = if anchor_y - visual_h - margin >= min_y {
        anchor_y - visual_h - margin
    } else {
        (anchor_y + margin).clamp(min_y, max_y)
    };
    (x, y)
}

/// Converts a Cocoa bottom-left-origin rect `(x, y, w, h)` into global top-left logical coordinates
/// `(left, top, right, bottom)` using the primary screen's height `primary_h`.
pub fn cocoa_rect_to_top_left(
    primary_h: f64,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
) -> ScreenRect {
    let left = origin_x.round() as i32;
    let top = (primary_h - (origin_y + height)).round() as i32;
    let right = (origin_x + width).round() as i32;
    let bottom = (primary_h - origin_y).round() as i32;
    (left, top, right, bottom)
}

/// Converts a top-left logical origin `(x, y)` and `height` back into Cocoa bottom-left `(x, y)`.
pub fn top_left_to_cocoa_origin(primary_h: f64, x: i32, y: i32, height: i32) -> (f64, f64) {
    (f64::from(x), primary_h - f64::from(y + height))
}

/// Sanitizes a per-display macOS `backingScaleFactor`, clamping invalid/extreme values to `1.0`.
pub fn sanitize_backing_scale(raw_scale: f64) -> f64 {
    if raw_scale.is_finite() && (0.5..=8.0).contains(&raw_scale) {
        raw_scale
    } else {
        1.0
    }
}

/// Per-display Cocoa logical point metrics paired with that display's own `backingScaleFactor`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CocoaScreenMetrics {
    /// Full display bounds in top-left global Cocoa logical points `(left, top, right, bottom)`.
    pub frame_pts: ScreenRect,
    /// Visible work area (excluding menu bar / Dock) in top-left global Cocoa logical points.
    pub visible_frame_pts: ScreenRect,
    /// Display-specific `NSScreen.backingScaleFactor` (e.g. `2.0` on Retina, `1.0` on 1x external).
    pub backing_scale: f64,
}

impl CocoaScreenMetrics {
    /// Constructs [`CocoaScreenMetrics`] directly from raw bottom-left Cocoa `frame` and
    /// `visibleFrame` tuples `(x, y, w, h)` plus `primary_h` and `backing_scale`.
    pub fn from_cocoa_frames(
        primary_h: f64,
        frame: (f64, f64, f64, f64),
        visible_frame: (f64, f64, f64, f64),
        backing_scale: f64,
    ) -> Self {
        Self {
            frame_pts: cocoa_rect_to_top_left(primary_h, frame.0, frame.1, frame.2, frame.3),
            visible_frame_pts: cocoa_rect_to_top_left(
                primary_h,
                visible_frame.0,
                visible_frame.1,
                visible_frame.2,
                visible_frame.3,
            ),
            backing_scale: sanitize_backing_scale(backing_scale),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MappedCocoaScreen {
    frame_pts: ScreenRect,
    scale: f64,
    frame_phys: ScreenRect,
    visible_frame_phys: ScreenRect,
}

impl MappedCocoaScreen {
    fn map_point_pts_to_phys(&self, pt_x: f64, pt_y: f64) -> ScreenPoint {
        let px =
            self.frame_phys.0 + ((pt_x - f64::from(self.frame_pts.0)) * self.scale).round() as i32;
        let py =
            self.frame_phys.1 + ((pt_y - f64::from(self.frame_pts.1)) * self.scale).round() as i32;
        (px, py)
    }

    fn map_point_phys_to_pts(&self, phys_x: i32, phys_y: i32) -> (f64, f64) {
        let pt_x = f64::from(self.frame_pts.0) + f64::from(phys_x - self.frame_phys.0) / self.scale;
        let pt_y = f64::from(self.frame_pts.1) + f64::from(phys_y - self.frame_phys.1) / self.scale;
        (pt_x, pt_y)
    }
}

fn intervals_overlap_or_touch(a0: i32, a1: i32, b0: i32, b1: i32) -> bool {
    a0 <= b1 && b0 <= a1
}

fn rect_distance_sq_i64(a: ScreenRect, b: ScreenRect) -> i64 {
    let dx = if a.2 < b.0 {
        i64::from(b.0 - a.2)
    } else if b.2 < a.0 {
        i64::from(a.0 - b.2)
    } else {
        0
    };
    let dy = if a.3 < b.1 {
        i64::from(b.1 - a.3)
    } else if b.3 < a.1 {
        i64::from(a.1 - b.3)
    } else {
        0
    };
    dx * dx + dy * dy
}

fn place_screen_with_origin(
    src: &CocoaScreenMetrics,
    scale: f64,
    phys_origin_x: i32,
    phys_origin_y: i32,
) -> MappedCocoaScreen {
    let w_pts = (src.frame_pts.2 - src.frame_pts.0).max(1);
    let h_pts = (src.frame_pts.3 - src.frame_pts.1).max(1);
    let phys_w = (f64::from(w_pts) * scale).round().max(1.0) as i32;
    let phys_h = (f64::from(h_pts) * scale).round().max(1.0) as i32;

    let vl = phys_origin_x
        + (f64::from(src.visible_frame_pts.0 - src.frame_pts.0) * scale).round() as i32;
    let vt = phys_origin_y
        + (f64::from(src.visible_frame_pts.1 - src.frame_pts.1) * scale).round() as i32;
    let vr = phys_origin_x
        + (f64::from(src.visible_frame_pts.2 - src.frame_pts.0) * scale).round() as i32;
    let vb = phys_origin_y
        + (f64::from(src.visible_frame_pts.3 - src.frame_pts.1) * scale).round() as i32;

    MappedCocoaScreen {
        frame_pts: src.frame_pts,
        scale,
        frame_phys: (
            phys_origin_x,
            phys_origin_y,
            phys_origin_x + phys_w,
            phys_origin_y + phys_h,
        ),
        visible_frame_phys: (vl, vt, vr.max(vl + 1), vb.max(vt + 1)),
    }
}

/// Heterogeneous multi-display coordinate space for macOS where every `NSScreen` preserves its own
/// `backingScaleFactor` while stitching displays seamlessly without overlap or 2x/1x drift.
#[derive(Debug, Clone, Default)]
pub struct CocoaMultiDisplaySpace {
    screens: Vec<MappedCocoaScreen>,
}

impl CocoaMultiDisplaySpace {
    /// Builds a stitched heterogeneous display space from per-screen logical metrics and scale factors.
    pub fn new(raw_screens: &[CocoaScreenMetrics]) -> Self {
        if raw_screens.is_empty() {
            return Self {
                screens: Vec::new(),
            };
        }

        let primary_idx = raw_screens
            .iter()
            .position(|s| point_in_rect(s.frame_pts, 0, 0))
            .unwrap_or(0);

        let mut placed: Vec<Option<MappedCocoaScreen>> = vec![None; raw_screens.len()];
        let primary = &raw_screens[primary_idx];
        let primary_scale = sanitize_backing_scale(primary.backing_scale);
        let primary_origin_x = (f64::from(primary.frame_pts.0) * primary_scale).round() as i32;
        let primary_origin_y = (f64::from(primary.frame_pts.1) * primary_scale).round() as i32;
        placed[primary_idx] = Some(place_screen_with_origin(
            primary,
            primary_scale,
            primary_origin_x,
            primary_origin_y,
        ));

        let mut queue = VecDeque::new();
        queue.push_back(primary_idx);

        // First stitch all edge-adjacent screens by BFS from the primary display.
        while let Some(anchor_idx) = queue.pop_front() {
            let Some(anchor) = placed[anchor_idx] else {
                continue;
            };
            for (idx, candidate) in raw_screens.iter().enumerate() {
                if placed[idx].is_some() {
                    continue;
                }
                let scale = sanitize_backing_scale(candidate.backing_scale);
                let cand_w_phys =
                    (f64::from((candidate.frame_pts.2 - candidate.frame_pts.0).max(1)) * scale)
                        .round()
                        .max(1.0) as i32;
                let cand_h_phys =
                    (f64::from((candidate.frame_pts.3 - candidate.frame_pts.1).max(1)) * scale)
                        .round()
                        .max(1.0) as i32;

                let origin = if candidate.frame_pts.0.abs_diff(anchor.frame_pts.2) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.1,
                        candidate.frame_pts.3,
                        anchor.frame_pts.1,
                        anchor.frame_pts.3,
                    ) {
                    // Attached to the right edge of `anchor`.
                    let py = anchor.frame_phys.1
                        + (f64::from(candidate.frame_pts.1 - anchor.frame_pts.1) * anchor.scale)
                            .round() as i32;
                    Some((anchor.frame_phys.2, py))
                } else if candidate.frame_pts.2.abs_diff(anchor.frame_pts.0) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.1,
                        candidate.frame_pts.3,
                        anchor.frame_pts.1,
                        anchor.frame_pts.3,
                    )
                {
                    // Attached to the left edge of `anchor`.
                    let py = anchor.frame_phys.1
                        + (f64::from(candidate.frame_pts.1 - anchor.frame_pts.1) * anchor.scale)
                            .round() as i32;
                    Some((anchor.frame_phys.0 - cand_w_phys, py))
                } else if candidate.frame_pts.1.abs_diff(anchor.frame_pts.3) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.0,
                        candidate.frame_pts.2,
                        anchor.frame_pts.0,
                        anchor.frame_pts.2,
                    )
                {
                    // Attached below `anchor`.
                    let px = anchor.frame_phys.0
                        + (f64::from(candidate.frame_pts.0 - anchor.frame_pts.0) * anchor.scale)
                            .round() as i32;
                    Some((px, anchor.frame_phys.3))
                } else if candidate.frame_pts.3.abs_diff(anchor.frame_pts.1) <= 1
                    && intervals_overlap_or_touch(
                        candidate.frame_pts.0,
                        candidate.frame_pts.2,
                        anchor.frame_pts.0,
                        anchor.frame_pts.2,
                    )
                {
                    // Attached above `anchor`.
                    let px = anchor.frame_phys.0
                        + (f64::from(candidate.frame_pts.0 - anchor.frame_pts.0) * anchor.scale)
                            .round() as i32;
                    Some((px, anchor.frame_phys.1 - cand_h_phys))
                } else {
                    None
                };

                if let Some((ox, oy)) = origin {
                    placed[idx] = Some(place_screen_with_origin(candidate, scale, ox, oy));
                    queue.push_back(idx);
                }
            }
        }

        // Anchor any disconnected / corner-only screens relative to the nearest placed display.
        for (idx, candidate) in raw_screens.iter().enumerate() {
            if placed[idx].is_some() {
                continue;
            }
            let scale = sanitize_backing_scale(candidate.backing_scale);
            let nearest = placed
                .iter()
                .flatten()
                .min_by_key(|anchor| rect_distance_sq_i64(candidate.frame_pts, anchor.frame_pts))
                .copied();
            let (ox, oy) = if let Some(anchor) = nearest {
                let px = anchor.frame_phys.0
                    + (f64::from(candidate.frame_pts.0 - anchor.frame_pts.0) * anchor.scale).round()
                        as i32;
                let py = anchor.frame_phys.1
                    + (f64::from(candidate.frame_pts.1 - anchor.frame_pts.1) * anchor.scale).round()
                        as i32;
                (px, py)
            } else {
                (
                    (f64::from(candidate.frame_pts.0) * scale).round() as i32,
                    (f64::from(candidate.frame_pts.1) * scale).round() as i32,
                )
            };
            placed[idx] = Some(place_screen_with_origin(candidate, scale, ox, oy));
        }

        Self {
            screens: placed.into_iter().flatten().collect(),
        }
    }

    /// Returns `true` if no displays were registered.
    pub fn is_empty(&self) -> bool {
        self.screens.is_empty()
    }

    /// Returns the per-display physical work areas for all monitors.
    pub fn all_work_areas_phys(&self) -> Vec<ScreenRect> {
        self.screens.iter().map(|s| s.visible_frame_phys).collect()
    }

    /// Returns the per-display physical full frames for all monitors.
    pub fn all_frames_phys(&self) -> Vec<ScreenRect> {
        self.screens.iter().map(|s| s.frame_phys).collect()
    }

    /// Returns the per-display top-left logical point full frames for all monitors.
    pub fn all_frames_pts(&self) -> Vec<ScreenRect> {
        self.screens.iter().map(|s| s.frame_pts).collect()
    }

    fn screen_for_point_pts(&self, pt_x: f64, pt_y: f64) -> Option<&MappedCocoaScreen> {
        let rx = pt_x.round() as i32;
        let ry = pt_y.round() as i32;
        if let Some(hit) = self
            .screens
            .iter()
            .find(|s| point_in_rect(s.frame_pts, rx, ry))
        {
            return Some(hit);
        }
        self.screens.iter().min_by_key(|s| {
            let (l, t, r, b) = s.frame_pts;
            let cx = rx.clamp(l, r.max(l));
            let cy = ry.clamp(t, b.max(t));
            i64::from((rx - cx).abs()) + i64::from((ry - cy).abs())
        })
    }

    fn screen_for_point_phys(&self, phys_x: i32, phys_y: i32) -> Option<&MappedCocoaScreen> {
        if let Some(hit) = self
            .screens
            .iter()
            .find(|s| point_in_rect(s.frame_phys, phys_x, phys_y))
        {
            return Some(hit);
        }
        self.screens.iter().min_by_key(|s| {
            let (l, t, r, b) = s.frame_phys;
            let cx = phys_x.clamp(l, r.max(l));
            let cy = phys_y.clamp(t, b.max(t));
            i64::from((phys_x - cx).abs()) + i64::from((phys_y - cy).abs())
        })
    }

    /// Returns the `backingScaleFactor` of the display containing or nearest to logical `(pt_x, pt_y)`.
    pub fn scale_for_point_pts(&self, pt_x: f64, pt_y: f64) -> f64 {
        self.screen_for_point_pts(pt_x, pt_y)
            .map(|s| s.scale)
            .unwrap_or(1.0)
    }

    /// Returns the `backingScaleFactor` of the display containing or nearest to physical `(phys_x, phys_y)`.
    pub fn scale_for_point_phys(&self, phys_x: i32, phys_y: i32) -> f64 {
        self.screen_for_point_phys(phys_x, phys_y)
            .map(|s| s.scale)
            .unwrap_or(1.0)
    }

    /// Converts a top-left global Cocoa logical point `(pt_x, pt_y)` into stitched physical pixels.
    pub fn point_pts_to_phys(&self, pt_x: f64, pt_y: f64) -> Option<ScreenPoint> {
        let scr = self.screen_for_point_pts(pt_x, pt_y)?;
        Some(scr.map_point_pts_to_phys(pt_x, pt_y))
    }

    /// Converts a stitched physical pixel point `(phys_x, phys_y)` back into top-left Cocoa logical points.
    pub fn point_phys_to_pts(&self, phys_x: i32, phys_y: i32) -> Option<(f64, f64)> {
        let scr = self.screen_for_point_phys(phys_x, phys_y)?;
        Some(scr.map_point_phys_to_pts(phys_x, phys_y))
    }

    /// Converts a top-left Cocoa logical rect `(l, t, r, b)` into stitched physical pixels using
    /// the independent `backingScaleFactor` of the display hosting the rectangle's center.
    pub fn rect_pts_to_phys(&self, rect_pts: ScreenRect) -> Option<ScreenRect> {
        let center_x = f64::from(rect_pts.0) + f64::from(rect_pts.2 - rect_pts.0) * 0.5;
        let center_y = f64::from(rect_pts.1) + f64::from(rect_pts.3 - rect_pts.1) * 0.5;
        let scr = self.screen_for_point_pts(center_x, center_y)?;
        let (pl, pt) = scr.map_point_pts_to_phys(f64::from(rect_pts.0), f64::from(rect_pts.1));
        let pw = (f64::from(rect_pts.2 - rect_pts.0) * scr.scale).round() as i32;
        let ph = (f64::from(rect_pts.3 - rect_pts.1) * scr.scale).round() as i32;
        Some((pl, pt, pl + pw, pt + ph))
    }

    /// Converts a physical window rect `(phys_x, phys_y, phys_w, phys_h)` back into top-left Cocoa
    /// logical coordinates `(pt_x, pt_y, pt_w, pt_h)` using the hosting display's scale factor.
    pub fn rect_phys_to_pts(
        &self,
        phys_x: i32,
        phys_y: i32,
        phys_w: i32,
        phys_h: i32,
    ) -> Option<(f64, f64, f64, f64)> {
        let center_x = phys_x + phys_w / 2;
        let center_y = phys_y + phys_h / 2;
        let scr = self.screen_for_point_phys(center_x, center_y)?;
        let (pt_x, pt_y) = scr.map_point_phys_to_pts(phys_x, phys_y);
        let pt_w = f64::from(phys_w) / scr.scale;
        let pt_h = f64::from(phys_h) / scr.scale;
        Some((pt_x, pt_y, pt_w, pt_h))
    }

    /// Converts a physical window rect directly into a Cocoa bottom-left `NSRect` tuple
    /// `(origin_x, origin_y, width, height)` using `primary_h` and the target display's own scale.
    pub fn rect_phys_to_cocoa_frame(
        &self,
        primary_h: f64,
        phys_x: i32,
        phys_y: i32,
        phys_w: i32,
        phys_h: i32,
    ) -> Option<(f64, f64, f64, f64)> {
        let (pt_x, pt_y, pt_w, pt_h) = self.rect_phys_to_pts(phys_x, phys_y, phys_w, phys_h)?;
        let cocoa_y = primary_h - (pt_y + pt_h);
        Some((pt_x, cocoa_y, pt_w, pt_h))
    }

    /// Returns the stitched physical work area for the monitor containing or nearest to `(phys_x, phys_y)`.
    pub fn work_area_at_phys(&self, phys_x: i32, phys_y: i32) -> Option<ScreenRect> {
        self.screen_for_point_phys(phys_x, phys_y)
            .map(|s| s.visible_frame_phys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpi_logical_shadow_margin_converts_accurately_across_monitors() {
        let logical_margin = phys_to_logical_x100(78, 144);
        assert_eq!(logical_margin, 5200);
        assert_eq!(logical_x100_to_phys(logical_margin, 96), 52);
        assert_eq!(logical_x100_to_phys(logical_margin, 120), 65);
        assert_eq!(logical_x100_to_phys(logical_margin, 144), 78);
        assert_eq!(logical_x100_to_phys(logical_margin, 192), 104);

        // Zero DPI falls back to 96 DPI without division by zero; negative inputs clamp to 0.
        assert_eq!(phys_to_logical_x100(52, 0), 5200);
        assert_eq!(logical_x100_to_phys(5200, 0), 52);
        assert_eq!(phys_to_logical_x100(-10, 96), 0);
        assert_eq!(logical_x100_to_phys(-10, 96), 0);
    }

    #[test]
    fn rounded_box_hit_test_passes_through_corner_exterior_and_hits_interior() {
        let rbox = RoundedBox::from_rect((10, 10, 110, 110), 14);
        assert!(rbox.contains_point(60, 60, true));
        assert!(!rbox.contains_point(9, 60, true));
        assert!(!rbox.contains_point(110, 60, true));
        // Top-left & bottom-right corner exterior pixels lie outside the rounded arc.
        assert!(!rbox.contains_point(10, 10, true));
        assert!(!rbox.contains_point(109, 109, true));
        // Edge pixels inside the straight segment hit cleanly.
        assert!(rbox.contains_point(24, 10, true));
        assert!(rbox.contains_point(10, 24, true));
        // Degenerate box honors `degenerate_result`.
        let empty = RoundedBox::from_rect((10, 10, 10, 10), 8);
        assert!(empty.contains_point(10, 10, true));
        assert!(!empty.contains_point(10, 10, false));
    }

    #[test]
    fn work_area_point_selection_clamping_and_intersection_handle_multi_monitor() {
        let areas = [(0, 0, 1920, 1040), (1920, 0, 3840, 1080)];
        assert_eq!(
            select_work_area_for_point(&areas, 2100, 300),
            Some((1920, 0, 3840, 1080))
        );
        assert_eq!(
            select_work_area_for_point(&areas, -100, 500),
            Some((0, 0, 1920, 1040))
        );
        assert_eq!(select_work_area_for_point(&[], 0, 0), None);
        assert_eq!(
            clamp_origin_in_work_area((0, 0, 1920, 1040), 680, 420, (1800, 900), 12),
            (1228, 608)
        );
        assert_eq!(
            intersect_monitor_with_workarea((0, 0, 1920, 1080), (0, 32, 1920, 1080)),
            (0, 32, 1920, 1080)
        );
        assert_eq!(
            intersect_monitor_with_workarea((1920, 0, 3840, 1080), (0, 32, 1920, 1080)),
            (1920, 0, 3840, 1080)
        );
    }

    #[test]
    fn hover_and_transient_popup_layouts_flip_cleanly_at_screen_edges() {
        let work = (0, 0, 1920, 1040);
        let placement = HoverPopupPlacement {
            phys_canvas_w: 340,
            phys_canvas_h: 440,
            phys_card_w: 300,
            phys_card_h: 200,
            phys_card_radius: 12,
            phys_shadow_margin: 0,
            phys_row_center_y: 300,
            gap_phys: 8,
        };

        let (_, on_left, card_l) =
            compute_hover_popup_layout((1580, 100, 1908, 520), work, placement);
        assert!(on_left);
        assert_eq!(card_l.2, 1580 - 8);

        let (_, on_left_2, card_r) =
            compute_hover_popup_layout((12, 100, 340, 520), work, placement);
        assert!(!on_left_2);
        assert_eq!(card_r.0, 340 + 8);

        // Tray anchor near bottom taskbar opens above anchor.
        assert_eq!(
            compute_transient_popup_origin(1880, 1030, 220, 180, (0, 0, 1920, 1040), 8),
            (1692, 842)
        );
        // Tray anchor near top menu bar flips below anchor.
        assert_eq!(
            compute_transient_popup_origin(1880, 24, 220, 180, (0, 28, 1920, 1080), 8),
            (1692, 36)
        );
    }

    #[test]
    fn cocoa_single_display_top_left_roundtrip_handles_negative_secondary_y() {
        let primary_h = 1080.0;
        let (cx, cy) = top_left_to_cocoa_origin(primary_h, 100, 40, 420);
        assert_eq!((cx, cy), (100.0, 620.0));
        let rect = cocoa_rect_to_top_left(primary_h, cx, cy, 328.0, 420.0);
        assert_eq!(rect, (100, 40, 428, 460));

        let (sx, sy) = top_left_to_cocoa_origin(primary_h, 200, -500, 300);
        let srect = cocoa_rect_to_top_left(primary_h, sx, sy, 400.0, 300.0);
        assert_eq!(srect, (200, -500, 600, -200));
    }

    #[test]
    fn cocoa_heterogeneous_retina_2x_and_external_1x_stitch_without_overlap_or_drift() {
        // Primary MacBook Retina 2x: 1440x900 pts (menu bar 25pt top, dock 55pt bottom).
        // Secondary external 1x on the right: 1920x1080 pts (menu bar 25pt top).
        let primary = CocoaScreenMetrics {
            frame_pts: (0, 0, 1440, 900),
            visible_frame_pts: (0, 25, 1440, 845),
            backing_scale: 2.0,
        };
        let external = CocoaScreenMetrics {
            frame_pts: (1440, 0, 3360, 1080),
            visible_frame_pts: (1440, 25, 3360, 1080),
            backing_scale: 1.0,
        };

        let space = CocoaMultiDisplaySpace::new(&[primary, external]);
        assert!(!space.is_empty());

        // Physical frames must be non-overlapping and preserve each screen's true pixel dimensions.
        assert_eq!(
            space.all_frames_phys(),
            vec![(0, 0, 2880, 1800), (2880, 0, 4800, 1080)]
        );
        assert_eq!(
            space.all_work_areas_phys(),
            vec![(0, 50, 2880, 1690), (2880, 25, 4800, 1080)]
        );

        // Window on Retina 2x screen: 680x420 pts -> 1360x840 phys px, exact roundtrip.
        let retina_win_phys = space.rect_pts_to_phys((100, 50, 780, 470));
        assert_eq!(retina_win_phys, Some((200, 100, 1560, 940)));
        assert_eq!(
            space.rect_phys_to_pts(200, 100, 1360, 840),
            Some((100.0, 50.0, 680.0, 420.0))
        );

        // Window on 1x external screen: 680x420 pts at logical (1540, 100)
        // must remain 680x420 phys px (NOT 2x = 1360x840) and stitch cleanly at x = 2880 + 100 = 2980.
        let ext_win_phys = space.rect_pts_to_phys((1540, 100, 2220, 520));
        assert_eq!(ext_win_phys, Some((2980, 100, 3660, 520)));
        assert_eq!(
            space.rect_phys_to_pts(2980, 100, 680, 420),
            Some((1540.0, 100.0, 680.0, 420.0))
        );

        // Cocoa bottom-left frame conversion on 1x external screen (primary_h = 900.0).
        // top-left (1540, 100) height 420 => cocoa_y = 900 - (100 + 420) = 380.
        assert_eq!(
            space.rect_phys_to_cocoa_frame(900.0, 2980, 100, 680, 420),
            Some((1540.0, 380.0, 680.0, 420.0))
        );

        // Per-screen scale queries reflect each display independently.
        assert_eq!(space.scale_for_point_pts(500.0, 400.0), 2.0);
        assert_eq!(space.scale_for_point_pts(2000.0, 400.0), 1.0);
        assert_eq!(space.scale_for_point_phys(1000, 500), 2.0);
        assert_eq!(space.scale_for_point_phys(3500, 500), 1.0);
    }

    #[test]
    fn cocoa_heterogeneous_display_stacked_above_and_left_of_primary() {
        // Primary 2x (0,0)-(1440,900), 1x monitor stacked directly above it (0,-1080)-(1920,0),
        // and another 1x monitor attached to the left (-1280,0)-(0,800).
        let screens = [
            CocoaScreenMetrics {
                frame_pts: (0, 0, 1440, 900),
                visible_frame_pts: (0, 25, 1440, 900),
                backing_scale: 2.0,
            },
            CocoaScreenMetrics {
                frame_pts: (0, -1080, 1920, 0),
                visible_frame_pts: (0, -1055, 1920, 0),
                backing_scale: 1.0,
            },
            CocoaScreenMetrics {
                frame_pts: (-1280, 0, 0, 800),
                visible_frame_pts: (-1280, 25, 0, 800),
                backing_scale: 1.0,
            },
        ];
        let space = CocoaMultiDisplaySpace::new(&screens);
        assert_eq!(
            space.all_frames_phys(),
            vec![(0, 0, 2880, 1800), (0, -1080, 1920, 0), (-1280, 0, 0, 800),]
        );
        // Point on upper 1x display roundtrips accurately.
        let p = space.point_pts_to_phys(100.0, -500.0);
        assert_eq!(p, Some((100, -500)));
        assert_eq!(space.point_phys_to_pts(100, -500), Some((100.0, -500.0)));
        // Point on left 1x display roundtrips accurately.
        let lp = space.point_pts_to_phys(-200.0, 300.0);
        assert_eq!(lp, Some((-200, 300)));
        assert_eq!(space.point_phys_to_pts(-200, 300), Some((-200.0, 300.0)));
    }

    #[test]
    fn sanitize_backing_scale_guards_against_nan_and_out_of_range() {
        assert_eq!(sanitize_backing_scale(2.0), 2.0);
        assert_eq!(sanitize_backing_scale(1.5), 1.5);
        assert_eq!(sanitize_backing_scale(0.0), 1.0);
        assert_eq!(sanitize_backing_scale(-2.0), 1.0);
        assert_eq!(sanitize_backing_scale(f64::NAN), 1.0);
        assert_eq!(sanitize_backing_scale(f64::INFINITY), 1.0);
    }

    #[test]
    fn rect_covers_display_matches_fullscreen_within_tolerance_and_rejects_partial_windows() {
        let display = (0, 0, 1920, 1080);
        assert!(rect_covers_display((0, 0, 1920, 1080), display, 2));
        assert!(rect_covers_display((1, 1, 1919, 1079), display, 2));
        assert!(rect_covers_display((-8, -8, 1928, 1088), display, 2));
        // Maximized window below a 40px taskbar or 25px menu bar is NOT fullscreen.
        assert!(!rect_covers_display((0, 0, 1920, 1040), display, 2));
        assert!(!rect_covers_display((0, 25, 1920, 1080), display, 2));
        assert!(!rect_covers_display((100, 100, 1200, 800), display, 2));
        // Degenerate rects always return false.
        assert!(!rect_covers_display((0, 0, 0, 0), display, 2));
        assert!(!rect_covers_display(display, (0, 0, 0, 0), 2));
    }
}
