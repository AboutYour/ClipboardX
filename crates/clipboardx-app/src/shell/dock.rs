//! Cross-platform 3-edge (`Left` / `Right` / `Top`) magnetic docking and geometry planning
//! for the floating mini-capsule and main panel.

use crate::shell::capsule::{
    CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH, CAPSULE_TOP_HEIGHT, CAPSULE_TOP_WIDTH,
};

/// Axis-aligned physical screen rectangle (`left`, `top`, `right`, `bottom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub const fn from_tuple(r: (i32, i32, i32, i32)) -> Self {
        Self {
            left: r.0,
            top: r.1,
            right: r.2,
            bottom: r.3,
        }
    }

    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }

    pub const fn center_x(self) -> i32 {
        self.left + self.width() / 2
    }

    pub const fn center_y(self) -> i32 {
        self.top + self.height() / 2
    }
}

/// Screen edge to which the mini-capsule can magnetically dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockEdge {
    Left,
    Right,
    Top,
}

impl DockEdge {
    /// Returns the logical `(width, height)` of the capsule for this edge:
    /// vertical pill (`38x58`) along left/right edges, horizontal pill (`58x38`) along the top edge.
    pub const fn capsule_logical_size(self) -> (f32, f32) {
        match self {
            Self::Left | Self::Right => (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_HEIGHT),
            Self::Top => (CAPSULE_TOP_WIDTH, CAPSULE_TOP_HEIGHT),
        }
    }

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Top)
    }
}

/// Placement state of the mini-capsule across dock, expand, and drag cycles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsulePlacement {
    /// Magnetically docked to `edge`, remembering its center along the edge axis
    /// (`center_y` for `Left`/`Right`; `center_x` for `Top`).
    Docked {
        edge: DockEdge,
        anchor_center: Option<i32>,
    },
    /// Freely positioned anywhere inside the monitor work area.
    Free { vis_x: i32, vis_y: i32 },
}

impl Default for CapsulePlacement {
    fn default() -> Self {
        Self::Docked {
            edge: DockEdge::Right,
            anchor_center: None,
        }
    }
}

impl CapsulePlacement {
    /// Logical `(width, height)` of the idle mini-capsule for this placement.
    pub const fn capsule_logical_size(self) -> (f32, f32) {
        match self {
            Self::Docked { edge, .. } => edge.capsule_logical_size(),
            Self::Free { .. } => (CAPSULE_IDLE_WIDTH, CAPSULE_IDLE_HEIGHT),
        }
    }

    /// Physical `(width, height)` rounded cleanly for the active display scale factor.
    pub fn capsule_physical_size(self, scale: f32) -> (i32, i32) {
        let (lw, lh) = self.capsule_logical_size();
        let s = scale.max(0.5);
        ((lw * s).round() as i32, (lh * s).round() as i32)
    }

    pub const fn is_horizontal(self) -> bool {
        match self {
            Self::Docked { edge, .. } => edge.is_horizontal(),
            Self::Free { .. } => false,
        }
    }
}

/// Settled physical target after releasing a mini-capsule drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapsuleSnapOutcome {
    pub vis_x: i32,
    pub vis_y: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub placement: CapsulePlacement,
}

/// Computes the settled capsule placement & physical bounds after dragging the mini-capsule.
///
/// Supports magnetic docking to `Left`, `Right`, and `Top` monitor edges (choosing the nearest
/// edge within `snap_threshold`), automatically orienting the capsule horizontally (`58x38`) when
/// docked along the top edge and vertically (`38x58`) along left/right edges or when floating freely.
pub fn compute_capsule_snap_after_drag(
    cur_rect: ScreenRect,
    work: ScreenRect,
    edge_margin: i32,
    snap_threshold: i32,
    scale: f32,
) -> CapsuleSnapOutcome {
    let margin = edge_margin.max(0);
    let threshold = snap_threshold.max(0);
    let cx = cur_rect.center_x();
    let cy = cur_rect.center_y();

    let (vert_w, vert_h) = CapsulePlacement::Docked {
        edge: DockEdge::Right,
        anchor_center: None,
    }
    .capsule_physical_size(scale);
    let (horiz_w, horiz_h) = CapsulePlacement::Docked {
        edge: DockEdge::Top,
        anchor_center: None,
    }
    .capsule_physical_size(scale);

    // Measure distances from the dragged capsule's actual edges to the monitor's 3 dock edges.
    let dist_left = (cur_rect.left - (work.left + margin)).max(0);
    let dist_right = ((work.right - margin) - cur_rect.right).max(0);
    let dist_top = (cur_rect.top - (work.top + margin)).max(0);

    let detected_edge = if threshold > 0 {
        let mut best: Option<(DockEdge, i32)> = None;
        for (edge, dist) in [
            (DockEdge::Top, dist_top),
            (DockEdge::Right, dist_right),
            (DockEdge::Left, dist_left),
        ] {
            if dist <= threshold && best.is_none_or(|(_, best_d)| dist < best_d) {
                best = Some((edge, dist));
            }
        }
        best.map(|(edge, _)| edge)
    } else {
        // Auto-snap disabled: still recognize an already flush-docked edge within 3px tolerance.
        const FLUSH_TOLERANCE: i32 = 3;
        if dist_top <= FLUSH_TOLERANCE && dist_top <= dist_left && dist_top <= dist_right {
            Some(DockEdge::Top)
        } else if dist_right <= FLUSH_TOLERANCE && dist_right <= dist_left {
            Some(DockEdge::Right)
        } else if dist_left <= FLUSH_TOLERANCE {
            Some(DockEdge::Left)
        } else {
            None
        }
    };

    match detected_edge {
        Some(DockEdge::Top) => {
            let min_x = work.left + margin;
            let max_x = (work.right - horiz_w - margin).max(min_x);
            let vis_x = (cx - horiz_w / 2).clamp(min_x, max_x);
            let vis_y = work.top + margin;
            CapsuleSnapOutcome {
                vis_x,
                vis_y,
                phys_w: horiz_w,
                phys_h: horiz_h,
                placement: CapsulePlacement::Docked {
                    edge: DockEdge::Top,
                    anchor_center: Some(vis_x + horiz_w / 2),
                },
            }
        }
        Some(edge @ (DockEdge::Left | DockEdge::Right)) => {
            let min_x = work.left + margin;
            let max_x = (work.right - vert_w - margin).max(min_x);
            let min_y = work.top + margin;
            let max_y = (work.bottom - vert_h - margin).max(min_y);
            let vis_x = if edge == DockEdge::Right {
                max_x
            } else {
                min_x
            };
            let clamped_y = (cy - vert_h / 2).clamp(min_y, max_y);
            // Gently snap near bottom corner when auto-snap is enabled so the pill sits cleanly.
            let vis_y = if threshold > 0 && (max_y - clamped_y).abs() <= threshold {
                max_y
            } else {
                clamped_y
            };
            CapsuleSnapOutcome {
                vis_x,
                vis_y,
                phys_w: vert_w,
                phys_h: vert_h,
                placement: CapsulePlacement::Docked {
                    edge,
                    anchor_center: Some(vis_y + vert_h / 2),
                },
            }
        }
        None => {
            let safe_x = (cx - vert_w / 2).clamp(work.left, (work.right - vert_w).max(work.left));
            let safe_y = (cy - vert_h / 2).clamp(work.top, (work.bottom - vert_h).max(work.top));
            CapsuleSnapOutcome {
                vis_x: safe_x,
                vis_y: safe_y,
                phys_w: vert_w,
                phys_h: vert_h,
                placement: CapsulePlacement::Free {
                    vis_x: safe_x,
                    vis_y: safe_y,
                },
            }
        }
    }
}

/// Updates capsule docking preference after the user finishes dragging the full floating panel.
///
/// When docked, smoothly tracks the closest screen edge among `Top` (when pulled near the top
/// border), `Left`, and `Right` so subsequent blur-to-capsule collapses feel completely natural.
pub fn update_placement_after_panel_drag(
    panel_rect: ScreenRect,
    work: Option<ScreenRect>,
    prev_placement: CapsulePlacement,
    prev_free_offset: Option<(i32, i32)>,
    scale: f32,
    snap_threshold: i32,
) -> (CapsulePlacement, Option<(i32, i32)>) {
    match prev_placement {
        CapsulePlacement::Docked {
            edge: prev_edge, ..
        } => {
            let next_edge = if let Some(w) = work {
                let dist_left = (panel_rect.left - w.left).max(0);
                let dist_right = (w.right - panel_rect.right).max(0);
                let dist_top = (panel_rect.top - w.top).max(0);
                let top_zone = snap_threshold.max(36);
                if dist_top <= top_zone && dist_top <= dist_left && dist_top <= dist_right {
                    DockEdge::Top
                } else if panel_rect.center_x() >= w.center_x() {
                    DockEdge::Right
                } else {
                    DockEdge::Left
                }
            } else {
                prev_edge
            };
            let anchor_center = match next_edge {
                DockEdge::Top => Some(panel_rect.center_x()),
                DockEdge::Left | DockEdge::Right => Some(panel_rect.center_y()),
            };
            (
                CapsulePlacement::Docked {
                    edge: next_edge,
                    anchor_center,
                },
                None,
            )
        }
        CapsulePlacement::Free { .. } => {
            let (cap_w, cap_h) = prev_placement.capsule_physical_size(scale);
            let pw = panel_rect.width().max(1);
            let ph = panel_rect.height().max(1);
            let (ox, oy) = prev_free_offset.unwrap_or(((pw - cap_w) / 2, (ph - cap_h) / 2));
            let clamped_ox = ox.clamp(0, (pw - cap_w).max(0));
            let clamped_oy = oy.clamp(0, (ph - cap_h).max(0));
            (
                CapsulePlacement::Free {
                    vis_x: panel_rect.left + clamped_ox,
                    vis_y: panel_rect.top + clamped_oy,
                },
                Some((clamped_ox, clamped_oy)),
            )
        }
    }
}

/// Computes target physical panel origin `(px_x, px_y)` and updated free offset when expanding
/// from the mini-capsule (`cap_rect`) so the initial morph frame matches the exact physical
/// capsule coordinates with zero jump across `Left`, `Right`, `Top`, and `Free` placements.
pub fn compute_panel_bounds_from_capsule(
    cap_rect: ScreenRect,
    work: ScreenRect,
    placement: CapsulePlacement,
    saved_free_offset: Option<(i32, i32)>,
    phys_panel_w: i32,
    phys_panel_h: i32,
    phys_panel_margin: i32,
) -> (i32, i32, Option<(i32, i32)>) {
    let margin = phys_panel_margin.max(0);
    let min_x = work.left + margin;
    let max_x = (work.right - phys_panel_w - margin).max(min_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - phys_panel_h - margin).max(min_y);

    match placement {
        CapsulePlacement::Docked {
            edge: DockEdge::Right,
            anchor_center,
        } => {
            let cy = anchor_center.unwrap_or(cap_rect.center_y());
            let px_y = (cy - phys_panel_h / 2).clamp(min_y, max_y);
            (max_x, px_y, None)
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Left,
            anchor_center,
        } => {
            let cy = anchor_center.unwrap_or(cap_rect.center_y());
            let px_y = (cy - phys_panel_h / 2).clamp(min_y, max_y);
            (min_x, px_y, None)
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center,
        } => {
            let cx = anchor_center.unwrap_or(cap_rect.center_x());
            let px_x = (cx - phys_panel_w / 2).clamp(min_x, max_x);
            (px_x, min_y, None)
        }
        CapsulePlacement::Free { .. } => {
            let (raw_x, raw_y) = if let Some((ox, oy)) = saved_free_offset {
                (cap_rect.left - ox, cap_rect.top - oy)
            } else {
                (
                    cap_rect.center_x() - phys_panel_w / 2,
                    cap_rect.center_y() - phys_panel_h / 2,
                )
            };
            let mut px_x = raw_x.clamp(min_x, max_x);
            let mut px_y = raw_y.clamp(min_y, max_y);

            let contain_min_x = cap_rect.right - phys_panel_w;
            let contain_max_x = cap_rect.left;
            if contain_min_x <= contain_max_x {
                px_x = px_x.clamp(contain_min_x, contain_max_x);
            }
            let contain_min_y = cap_rect.bottom - phys_panel_h;
            let contain_max_y = cap_rect.top;
            if contain_min_y <= contain_max_y {
                px_y = px_y.clamp(contain_min_y, contain_max_y);
            }

            px_x = px_x.clamp(work.left, (work.right - phys_panel_w).max(work.left));
            px_y = px_y.clamp(work.top, (work.bottom - phys_panel_h).max(work.top));
            (
                px_x,
                px_y,
                Some((cap_rect.left - px_x, cap_rect.top - px_y)),
            )
        }
    }
}

/// Complete collapse trajectory from a full floating panel into the mini-capsule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapsuleCollapsePlan {
    pub cap_x: i32,
    pub cap_y: i32,
    pub cap_logical_w: f32,
    pub cap_logical_h: f32,
    pub to_local_x: f32,
    pub to_local_y: f32,
    pub glide_window: Option<((i32, i32), (i32, i32))>,
    pub updated_placement: CapsulePlacement,
}

/// Computes the exact collapse trajectory from `panel_rect` into the mini-capsule across
/// `Left`, `Right`, `Top`, and `Free` placements: collapses purely in-place whenever the target
/// capsule lies inside the panel bounds, or glides the OS window smoothly when folding a distant
/// mid-screen panel into an edge-docked capsule so the transition finishes with `0.0px` jump.
pub fn compute_capsule_collapse_plan(
    panel_rect: ScreenRect,
    work: ScreenRect,
    placement: CapsulePlacement,
    phys_cap_margin: i32,
    phys_overhang_allowance: i32,
    scale: f32,
) -> CapsuleCollapsePlan {
    let (cap_logical_w, cap_logical_h) = placement.capsule_logical_size();
    let (phys_cap_w, phys_cap_h) = placement.capsule_physical_size(scale);
    let pw = panel_rect.width().max(phys_cap_w);
    let ph = panel_rect.height().max(phys_cap_h);
    let margin = phys_cap_margin.max(0);

    let (cap_x, cap_y, updated_placement) = match placement {
        CapsulePlacement::Docked {
            edge: edge @ (DockEdge::Left | DockEdge::Right),
            anchor_center,
        } => {
            let min_x = work.left + margin;
            let max_x = (work.right - phys_cap_w - margin).max(min_x);
            let min_y = work.top + margin;
            let max_y = (work.bottom - phys_cap_h - margin).max(min_y);
            let cx = if edge == DockEdge::Right {
                max_x
            } else {
                min_x
            };
            let cy_mid = anchor_center.unwrap_or(work.center_y());
            let cy = (cy_mid - phys_cap_h / 2).clamp(min_y, max_y);
            (
                cx,
                cy,
                CapsulePlacement::Docked {
                    edge,
                    anchor_center: Some(cy + phys_cap_h / 2),
                },
            )
        }
        CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center,
        } => {
            let min_x = work.left + margin;
            let max_x = (work.right - phys_cap_w - margin).max(min_x);
            let cx_mid = anchor_center.unwrap_or(work.center_x());
            let cx = (cx_mid - phys_cap_w / 2).clamp(min_x, max_x);
            let cy = work.top + margin;
            (
                cx,
                cy,
                CapsulePlacement::Docked {
                    edge: DockEdge::Top,
                    anchor_center: Some(cx + phys_cap_w / 2),
                },
            )
        }
        CapsulePlacement::Free { vis_x, vis_y } => {
            let cx = vis_x.clamp(work.left, (work.right - phys_cap_w).max(work.left));
            let cy = vis_y.clamp(work.top, (work.bottom - phys_cap_h).max(work.top));
            (
                cx,
                cy,
                CapsulePlacement::Free {
                    vis_x: cx,
                    vis_y: cy,
                },
            )
        }
    };

    let allow = phys_overhang_allowance.max(0);
    let inside_x =
        cap_x >= panel_rect.left - allow && cap_x + phys_cap_w <= panel_rect.right + allow;
    let inside_y =
        cap_y >= panel_rect.top - allow && cap_y + phys_cap_h <= panel_rect.bottom + allow;
    let inv_scale = 1.0 / scale.max(0.5);

    if inside_x && inside_y {
        CapsuleCollapsePlan {
            cap_x,
            cap_y,
            cap_logical_w,
            cap_logical_h,
            to_local_x: (cap_x - panel_rect.left) as f32 * inv_scale,
            to_local_y: (cap_y - panel_rect.top) as f32 * inv_scale,
            glide_window: None,
            updated_placement,
        }
    } else {
        let local_px_x = (cap_x - panel_rect.left).clamp(0, (pw - phys_cap_w).max(0));
        let local_px_y = (cap_y - panel_rect.top).clamp(0, (ph - phys_cap_h).max(0));
        let end_win_x = cap_x - local_px_x;
        let end_win_y = cap_y - local_px_y;
        CapsuleCollapsePlan {
            cap_x,
            cap_y,
            cap_logical_w,
            cap_logical_h,
            to_local_x: local_px_x as f32 * inv_scale,
            to_local_y: local_px_y as f32 * inv_scale,
            glide_window: Some(((panel_rect.left, panel_rect.top), (end_win_x, end_win_y))),
            updated_placement,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK_1080P: ScreenRect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    #[test]
    fn capsule_snap_supports_top_left_right_and_free_orientation_switching() {
        // 1. Drag near top edge -> snaps horizontally (58x38) to Top edge centered on drop x.
        let near_top = ScreenRect {
            left: 920,
            top: 22,
            right: 958,
            bottom: 80,
        };
        let top_res = compute_capsule_snap_after_drag(near_top, WORK_1080P, 10, 42, 1.0);
        assert_eq!((top_res.phys_w, top_res.phys_h), (58, 38));
        assert_eq!(top_res.vis_y, 10);
        assert!(matches!(
            top_res.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                ..
            }
        ));

        // 2. Drag horizontal top capsule back into middle -> restores vertical 38x58 free pill.
        let middle = ScreenRect {
            left: 880,
            top: 400,
            right: 938,
            bottom: 438,
        };
        let free_res = compute_capsule_snap_after_drag(middle, WORK_1080P, 10, 42, 1.0);
        assert_eq!((free_res.phys_w, free_res.phys_h), (38, 58));
        assert!(matches!(free_res.placement, CapsulePlacement::Free { .. }));

        // 3. Drag near left edge -> snaps vertically (38x58) to Left edge.
        let near_left = ScreenRect {
            left: 24,
            top: 300,
            right: 62,
            bottom: 358,
        };
        let left_res = compute_capsule_snap_after_drag(near_left, WORK_1080P, 10, 42, 1.0);
        assert_eq!((left_res.phys_w, left_res.phys_h), (38, 58));
        assert_eq!(left_res.vis_x, 10);
        assert!(matches!(
            left_res.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Left,
                ..
            }
        ));

        // 4. Drag near right edge -> snaps vertically (38x58) to Right edge.
        let near_right = ScreenRect {
            left: 1860,
            top: 300,
            right: 1898,
            bottom: 358,
        };
        let right_res = compute_capsule_snap_after_drag(near_right, WORK_1080P, 10, 42, 1.0);
        assert_eq!((right_res.phys_w, right_res.phys_h), (38, 58));
        assert_eq!(right_res.vis_x, 1920 - 38 - 10);
        assert!(matches!(
            right_res.placement,
            CapsulePlacement::Docked {
                edge: DockEdge::Right,
                ..
            }
        ));
    }

    #[test]
    fn top_docked_capsule_expands_downward_and_collapses_back_in_place() {
        let cap_rect = ScreenRect {
            left: 931,
            top: 10,
            right: 989,
            bottom: 48,
        };
        let placement = CapsulePlacement::Docked {
            edge: DockEdge::Top,
            anchor_center: Some(960),
        };
        let (px_x, px_y, offset) =
            compute_panel_bounds_from_capsule(cap_rect, WORK_1080P, placement, None, 680, 420, 12);
        assert_eq!((px_x, px_y), (620, 12));
        assert!(offset.is_none());

        let panel_rect = ScreenRect {
            left: px_x,
            top: px_y,
            right: px_x + 680,
            bottom: px_y + 420,
        };
        let plan = compute_capsule_collapse_plan(panel_rect, WORK_1080P, placement, 10, 16, 1.0);
        assert_eq!((plan.cap_x, plan.cap_y), (931, 10));
        assert_eq!((plan.cap_logical_w, plan.cap_logical_h), (58.0, 38.0));
        assert!(plan.glide_window.is_none());
        assert_eq!(plan.to_local_x, (931 - 620) as f32);
        assert_eq!(plan.to_local_y, (10 - 12) as f32);
    }

    #[test]
    fn panel_drag_near_top_switches_dock_edge_to_top() {
        let near_top_panel = ScreenRect {
            left: 600,
            top: 14,
            right: 1280,
            bottom: 434,
        };
        let (next, free_off) = update_placement_after_panel_drag(
            near_top_panel,
            Some(WORK_1080P),
            CapsulePlacement::default(),
            None,
            1.0,
            42,
        );
        assert!(free_off.is_none());
        assert_eq!(
            next,
            CapsulePlacement::Docked {
                edge: DockEdge::Top,
                anchor_center: Some(940),
            }
        );
    }
}
