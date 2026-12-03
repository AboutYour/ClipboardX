//! Single Source of Truth (SSOT) explicit window input & focus arbitration state machine.
//!
//! Unifies hotkey hold protection (preventing auto-repeat leakage such as `vvvvvv` into the
//! search box when releasing `Alt` before `V`), text-input drag shielding, and borderless
//! window blind-drag thresholding (`>= 4px`) into one deterministic, unit-testable state machine.

/// Minimum pointer travel distance in pixels required to promote an armed press into a blind drag.
pub const BLIND_DRAG_THRESHOLD_PX: f32 = 4.0;
/// Squared physical pixel threshold (`4^2 = 16`) for integer screen-space cursor deltas.
pub const BLIND_DRAG_THRESHOLD_SQ_I32: i32 = 16;
/// Squared logical pixel threshold (`4.0^2 = 16.0`) for window-local fallback deltas.
pub const BLIND_DRAG_THRESHOLD_SQ_F32: f32 = 16.0;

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
    /// Pointer left-button press started on a draggable window surface, below the `4px` drag threshold.
    BlindDragArmed,
    /// Pointer travel reached `>= 4px`; the borderless window is actively being dragged and
    /// hover previews, blur collapse, and click activation are suppressed.
    BlindDragging,
}

/// Pointer press origin snapshot decoupled from UI toolkit types.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlindDragOrigin {
    pub window_x: f32,
    pub window_y: f32,
    pub screen_cursor: Option<(i32, i32)>,
    pub visual_origin: Option<(i32, i32)>,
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

    /// Returns `true` when the latest press-move-release cycle was consumed by a blind drag (`>= 4px`),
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
    /// Prevents text-selection drags from initiating window movement and clears stale drag consumption.
    pub fn on_text_input_mouse_down(&mut self) {
        self.pointer = PointerGesture::TextInputShielded;
        self.last_drag_consumed = false;
    }

    /// Resets click-consumption guard on a fresh left-button press inside an interactive control
    /// (list row, filter tab, toolbar pill, capsule). Also clears any stale `TextInputShielded`
    /// left behind when a previous text selection ended outside the window.
    pub fn on_interactive_mouse_down(&mut self) {
        if matches!(self.pointer, PointerGesture::TextInputShielded) {
            self.pointer = PointerGesture::Idle;
        }
        self.last_drag_consumed = false;
    }

    /// Arms a fresh potential blind drag when a non-shielded left-button press reaches the outer shell.
    /// Always overrides any stale `TextInputShielded` state (e.g. if a text-box drag was released outside).
    pub fn on_shell_mouse_down(&mut self, origin: BlindDragOrigin) {
        self.pointer = PointerGesture::BlindDragArmed(origin);
        self.last_drag_consumed = false;
    }

    /// Evaluates pointer movement and decides whether to stay idle, move the window visually,
    /// or fall back to native OS window drag.
    pub fn on_pointer_move(
        &mut self,
        left_button_pressed: bool,
        window_x: f32,
        window_y: f32,
        current_screen_cursor: Option<(i32, i32)>,
        current_visual_origin: Option<(i32, i32)>,
    ) -> BlindDragMoveDecision {
        if !left_button_pressed {
            self.pointer = PointerGesture::Idle;
            return BlindDragMoveDecision::Idle;
        }

        if matches!(self.pointer, PointerGesture::TextInputShielded) {
            return BlindDragMoveDecision::Idle;
        }

        if matches!(self.pointer, PointerGesture::Idle) {
            self.pointer = PointerGesture::BlindDragArmed(BlindDragOrigin {
                window_x,
                window_y,
                screen_cursor: current_screen_cursor,
                visual_origin: current_visual_origin,
            });
            self.last_drag_consumed = false;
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
            let dragging = already_dragging || (dx * dx + dy * dy) >= BLIND_DRAG_THRESHOLD_SQ_I32;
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

        // Alt+V pressed to wake panel while user keeps holding V (and even lifts Alt first).
        assert!(arbiter.arm_hotkey_hold("Alt+V"));
        assert_eq!(
            arbiter.phase(),
            WindowInputPhase::HotkeyHeld {
                main_key: "v".to_owned(),
            }
        );
        assert!(!arbiter.allows_search_focus());
        assert!(arbiter.is_hotkey_held());

        // Modifier key event does not prematurely drop the guard.
        assert_eq!(arbiter.on_key_down("alt"), HotkeyKeyDecision::PassThrough);
        assert!(!arbiter.allows_search_focus());

        // OS starts auto-repeating bare 'v'/'V' after Alt is lifted before V: all swallowed.
        assert_eq!(arbiter.on_key_down("v"), HotkeyKeyDecision::SwallowRepeat);
        assert_eq!(arbiter.on_key_down("V"), HotkeyKeyDecision::SwallowRepeat);
        assert!(!arbiter.allows_search_focus());

        // Physical key still held -> poll keeps guard armed.
        assert!(!arbiter.on_hotkey_physical_poll(true));
        assert!(!arbiter.allows_search_focus());

        // Physical key V released -> transitions cleanly to Idle and requests search focus once.
        assert!(arbiter.on_hotkey_physical_poll(false));
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());
        assert!(!arbiter.is_hotkey_held());

        // Subsequent polls are idempotent and do not re-trigger focus.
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

        // Press inside search input shield -> enter TextInputShielded.
        arbiter.on_text_input_mouse_down();
        assert_eq!(arbiter.phase(), WindowInputPhase::TextInputShielded);
        assert!(!arbiter.is_blind_dragging());
        assert!(!arbiter.was_blind_drag_consumed());

        // Dragging 120px to select text must never trigger window movement.
        let decision =
            arbiter.on_pointer_move(true, 150.0, 20.0, Some((600, 120)), Some((450, 80)));
        assert_eq!(decision, BlindDragMoveDecision::Idle);
        assert_eq!(arbiter.phase(), WindowInputPhase::TextInputShielded);
        assert!(!arbiter.was_blind_drag_consumed());

        // Suppose user releases mouse OUTSIDE the window (no on_pointer_up received),
        // then presses on a non-input region of the outer shell: stale shield must clear cleanly.
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 40.0,
            window_y: 120.0,
            screen_cursor: Some((500, 300)),
            visual_origin: Some((460, 180)),
        });
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragArmed);

        // Moving 10px now promotes cleanly into BlindDragging.
        let moved = arbiter.on_pointer_move(true, 50.0, 120.0, Some((510, 300)), Some((460, 180)));
        assert_eq!(
            moved,
            BlindDragMoveDecision::MoveVisualTo { x: 470, y: 180 }
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragging);
        assert!(arbiter.is_blind_dragging());
        assert!(arbiter.was_blind_drag_consumed());

        // Also verify recovery when moving back over window with left button already released.
        arbiter.on_text_input_mouse_down();
        assert_eq!(arbiter.phase(), WindowInputPhase::TextInputShielded);
        let idle = arbiter.on_pointer_move(false, 20.0, 20.0, Some((480, 200)), Some((460, 180)));
        assert_eq!(idle, BlindDragMoveDecision::Idle);
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
    }

    #[test]
    fn blind_drag_sub_threshold_preserves_click_and_4px_drag_consumes_click() {
        let mut arbiter = WindowInputArbiter::new();

        // Sub-4px click (< 4px): does not drag and does not consume click activation.
        arbiter.on_interactive_mouse_down();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 100.0,
            window_y: 100.0,
            screen_cursor: Some((500, 500)),
            visual_origin: Some((400, 400)),
        });
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragArmed);

        // Delta (3, 2) => 3^2 + 2^2 = 13 < 16 -> still armed, not dragging.
        assert_eq!(
            arbiter.on_pointer_move(true, 103.0, 102.0, Some((503, 502)), Some((400, 400))),
            BlindDragMoveDecision::Idle
        );
        assert!(!arbiter.is_blind_dragging());
        assert!(!arbiter.was_blind_drag_consumed());
        assert!(!arbiter.on_pointer_up());
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(!arbiter.was_blind_drag_consumed());

        // Threshold drag (>= 4px): promotes to BlindDragging and consumes click through release.
        arbiter.on_interactive_mouse_down();
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 100.0,
            window_y: 100.0,
            screen_cursor: Some((500, 500)),
            visual_origin: Some((400, 400)),
        });
        // Delta (4, 0) => 16 >= 16 -> exact boundary triggers drag.
        assert_eq!(
            arbiter.on_pointer_move(true, 104.0, 100.0, Some((504, 500)), Some((400, 400))),
            BlindDragMoveDecision::MoveVisualTo { x: 404, y: 400 }
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragging);
        assert!(arbiter.is_blind_dragging());
        assert!(arbiter.was_blind_drag_consumed());

        // Pointer release exits BlindDragging but preserves consumed flag for click listeners.
        assert!(arbiter.on_pointer_up());
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(!arbiter.is_blind_dragging());
        assert!(arbiter.was_blind_drag_consumed());

        // Next fresh press clears consumed flag.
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
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 12.0, 12.0, None, None),
            BlindDragMoveDecision::Idle
        );
        assert_eq!(
            arbiter.on_pointer_move(true, 14.0, 10.0, None, None),
            BlindDragMoveDecision::StartNativeDrag
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn compound_hotkey_hold_and_blind_drag_preserves_hotkey_guard_until_physical_release() {
        let mut arbiter = WindowInputArbiter::new();
        assert!(arbiter.arm_hotkey_hold("Alt+V"));

        // User drags window while still holding V.
        arbiter.on_shell_mouse_down(BlindDragOrigin {
            window_x: 50.0,
            window_y: 50.0,
            screen_cursor: Some((300, 300)),
            visual_origin: Some((250, 250)),
        });
        assert_eq!(
            arbiter.on_pointer_move(true, 60.0, 50.0, Some((310, 300)), Some((250, 250))),
            BlindDragMoveDecision::MoveVisualTo { x: 260, y: 250 }
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragging);
        assert!(!arbiter.allows_search_focus());

        // Releasing mouse returns to HotkeyHeld (not Idle!) because V is still held.
        assert!(arbiter.on_pointer_up());
        assert_eq!(
            arbiter.phase(),
            WindowInputPhase::HotkeyHeld {
                main_key: "v".to_owned(),
            }
        );
        assert!(!arbiter.allows_search_focus());
        assert_eq!(arbiter.on_key_down("v"), HotkeyKeyDecision::SwallowRepeat);

        // Hiding or collapsing resets all transient guards cleanly.
        arbiter.on_window_hidden_or_standby();
        assert_eq!(arbiter.phase(), WindowInputPhase::Idle);
        assert!(arbiter.allows_search_focus());
        assert!(!arbiter.was_blind_drag_consumed());
    }

    #[test]
    fn lazy_arms_drag_on_move_when_child_swallowed_mouse_down() {
        let mut arbiter = WindowInputArbiter::new();
        // First move with left button pressed lazily captures origin.
        assert_eq!(
            arbiter.on_pointer_move(true, 20.0, 30.0, Some((200, 300)), Some((180, 270))),
            BlindDragMoveDecision::Idle
        );
        assert_eq!(arbiter.phase(), WindowInputPhase::BlindDragArmed);
        // Subsequent move >= 4px activates blind dragging.
        assert_eq!(
            arbiter.on_pointer_move(true, 25.0, 30.0, Some((205, 300)), Some((180, 270))),
            BlindDragMoveDecision::MoveVisualTo { x: 185, y: 270 }
        );
        assert!(arbiter.is_blind_dragging());
    }
}
