//! Single Source of Truth (SSOT) explicit window input & focus arbitration state machine.
//!
//! Unifies hotkey hold protection (preventing auto-repeat leakage such as `vvvvvv` into the
//! search box when releasing `Alt` before `V`), text-input drag shielding, and DPI-aware
//! borderless window blind-drag thresholding into one deterministic, unit-testable state machine.

/// Minimum logical pointer travel distance in pixels required to promote an armed press into
/// a blind window drag (`6.0px` logical -> `6px` @100%, `9px` @150%, `12px` @200% DPI).
pub const BLIND_DRAG_THRESHOLD_LOGICAL_PX: f32 = 6.0;
/// Squared logical pixel threshold (`6.0^2 = 36.0`) for window-local fallback deltas.
pub const BLIND_DRAG_THRESHOLD_SQ_F32: f32 =
    BLIND_DRAG_THRESHOLD_LOGICAL_PX * BLIND_DRAG_THRESHOLD_LOGICAL_PX;

/// Computes the squared physical pixel travel threshold for a given display `scale_factor`.
pub fn blind_drag_threshold_sq_phys(scale_factor: f32) -> i32 {
    let clamped = if scale_factor.is_finite() {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let px = (BLIND_DRAG_THRESHOLD_LOGICAL_PX * clamped).round() as i32;
    px * px
}

/// Extracts the lower-case main trigger key token from a shortcut specification
/// (e.g. `"Alt+V"` -> `Some("v")`, `"Ctrl+Shift+Space"` -> `Some("space")`).
pub fn extract_hotkey_main_key_lower(spec: &str) -> Option<String> {
    let mut main_tok: Option<String> = None;
    for part in spec.split('+') {
        let trimmed = part.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            continue;
        }
        if !is_modifier_key_token(&trimmed) {
            main_tok = Some(trimmed);
        }
    }
    main_tok
}

/// Returns `true` when `token` names a pure modifier key rather than a trigger character/key.
pub fn is_modifier_key_token(token: &str) -> bool {
    matches!(
        token.trim().to_ascii_lowercase().as_str(),
        "alt"
            | "option"
            | "ctrl"
            | "control"
            | "shift"
            | "win"
            | "super"
            | "cmd"
            | "command"
            | "meta"
    )
}

/// Authoritative input/focus arbitration phase projected by [`WindowInputArbiter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowInputPhase {
    /// Normal interactive state: search input may focus and clicks activate items.
    Idle,
    /// Global toggle hotkey main key is still physically held down after panel activation.
    /// Search input focus is strictly blocked and repeat keystrokes for `main_key` are swallowed.
    HotkeyHeld {
        /// Lower-case normalized trigger key token (e.g. `"v"`).
        main_key: String,
    },
    /// Pointer left-button press started inside a text input shield; dragging selects text
    /// and never promotes into window movement.
    TextInputShielded,
    /// Pointer left-button press started on a draggable window surface, below the DPI-scaled threshold.
    BlindDragArmed,
    /// Pointer travel reached the DPI-scaled threshold; the borderless window is actively being
    /// dragged and hover previews, blur collapse, and click activation are suppressed.
    BlindDragging,
}

/// Pointer press origin snapshot decoupled from UI toolkit types.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlindDragOrigin {
    pub window_x: f32,
    pub window_y: f32,
    pub screen_cursor: Option<(i32, i32)>,
    pub visual_origin: Option<(i32, i32)>,
    pub scale_factor: f32,
}

/// Arbitration outcome produced when a keyboard key-down event reaches the panel host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKeyDecision {
    /// No hotkey guard interference; dispatch key event normally.
    PassThrough,
    /// Key matches the physically held hotkey trigger; swallow event to prevent search leakage.
    SwallowRepeat,
    /// User pressed a different actionable key; hotkey guard released and search focus may resume.
    ReleasedAndFocusSearch,
}

/// Arbitration outcome produced on pointer movement across the window shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlindDragMoveDecision {
    /// Pointer did not initiate or continue a window move.
    Idle,
    /// Move the borderless window visual origin to `(x, y)` in physical screen coordinates.
    MoveVisualTo { x: i32, y: i32 },
    /// Fallback when absolute screen coordinates are unavailable (e.g. Wayland): invoke native drag.
    StartNativeDrag,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PointerGesture {
    Idle,
    TextInputShielded,
    BlindDragArmed(BlindDragOrigin),
    BlindDragging(BlindDragOrigin),
}

/// Deterministic, single-source-of-truth arbiter coordinating hotkey hold protection,
/// search focus gating, text-input drag shielding, and borderless window blind dragging.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInputArbiter {
    held_hotkey: Option<String>,
    pointer: PointerGesture,
    last_drag_consumed: bool,
}

impl Default for WindowInputArbiter {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowInputArbiter {
    /// Creates an idle arbiter with no active guards or pointer gestures.
    pub const fn new() -> Self {
        Self {
            held_hotkey: None,
            pointer: PointerGesture::Idle,
            last_drag_consumed: false,
        }
    }

    /// Projects the single authoritative [`WindowInputPhase`] from orthogonal keyboard & pointer states.
    pub fn phase(&self) -> WindowInputPhase {
        match self.pointer {
            PointerGesture::BlindDragging(_) => WindowInputPhase::BlindDragging,
            PointerGesture::TextInputShielded => WindowInputPhase::TextInputShielded,
            PointerGesture::Idle | PointerGesture::BlindDragArmed(_) => {
                if let Some(main_key) = &self.held_hotkey {
                    WindowInputPhase::HotkeyHeld {
                        main_key: main_key.clone(),
                    }
                } else if matches!(self.pointer, PointerGesture::BlindDragArmed(_)) {
                    WindowInputPhase::BlindDragArmed
                } else {
                    WindowInputPhase::Idle
                }
            }
        }
    }

    /// Returns `true` while search input is permitted to claim keyboard focus.
    /// Strictly returns `false` while the global hotkey main trigger key is still held down.
    pub fn allows_search_focus(&self) -> bool {
        self.held_hotkey.is_none()
    }

    /// Returns `true` while a hotkey hold guard is armed.
    pub fn is_hotkey_held(&self) -> bool {
        self.held_hotkey.is_some()
    }

    /// Returns `true` when the borderless window is actively in a blind drag.
    pub fn is_blind_dragging(&self) -> bool {
        matches!(self.pointer, PointerGesture::BlindDragging(_))
    }

    /// Returns `true` when the latest press-move-release cycle was consumed by a blind drag,
    /// suppressing subsequent click activation until a fresh pointer press occurs.
    pub fn was_blind_drag_consumed(&self) -> bool {
        self.last_drag_consumed
    }

    /// Arms hotkey hold protection for `hotkey_spec` (e.g. `"Alt+V"`).
    /// Returns `true` if a valid main trigger key was extracted and armed.
    pub fn arm_hotkey_hold(&mut self, hotkey_spec: &str) -> bool {
        if let Some(main_key) = extract_hotkey_main_key_lower(hotkey_spec) {
            self.held_hotkey = Some(main_key);
            true
        } else {
            false
        }
    }

    /// Arbitrates a key-down event while the panel is visible.
    ///
    /// - Matching `main_key` (case-insensitive) is swallowed so releasing `Alt` before `V`
    ///   never leaks `vvvvvv` into the search box.
    /// - Pure modifier key events keep the guard armed without stealing focus.
    /// - Any other actionable key releases the hotkey guard and signals that search focus may resume
    ///   (unless the user is currently interacting inside a shielded text input).
    pub fn on_key_down(&mut self, key: &str) -> HotkeyKeyDecision {
        let Some(guarded) = self.held_hotkey.as_deref() else {
            return HotkeyKeyDecision::PassThrough;
        };
        if key.eq_ignore_ascii_case(guarded) {
            return HotkeyKeyDecision::SwallowRepeat;
        }
        if is_modifier_key_token(key) {
            return HotkeyKeyDecision::PassThrough;
        }
        self.held_hotkey = None;
        if matches!(self.pointer, PointerGesture::TextInputShielded) {
            HotkeyKeyDecision::PassThrough
        } else {
            HotkeyKeyDecision::ReleasedAndFocusSearch
        }
    }

    /// Updates hotkey hold protection from OS physical key-state polling.
    ///
    /// Returns `true` exactly once when the physical trigger key transitions from held to released
    /// and the panel should seamlessly hand focus to the search box.
    pub fn on_hotkey_physical_poll(&mut self, main_key_physically_held: bool) -> bool {
        if self.held_hotkey.is_none() || main_key_physically_held {
            return false;
        }
        self.held_hotkey = None;
        !matches!(
            self.pointer,
            PointerGesture::TextInputShielded | PointerGesture::BlindDragging(_)
        )
    }

    /// Handles a left-button press intercepted by a text input container (`input_shield`).
    /// Prevents text-selection drags from initiating window movement and clears stale drag states.
    pub fn on_text_input_mouse_down(&mut self) {
        self.pointer = PointerGesture::TextInputShielded;
        self.last_drag_consumed = false;
    }

    /// Resets click-consumption guard and forcibly converges any stale pointer gesture
    /// (`TextInputShielded`, `BlindDragArmed`, or `BlindDragging` left over when a prior drag
    /// ended outside the window) on a fresh left-button press inside an interactive control.
    pub fn on_interactive_mouse_down(&mut self) {
        self.pointer = PointerGesture::Idle;
        self.last_drag_consumed = false;
    }

    /// Arms a fresh potential blind drag when a non-shielded left-button press reaches the outer shell.
    /// Always converges any stale `TextInputShielded` or prior `BlindDragging` state cleanly.
    pub fn on_shell_mouse_down(&mut self, origin: BlindDragOrigin) {
        self.pointer = PointerGesture::BlindDragArmed(origin);
        self.last_drag_consumed = false;
    }

    /// Evaluates pointer movement and decides whether to stay idle, move the window visually,
    /// or fall back to native OS window drag.
    ///
    /// Never synthesizes a drag origin when `pointer == Idle`, preventing external drag-in
    /// gestures from hijacking the floating window.
    pub fn on_pointer_move(
        &mut self,
        left_button_pressed: bool,
        window_x: f32,
        window_y: f32,
        current_screen_cursor: Option<(i32, i32)>,
    ) -> BlindDragMoveDecision {
        if !left_button_pressed {
            self.pointer = PointerGesture::Idle;
            return BlindDragMoveDecision::Idle;
        }

        let (origin, already_dragging) = match self.pointer {
            PointerGesture::BlindDragArmed(origin) => (origin, false),
            PointerGesture::BlindDragging(origin) => (origin, true),
            PointerGesture::Idle | PointerGesture::TextInputShielded => {
                return BlindDragMoveDecision::Idle;
            }
        };

        if let (Some((start_cx, start_cy)), Some((start_wx, start_wy)), Some((cur_cx, cur_cy))) = (
            origin.screen_cursor,
            origin.visual_origin,
            current_screen_cursor,
        ) {
            let dx = cur_cx - start_cx;
            let dy = cur_cy - start_cy;
            let threshold_sq = blind_drag_threshold_sq_phys(origin.scale_factor);
            let dragging = already_dragging || (dx * dx + dy * dy) >= threshold_sq;
            if dragging {
                self.pointer = PointerGesture::BlindDragging(origin);
                self.last_drag_consumed = true;
                return BlindDragMoveDecision::MoveVisualTo {
                    x: start_wx + dx,
                    y: start_wy + dy,
                };
            }
            return BlindDragMoveDecision::Idle;
        }

        let dx = window_x - origin.window_x;
        let dy = window_y - origin.window_y;
        if dx * dx + dy * dy >= BLIND_DRAG_THRESHOLD_SQ_F32 {
            self.pointer = PointerGesture::Idle;
            self.last_drag_consumed = true;
            return BlindDragMoveDecision::StartNativeDrag;
        }

        BlindDragMoveDecision::Idle
    }

    /// Completes the active pointer gesture on left-button release.
    ///
    /// Returns `true` if a blind window drag was active. When `true`, `was_blind_drag_consumed()`
    /// intentionally remains `true` throughout subsequent click listeners of this release cycle
    /// until the next fresh mouse press.
    pub fn on_pointer_up(&mut self) -> bool {
        let was_dragging = matches!(self.pointer, PointerGesture::BlindDragging(_));
        self.pointer = PointerGesture::Idle;
        was_dragging
    }

    /// Clears all transient keyboard and pointer guards when the panel hides or collapses to standby.
    pub fn on_window_hidden_or_standby(&mut self) {
        self.held_hotkey = None;
        self.pointer = PointerGesture::Idle;
        self.last_drag_consumed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_hotkey_main_key_ignores_modifiers_and_normalizes_case() {
        assert_eq!(extract_hotkey_main_key_lower("Alt+V").as_deref(), Some("v"));
        assert_eq!(
            extract_hotkey_main_key_lower("Ctrl+Shift+Space").as_deref(),
            Some("space")
        );
        assert_eq!(
            extract_hotkey_main_key_lower("Option+Command+C").as_deref(),
            Some("c")
        );
        assert_eq!(extract_hotkey_main_key_lower("Alt+Ctrl"), None);
        assert_eq!(extract_hotkey_main_key_lower("  "), None);
    }

    #[test]
    fn hotkey_held_blocks_search_focus_and_swallows_repeats_when_alt_released_before_v() {
        let mut arbiter = WindowInputArbiter::new();
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());

        assert!(arbiter.arm_hotkey_hold("Alt+V"));
        assert_eq!(
            arbiter.phase(),
            WindowInputPhase::HotkeyHeld {
                main_key: "v".to_owned(),
            }
        );
        assert!(!arbiter.allows_search_focus());
        assert!(arbiter.is_hotkey_held());

        assert_eq!(arbiter.on_key_down("alt"), HotkeyKeyDecision::PassThrough);
        assert!(!arbiter.allows_search_focus());

        assert_eq!(arbiter.on_key_down("v"), HotkeyKeyDecision::SwallowRepeat);
        assert_eq!(arbiter.on_key_down("V"), HotkeyKeyDecision::SwallowRepeat);
        assert!(!arbiter.allows_search_focus());

        assert!(!arbiter.on_hotkey_physical_poll(true));
        assert!(!arbiter.allows_search_focus());

        assert!(arbiter.on_hotkey_physical_poll(false));
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());
        assert!(!arbiter.is_hotkey_held());

        assert!(!arbiter.on_hotkey_physical_poll(false));
        assert_eq!(arbiter.on_key_down("v"), HotkeyKeyDecision::PassThrough);
    }

    #[test]
    fn hotkey_held_releases_immediately_when_user_types_another_actionable_key() {
        let mut arbiter = WindowInputArbiter::new();
        assert!(arbiter.arm_hotkey_hold("Alt+V"));
        assert_eq!(
            arbiter.on_key_down("a"),
            HotkeyKeyDecision::ReleasedAndFocusSearch
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());
    }

    #[test]
    fn text_input_shield_blocks_drag_and_recovers_after_outside_window_release() {
        let mut arbiter = WindowInputArbiter::new();

        arbiter.on_text_input_mouse_down();
        assert_eq!(arbiter.phase(), WindowInputPhase::TextInputShielded);
        assert!(!arbiter.is_blind_dragging());
        assert!(!arbiter.was_blind_drag_consumed());

        let decision = arbiter.on_pointer_move(true, 150.0, 20.0, Some((600, 120)));
        assert_eq!(decision, BlindDragMoveDecision::Idle);
        assert_eq!(arbiter.phase(), WindowInputPhase::TextInputShielded);
        assert!(!arbiter.was_blind_drag_consumed());

        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 40.0,
            window_y: 120.0,
            screen_cursor: Some((500, 300)),
            visual_origin: Some((460, 180)),
            scale_factor: 1.0,
        });
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragArmed);

        let moved = arbiter.on_pointer_move(true, 50.0, 120.0, Some((510, 300)));
        assert_eq!(
            moved,
            BlindDragMoveDecision::MoveVisualTo { x: 470, y: 180 }
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragging);
        assert!(arbiter.is_blind_dragging());
        assert!(arbiter.was_blind_drag_consumed());

        arbiter.on_text_input_mouse_down();
        assert_eq!(arbiter.phase(), WindowInputPhase::TextInputShielded);
        let idle = arbiter.on_pointer_move(false, 20.0, 20.0, Some((480, 200)));
        assert_eq!(idle, BlindDragMoveDecision::Idle);
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
    }

    #[test]
    fn blind_drag_threshold_scales_with_dpi_and_consumes_click_only_past_threshold() {
        assert_eq!(blind_drag_threshold_sq_phys(1.0), 36);
        assert_eq!(blind_drag_threshold_sq_phys(1.5), 81);
        assert_eq!(blind_drag_threshold_sq_phys(2.0), 144);

        let mut arbiter = WindowInputArbiter::new();

        // At 200% DPI (12px physical threshold), 10px physical jitter must NOT trigger drag.
        arbiter.on_interactive_mouse_down();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 100.0,
            window_y: 100.0,
            screen_cursor: Some((500, 500)),
            visual_origin: Some((400, 400)),
            scale_factor: 2.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 105.0, 100.0, Some((510, 500))),
            BlindDragMoveDecision::Idle
        );
        assert!(!arbiter.is_blind_dragging());
        assert!(!arbiter.was_blind_drag_consumed());
        assert!(!arbiter.on_pointer_up());
        assert!(!arbiter.was_blind_drag_consumed());

        // Reaching 12px physical @200% DPI promotes into BlindDragging and consumes click.
        arbiter.on_interactive_mouse_down();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 100.0,
            window_y: 100.0,
            screen_cursor: Some((500, 500)),
            visual_origin: Some((400, 400)),
            scale_factor: 2.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 106.0, 100.0, Some((512, 500))),
            BlindDragMoveDecision::MoveVisualTo { x: 412, y: 400 }
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragging);
        assert!(arbiter.is_blind_dragging());
        assert!(arbiter.was_blind_drag_consumed());

        assert!(arbiter.on_pointer_up());
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(!arbiter.is_blind_dragging());
        assert!(arbiter.was_blind_drag_consumed());

        arbiter.on_interactive_mouse_down();
        assert!(!arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn blind_drag_falls_back_to_native_move_when_screen_coords_unavailable() {
        let mut arbiter = WindowInputArbiter::new();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 10.0,
            window_y: 10.0,
            screen_cursor: None,
            visual_origin: None,
            scale_factor: 1.5,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 14.0, 13.0, None),
            BlindDragMoveDecision::Idle
        );
        assert_eq!(
            arbiter.on_pointer_move(true, 16.0, 10.0, None),
            BlindDragMoveDecision::StartNativeDrag
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn pointer_move_without_prior_mouse_down_never_hijacks_window_drag() {
        let mut arbiter = WindowInputArbiter::new();
        // Dragging from another window into ClipboardX with left button held must stay Idle.
        assert_eq!(
            arbiter.on_pointer_move(true, 20.0, 30.0, Some((200, 300))),
            BlindDragMoveDecision::Idle
        );
        assert_eq!(
            arbiter.on_pointer_move(true, 80.0, 90.0, Some((260, 360))),
            BlindDragMoveDecision::Idle
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(!arbiter.is_blind_dragging());
        assert!(!arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn fresh_mouse_down_converges_stale_blind_dragging_after_outside_release() {
        let mut arbiter = WindowInputArbiter::new();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 20.0,
            window_y: 20.0,
            screen_cursor: Some((200, 200)),
            visual_origin: Some((180, 180)),
            scale_factor: 1.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 30.0, 20.0, Some((210, 200))),
            BlindDragMoveDecision::MoveVisualTo { x: 190, y: 180 }
        );
        assert!(arbiter.is_blind_dragging());

        // Mouse released outside window and user clicks back inside before 32ms poll runs.
        arbiter.on_interactive_mouse_down();
        assert!(!arbiter.is_blind_dragging());
        assert!(!arbiter.was_blind_drag_consumed());
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
    }

    #[test]
    fn compound_hotkey_hold_and_blind_drag_preserves_hotkey_guard_until_physical_release() {
        let mut arbiter = WindowInputArbiter::new();
        assert!(arbiter.arm_hotkey_hold("Alt+V"));

        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 50.0,
            window_y: 50.0,
            screen_cursor: Some((300, 300)),
            visual_origin: Some((250, 250)),
            scale_factor: 1.0,
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 60.0, 50.0, Some((310, 300))),
            BlindDragMoveDecision::MoveVisualTo { x: 260, y: 250 }
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragging);
        assert!(!arbiter.allows_search_focus());

        assert!(arbiter.on_pointer_up());
        assert_eq!(
            arbiter.phase(),
            WindowInputPhase::HotkeyHeld {
                main_key: "v".to_owned(),
            }
        );
        assert!(!arbiter.allows_search_focus());
        assert_eq!(arbiter.on_key_down("v"), HotkeyKeyDecision::SwallowRepeat);

        arbiter.on_window_hidden_or_standby();
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());
        assert!(!arbiter.was_blind_drag_consumed());
    }
}
