//! Safe Hover Triangle ("hover aim corridor") geometry for the slim-mode floating preview popup.
//!
//! When the pointer moves diagonally from an active list row toward the external hover preview
//! card (to select/copy text, click OCR copy, or resize the card), crossing neighboring list rows
//! must NOT prematurely switch the preview card. This module evaluates a pure geometric triangle
//! formed by the pointer's aim anchor and the facing edge of the preview card, paired with motion
//! direction and dwell timeouts so vertical row scrubbing remains instantaneous while diagonal
//! travel toward the preview card is rock-solid.

use std::time::{Duration, Instant};

/// 2D physical screen coordinate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenPoint {
    pub x: f32,
    pub y: f32,
}

impl ScreenPoint {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub const fn from_i32(pt: (i32, i32)) -> Self {
        Self {
            x: pt.0 as f32,
            y: pt.1 as f32,
        }
    }
}

/// Axis-aligned physical screen rectangle of the active floating hover preview card.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoverCardRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    /// `true` when the card sits to the left of the main list panel; `false` when to its right.
    pub opened_on_left: bool,
}

impl HoverCardRect {
    pub const fn from_i32(
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        opened_on_left: bool,
    ) -> Self {
        Self {
            left: left as f32,
            top: top as f32,
            right: right as f32,
            bottom: bottom as f32,
            opened_on_left,
        }
    }

    /// Returns the upper and lower vertices of the card edge facing the list panel, expanded
    /// slightly vertically (`pad_y`) so aiming at top/bottom card corners stays inside the corridor.
    pub fn facing_edge_vertices(self, pad_y: f32) -> (ScreenPoint, ScreenPoint) {
        let edge_x = if self.opened_on_left {
            self.right
        } else {
            self.left
        };
        let pad = pad_y.max(0.0);
        (
            ScreenPoint::new(edge_x, self.top - pad),
            ScreenPoint::new(edge_x, self.bottom + pad),
        )
    }

    /// Returns whether `pt` already lies inside (or on) the preview card rectangle.
    pub fn contains(self, pt: ScreenPoint) -> bool {
        pt.x >= self.left && pt.x <= self.right && pt.y >= self.top && pt.y <= self.bottom
    }
}

/// Pure 2D point-in-triangle test using consistently oriented cross products (handles both CW
/// and CCW winding orders, inclusive of triangle edges).
pub fn point_in_triangle(p: ScreenPoint, a: ScreenPoint, b: ScreenPoint, c: ScreenPoint) -> bool {
    let cross = |o: ScreenPoint, u: ScreenPoint, v: ScreenPoint| -> f32 {
        (u.x - o.x) * (v.y - o.y) - (u.y - o.y) * (v.x - o.x)
    };
    let d1 = cross(p, a, b);
    let d2 = cross(p, b, c);
    let d3 = cross(p, c, a);

    // Reject degenerate zero-area triangles cleanly.
    if cross(a, b, c).abs() <= 1e-3 {
        return false;
    }

    let has_neg = d1 < -1e-3 || d2 < -1e-3 || d3 < -1e-3;
    let has_pos = d1 > 1e-3 || d2 > 1e-3 || d3 > 1e-3;
    !(has_neg && has_pos)
}

/// Vertical tolerance (physical pixels at 1x) added to the preview card's facing corners.
const CORRIDOR_EDGE_PAD_PX: f32 = 16.0;
/// Horizontal back-offset behind the anchor so tiny pointer jitters never exit vertex `A`.
const ANCHOR_BACK_PAD_PX: f32 = 6.0;
/// Maximum duration to hold a deferred row switch if the pointer pauses inside the corridor.
const CORRIDOR_DWELL_TIMEOUT_MS: u64 = 180;
/// Minimum horizontal motion component (px) toward the card to consider the user aiming toward it.
const MIN_TOWARD_DX_PX: f32 = 1.0;

/// Tracks pointer trajectory against the active hover preview card to distinguish diagonal travel
/// toward the preview card from vertical row scrubbing.
#[derive(Debug, Default)]
pub struct HoverAimTracker {
    target_card: Option<HoverCardRect>,
    anchor: Option<ScreenPoint>,
    last_pos: Option<ScreenPoint>,
    last_toward_card_at: Option<Instant>,
}

impl HoverAimTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates the currently visible preview card's screen rectangle and resets the aim anchor
    /// to the pointer's current screen coordinates.
    pub fn set_target_card(
        &mut self,
        card: HoverCardRect,
        cursor: Option<(i32, i32)>,
        now: Instant,
    ) {
        self.target_card = Some(card);
        let pt = cursor.map(ScreenPoint::from_i32);
        self.anchor = pt;
        self.last_pos = pt;
        self.last_toward_card_at = pt.map(|_| now);
    }

    /// Clears all tracking state when the hover preview card closes.
    pub fn clear(&mut self) {
        self.target_card = None;
        self.anchor = None;
        self.last_pos = None;
        self.last_toward_card_at = None;
    }

    /// Records the latest pointer position while the hover preview is visible so diagonal motion
    /// intent is accurately captured before crossing into a neighboring list row.
    pub fn observe_pointer(&mut self, cursor: (i32, i32), now: Instant) {
        let Some(card) = self.target_card else {
            return;
        };
        let cur = ScreenPoint::from_i32(cursor);
        let Some(prev) = self.last_pos else {
            self.anchor = Some(cur);
            self.last_pos = Some(cur);
            self.last_toward_card_at = Some(now);
            return;
        };

        let dx = cur.x - prev.x;
        let dy = cur.y - prev.y;
        let moved_sq = dx * dx + dy * dy;
        if moved_sq < 0.25 {
            return;
        }

        let moving_toward = Self::is_moving_toward_card(card, dx, dy);
        if moving_toward {
            if self.anchor.is_none() {
                self.anchor = Some(prev);
            }
            self.last_toward_card_at = Some(now);
        } else {
            // Re-anchor on pure vertical scrubbing or away-from-card movement.
            self.anchor = Some(cur);
            self.last_toward_card_at = None;
        }
        self.last_pos = Some(cur);
    }

    /// Returns `true` when switching rows should be deferred because the pointer is actively
    /// traveling inside the safe triangle corridor toward the active hover preview card.
    pub fn should_defer_row_switch(&mut self, cursor: Option<(i32, i32)>, now: Instant) -> bool {
        let Some(card) = self.target_card else {
            return false;
        };
        let Some(cur_tuple) = cursor else {
            return false;
        };
        let cur = ScreenPoint::from_i32(cur_tuple);
        if card.contains(cur) {
            return true;
        }

        let prev = match self.last_pos {
            Some(p) => p,
            None => {
                self.anchor = Some(cur);
                self.last_pos = Some(cur);
                return false;
            }
        };

        let dx = cur.x - prev.x;
        let dy = cur.y - prev.y;
        let moved_sq = dx * dx + dy * dy;

        if moved_sq >= 0.25 {
            let moving_toward = Self::is_moving_toward_card(card, dx, dy);
            self.last_pos = Some(cur);
            if moving_toward {
                self.last_toward_card_at = Some(now);
            } else {
                // Explicitly moving vertically or away from the card: switch immediately.
                self.anchor = Some(cur);
                self.last_toward_card_at = None;
                return false;
            }
        }

        // Release protection if the pointer has paused on the new row beyond the dwell timeout.
        let within_timeout = self.last_toward_card_at.is_some_and(|at| {
            now.saturating_duration_since(at) < Duration::from_millis(CORRIDOR_DWELL_TIMEOUT_MS)
        });
        if !within_timeout {
            self.anchor = Some(cur);
            return false;
        }

        let anchor_raw = self.anchor.unwrap_or(prev);
        let anchor = ScreenPoint::new(
            if card.opened_on_left {
                anchor_raw.x + ANCHOR_BACK_PAD_PX
            } else {
                anchor_raw.x - ANCHOR_BACK_PAD_PX
            },
            anchor_raw.y,
        );
        let (v_top, v_bottom) = card.facing_edge_vertices(CORRIDOR_EDGE_PAD_PX);

        point_in_triangle(cur, anchor, v_top, v_bottom)
    }

    fn is_moving_toward_card(card: HoverCardRect, dx: f32, dy: f32) -> bool {
        let toward_dx = if card.opened_on_left { -dx } else { dx };
        // Require clear motion toward the card and not nearly-vertical scrubbing (slope <= 2.4).
        toward_dx >= MIN_TOWARD_DX_PX && dy.abs() <= toward_dx * 2.4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_in_triangle_handles_inside_outside_and_degenerate_cases() {
        let a = ScreenPoint::new(100.0, 50.0);
        let b = ScreenPoint::new(0.0, 0.0);
        let c = ScreenPoint::new(0.0, 100.0);

        assert!(point_in_triangle(ScreenPoint::new(40.0, 50.0), a, b, c));
        assert!(point_in_triangle(ScreenPoint::new(20.0, 35.0), a, b, c));
        assert!(!point_in_triangle(ScreenPoint::new(80.0, 5.0), a, b, c));
        assert!(!point_in_triangle(ScreenPoint::new(120.0, 50.0), a, b, c));

        // Reversed winding produces the exact same classification.
        assert!(point_in_triangle(ScreenPoint::new(40.0, 50.0), a, c, b));
        assert!(!point_in_triangle(ScreenPoint::new(80.0, 5.0), a, c, b));

        // Collinear degenerate triangle always returns false safely.
        assert!(!point_in_triangle(
            ScreenPoint::new(50.0, 50.0),
            ScreenPoint::new(0.0, 50.0),
            ScreenPoint::new(100.0, 50.0),
            ScreenPoint::new(200.0, 50.0),
        ));
    }

    #[test]
    fn diagonal_move_toward_left_card_defers_neighbor_row_switch() {
        let mut tracker = HoverAimTracker::new();
        let t0 = Instant::now();
        // Preview card sits to the left of the slim list (`right = 492`, main list starts at `500`).
        let card = HoverCardRect::from_i32(172, 200, 492, 460, true);
        tracker.set_target_card(card, Some((620, 260)), t0);

        // User moves diagonally down-left toward the card's OCR/text area, crossing the row below.
        assert!(tracker.should_defer_row_switch(Some((580, 295)), t0 + Duration::from_millis(20)));
        assert!(tracker.should_defer_row_switch(Some((530, 330)), t0 + Duration::from_millis(40)));
    }

    #[test]
    fn diagonal_move_toward_right_card_defers_neighbor_row_switch() {
        let mut tracker = HoverAimTracker::new();
        let t0 = Instant::now();
        // Preview card sits to the right of the slim list (`left = 340`, main list ends at `332`).
        let card = HoverCardRect::from_i32(340, 180, 660, 440, false);
        tracker.set_target_card(card, Some((180, 250)), t0);

        assert!(tracker.should_defer_row_switch(Some((230, 285)), t0 + Duration::from_millis(20)));
        assert!(tracker.should_defer_row_switch(Some((295, 320)), t0 + Duration::from_millis(45)));
    }

    #[test]
    fn pure_vertical_scrub_or_away_movement_switches_immediately() {
        let mut tracker = HoverAimTracker::new();
        let t0 = Instant::now();
        let card = HoverCardRect::from_i32(172, 200, 492, 460, true);
        tracker.set_target_card(card, Some((620, 260)), t0);

        // Straight vertical movement down the list -> immediate switch (no lag).
        assert!(!tracker.should_defer_row_switch(Some((620, 305)), t0 + Duration::from_millis(16)));

        // Moving rightward (away from left card) -> immediate switch.
        tracker.set_target_card(card, Some((600, 260)), t0);
        assert!(!tracker.should_defer_row_switch(Some((630, 270)), t0 + Duration::from_millis(16)));
    }

    #[test]
    fn dwell_timeout_releases_corridor_lock_when_user_stops_on_new_row() {
        let mut tracker = HoverAimTracker::new();
        let t0 = Instant::now();
        let card = HoverCardRect::from_i32(172, 200, 492, 460, true);
        tracker.set_target_card(card, Some((620, 260)), t0);

        // Diagonal step enters corridor -> protected.
        assert!(tracker.should_defer_row_switch(Some((580, 295)), t0 + Duration::from_millis(20)));
        // Pointer stops on that row for 200ms (> 180ms timeout) -> unlocks and switches cleanly.
        assert!(
            !tracker.should_defer_row_switch(Some((580, 295)), t0 + Duration::from_millis(220))
        );
    }
}
