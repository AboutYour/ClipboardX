pub mod capsule;
pub mod dock;
pub mod hover_aim;
pub mod hover_preview_popup;
pub mod pin_sticker;
pub mod policy;
pub mod spring;
pub mod tray_menu;

pub use policy::window_shadow_margin;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Armed exclusively while the user is actively dragging one of the 8 border/corner resize
/// handles so programmatic mode transitions (slim <-> dual, settings, capsule) can never corrupt
/// persisted custom widths/heights, and user resizes never stall behind stale async `Task` slots.
static USER_RESIZE_ARMED: AtomicBool = AtomicBool::new(false);

use clipboardx_model::{
    AppConfig, CapsuleExpandTrigger, ClipItemId, ClipKind, HotkeyEventKind, LayoutSpec,
    PlatformBridge, SettingsTab, SmartSubtype, WindowBlurBehavior, WindowPopupPosition,
};
use clipboardx_platform::hotkey::TriggerOutcome;
use clipboardx_platform::{
    HoverPopupPlacement, TrayAction, WindowResizeEdge, all_monitor_work_areas,
    apply_own_window_visual_bounds, begin_atomic_window_transition, bring_own_window_to_front,
    cleanup_stale_temp_drag_pngs, configure_custom_shadow_window, configure_transient_popup_window,
    cursor_monitor_work_area, cursor_screen_pos, cursor_screen_y, flush_own_window_paint,
    foreground_caret_screen_rect, hide_hover_preview_popup, is_any_mouse_button_down,
    is_cursor_over_hover_preview, is_cursor_over_own_window, is_hotkey_any_key_held,
    is_hotkey_main_key_held, is_left_mouse_button_down, is_own_process_foreground,
    monitor_work_area_at, move_own_window_visual_to, own_window_monitor_work_area,
    own_window_visual_origin, own_window_visual_rect, position_hover_preview_popup,
    predict_clamped_visual_origin, register_hover_preview_hwnd, register_tray_popup_hwnd,
    remember_own_window_hwnd, reset_hover_preview_popup_hwnd, reset_transient_popup_hwnd,
    resize_own_window_clamped, set_own_window_topmost, trim_process_working_set,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext, AsyncApp, Bounds, Context, CursorStyle, Entity,
    Image, MouseButton, Render, ResizeEdge, Task, WeakEntity, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, div, point, px, size,
};

use crate::history::preview::PreparedPreview;
use crate::history::{
    DrawerTransitionVisual, HistoryPanel, HoverPreviewRequest, HoverPreviewTarget, PanelRequest,
    load_data_uri_image,
};
use crate::icons::{
    BlindDragTracker, arm_hotkey_hold, is_blind_dragging, is_hotkey_held,
    poll_hotkey_physical_release, reset_blind_drag_click_guard, reset_window_input_arbiter,
};
use crate::settings::SettingsView;
use crate::shell::capsule::{
    CAPSULE_IDLE_HEIGHT, CAPSULE_IDLE_WIDTH, CAPSULE_PULSE_MS, capsule_liquid_glass_style,
    render_idle_mini_capsule,
};
use crate::shell::dock::{
    CapsulePlacement, DragVelocityTracker, ScreenRect, compute_capsule_collapse_plan,
    compute_capsule_snap_after_drag_with_velocity, compute_panel_bounds_from_capsule,
    snap_to_physical_px, update_placement_after_panel_drag,
};
use crate::shell::hover_aim::{HoverAimTracker, HoverCardRect};
use crate::shell::hover_preview_popup::{
    HOVER_CARD_GAP, HOVER_CARD_RADIUS, HOVER_POPUP_CANVAS_HEIGHT, HOVER_POPUP_CANVAS_WIDTH,
    HoverPreviewPopupView, HoverPreviewSpec, compute_spec_geometry_with_height,
};
use crate::shell::pin_sticker::{
    PinStickerPayload, PinStickerView, compute_pin_base_size, next_cascade_offset,
    pin_window_total_size,
};
use crate::shell::spring::{SpringConfig, SpringState};
use crate::shell::tray_menu::{TRAY_MENU_HEIGHT, TRAY_MENU_WIDTH, TrayMenuView};
use crate::state::{AppRuntime, UiEvent, release_gpu_image};
use crate::theme::{
    MotionSpec, ThemePalette, ThemeSignature, ease_out_expo_cubic, lerp_f32, spring_overshoot,
    sync_component_theme,
};

const DOCK_MARGIN_LOGICAL: f32 = 12.0;
const CAPSULE_DOCK_MARGIN_LOGICAL: f32 = 10.0;
const CAPSULE_SNAP_THRESHOLD_LOGICAL: f32 = 42.0;
const CAPSULE_OVERHANG_ALLOWANCE_LOGICAL: f32 = 16.0;
const CAPSULE_IDLE_RADIUS: f32 = CAPSULE_IDLE_WIDTH * 0.5;
const CAPSULE_LEAVE_COLLAPSE_MS: u64 = 650;
const HOVER_OPEN_DEBOUNCE_MS: u64 = 110;
const HOVER_SCRUB_COALESCE_MS: u64 = 20;
const HOVER_BRIDGE_GRACE_MS: u64 = 140;
/// Tier-1 standby reclamation threshold (`10s` quiet capsule/tray): clears lazy settings view,
/// `item_cache` parsed previews, and text buffers.
const IDLE_LIGHT_RECLAIM_SECS: u64 = 10;
/// Tier-2 deep standby reclamation threshold (`60s` quiet capsule/tray): destroys hidden hover
/// preview HWND swapchain, releases all GPU thumbnail textures, shrinks SQLite memory & OS working set.
const IDLE_DEEP_RECLAIM_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePage {
    History,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FloatingStage {
    FullPanel,
    MiniCapsuleIdle,
}

/// Deferred native HWND action executed atomically when a closing `ShellMorphAnim` reaches `1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum MorphCompletion {
    None,
    /// Shrinks the native HWND to `(capsule_w, capsule_h)` at `target_vis_origin` and plays the
    /// landing settle bounce.
    ShrinkToCapsuleIdle {
        target_vis_origin: Option<(i32, i32)>,
        capsule_w: f32,
        capsule_h: f32,
    },
    /// Shrinks the native HWND to `(target_width, target_height)` at `target_origin` after a
    /// zero-reflow pure-GPU shell morph (covering `Dual -> Slim`, `Settings -> Slim`, and the
    /// edge case where a user widened slim beyond dual and toggles to dual).
    ShrinkToPanel {
        target_origin: Option<(i32, i32)>,
        target_width: f32,
        target_height: f32,
        apply_slim: Option<bool>,
    },
}

/// Unified zero-reflow pure-GPU morph transition (`x`, `y`, `width`, `height`, `radius`, `opacity`)
/// shared across all window transitions:
/// - Capsule (`38x58`) <-> Full slim (`328x420`) / dual-pane (`680x420`) panel (`220ms`)
/// - Slim <-> Dual-pane drawer toggle (`328x420 <-> 680x420`, `180ms`)
/// - Slim <-> Settings width transition (`328x420 <-> 680x420`, `180ms`)
///
/// Interpolating exact local `(from_x, from_y) -> (to_x, to_y)` offsets guarantees `0.0px` physical
/// screen-coordinate discontinuity whether the capsule or panel is docked at a screen edge, partially
/// clamped near a boundary, or floating freely in the middle of the desktop.
/// Continuous slim <-> dual drawer interpolation parameters carried by `ShellMorphAnim`.
#[derive(Debug, Clone, Copy)]
struct FluidDrawerSpec {
    from_open: f32,
    to_open: f32,
    slim_w: f32,
    dual_w: f32,
}

#[derive(Debug, Clone, Copy)]
struct ShellMorphAnim {
    from_x: f32,
    from_y: f32,
    from_w: f32,
    from_h: f32,
    from_r: f32,
    to_x: f32,
    to_y: f32,
    to_w: f32,
    to_h: f32,
    to_r: f32,
    inner_w: f32,
    inner_h: f32,
    fade_content: bool,
    /// When `Some`, drives continuous fluid slim <-> dual drawer layout inside `HistoryPanel`
    /// instead of hard-clipping a fixed-width dual layout.
    fluid_drawer: Option<FluidDrawerSpec>,
    /// When `true`, pins `sample()` strictly at progress `0.0` while an atomic freeze-curtain
    /// `SetWindowPos` + `WM_PAINT` pre-renders the first frame, preventing any elapsed-time jump
    /// prior to revealing the newly sized swapchain.
    hold_at_start: bool,
    glide_window: Option<((i32, i32), (i32, i32))>,
    completion: MorphCompletion,
    /// Optional critically damped second-order spring driving normalized progress `0.0 -> 1.0`
    /// with exact real-time velocity inheritance on mid-flight slim <-> dual drawer reversals.
    spring: Option<SpringState>,
    last_step_at: Instant,
    started_at: Instant,
    duration_ms: f32,
}

impl ShellMorphAnim {
    fn raw_progress(&self, now: Instant) -> f32 {
        if self.hold_at_start {
            return 0.0;
        }
        (now.saturating_duration_since(self.started_at).as_secs_f32() * 1000.0 / self.duration_ms)
            .clamp(0.0, 1.0)
    }

    fn is_closing_to_idle(&self) -> bool {
        matches!(self.completion, MorphCompletion::ShrinkToCapsuleIdle { .. })
    }

    /// Evaluates the current spring velocity (in normalized progress units/sec) for seamless
    /// momentum inheritance when reversing an in-flight drawer transition.
    fn current_velocity(&self, now: Instant) -> f32 {
        if self.hold_at_start {
            return 0.0;
        }
        if let Some(mut spring) = self.spring {
            let dt = now
                .saturating_duration_since(self.last_step_at)
                .as_secs_f32();
            if dt > 0.0 {
                spring.step(dt);
            }
            return spring.velocity;
        }
        0.0
    }

    /// Advances the optional physical spring in-place up to `now` and returns the sampled frame.
    fn advance(&mut self, now: Instant) -> (f32, f32, f32, f32, f32, f32, bool) {
        if self.hold_at_start {
            self.last_step_at = now;
            return (
                self.from_x,
                self.from_y,
                self.from_w,
                self.from_h,
                self.from_r,
                0.0,
                false,
            );
        }
        if let Some(spring) = self.spring.as_mut() {
            let dt = now
                .saturating_duration_since(self.last_step_at)
                .as_secs_f32();
            self.last_step_at = now;
            let p = spring.step(dt).clamp(0.0, 1.0);
            let done = spring.is_settled()
                || now.saturating_duration_since(self.started_at).as_secs_f32() >= 1.2;
            return (
                lerp_f32(self.from_x, self.to_x, p),
                lerp_f32(self.from_y, self.to_y, p),
                lerp_f32(self.from_w, self.to_w, p),
                lerp_f32(self.from_h, self.to_h, p),
                lerp_f32(self.from_r, self.to_r, p),
                p,
                done,
            );
        }
        self.sample(now)
    }

    fn sample(&self, now: Instant) -> (f32, f32, f32, f32, f32, f32, bool) {
        if self.hold_at_start {
            return (
                self.from_x,
                self.from_y,
                self.from_w,
                self.from_h,
                self.from_r,
                0.0,
                false,
            );
        }
        if let Some(mut spring) = self.spring {
            let dt = now
                .saturating_duration_since(self.last_step_at)
                .as_secs_f32();
            let p = if dt > 0.0 {
                spring.step(dt).clamp(0.0, 1.0)
            } else {
                spring.position.clamp(0.0, 1.0)
            };
            let done = spring.is_settled()
                || now.saturating_duration_since(self.started_at).as_secs_f32() >= 1.2;
            return (
                lerp_f32(self.from_x, self.to_x, p),
                lerp_f32(self.from_y, self.to_y, p),
                lerp_f32(self.from_w, self.to_w, p),
                lerp_f32(self.from_h, self.to_h, p),
                lerp_f32(self.from_r, self.to_r, p),
                p,
                done,
            );
        }
        let raw = self.raw_progress(now);
        let p = ease_out_expo_cubic(raw);
        (
            lerp_f32(self.from_x, self.to_x, p),
            lerp_f32(self.from_y, self.to_y, p),
            lerp_f32(self.from_w, self.to_w, p),
            lerp_f32(self.from_h, self.to_h, p),
            lerp_f32(self.from_r, self.to_r, p),
            p,
            raw >= 1.0,
        )
    }

    fn sample_drawer_visual(&self, now: Instant) -> Option<DrawerTransitionVisual> {
        let spec = self.fluid_drawer?;
        let (_, _, cur_w, _, _, p, _) = self.sample(now);
        Some(DrawerTransitionVisual {
            open: lerp_f32(spec.from_open, spec.to_open, p).clamp(0.0, 1.0),
            current_w: cur_w,
            slim_w: spec.slim_w,
            dual_w: spec.dual_w,
        })
    }
}

/// Input parameters for resolving main panel invocation coordinates across monitor layouts.
pub(crate) struct PopupPositionInput<'a> {
    pub mode: WindowPopupPosition,
    pub phys_w: i32,
    pub phys_h: i32,
    pub margin: i32,
    pub cursor_pos: Option<(i32, i32)>,
    pub cursor_work_area: Option<(i32, i32, i32, i32)>,
    pub caret_rect: Option<(i32, i32, i32, i32)>,
    pub caret_work_area: Option<(i32, i32, i32, i32)>,
    pub remembered_origin: Option<(i32, i32)>,
    pub fallback_work_area: Option<(i32, i32, i32, i32)>,
    pub all_work_areas: &'a [(i32, i32, i32, i32)],
}

/// Computes target physical visual `(x, y)` origin for invoking the main panel according to
/// the user's `WindowPopupPosition` setting (`AutoEdge` / `FollowCursor` / `FollowCaret` /
/// `RememberLast`), always clamped strictly inside an active online monitor work area.
pub(crate) fn compute_popup_visual_origin(input: PopupPositionInput<'_>) -> Option<(i32, i32)> {
    let PopupPositionInput {
        mode,
        phys_w,
        phys_h,
        margin,
        cursor_pos,
        cursor_work_area,
        caret_rect,
        caret_work_area,
        remembered_origin,
        fallback_work_area,
        all_work_areas,
    } = input;
    let work = cursor_work_area
        .or(fallback_work_area)
        .or_else(|| all_work_areas.first().copied())?;
    let (wl, wt, wr, wb) = work;
    let min_x = wl + margin;
    let max_x = (wr - phys_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - phys_h - margin).max(min_y);

    let follow_cursor_or_center = || {
        if let Some((cx, cy)) = cursor_pos {
            let offset = (margin.max(8) + 6).min(24);
            let x = (cx + offset).clamp(min_x, max_x);
            let y = (cy + offset).clamp(min_y, max_y);
            (x, y)
        } else {
            let x = (wl + (wr - wl - phys_w) / 2).clamp(min_x, max_x);
            let y = (wt + (wb - wt - phys_h) / 2).clamp(min_y, max_y);
            (x, y)
        }
    };

    match mode {
        WindowPopupPosition::AutoEdge => {
            let x = max_x;
            let y = (wt + (wb - wt - phys_h) / 2).clamp(min_y, max_y);
            Some((x, y))
        }
        WindowPopupPosition::FollowCursor => Some(follow_cursor_or_center()),
        WindowPopupPosition::FollowCaret => {
            if let Some((cl, ct, _cr, cb)) = caret_rect {
                let (cwl, cwt, cwr, cwb) = caret_work_area.unwrap_or(work);
                let cmin_x = cwl + margin;
                let cmax_x = (cwr - phys_w - margin).max(cmin_x);
                let cmin_y = cwt + margin;
                let cmax_y = (cwb - phys_h - margin).max(cmin_y);
                let gap = (margin / 2).clamp(6, 14);
                let x = cl.clamp(cmin_x, cmax_x);
                // Prefer opening directly below the caret; flip cleanly above when bottom room is insufficient.
                let y = if cb + gap + phys_h <= cwb - margin {
                    (cb + gap).clamp(cmin_y, cmax_y)
                } else if ct - gap - phys_h >= cwt + margin {
                    (ct - gap - phys_h).clamp(cmin_y, cmax_y)
                } else {
                    (cb + gap).clamp(cmin_y, cmax_y)
                };
                Some((x, y))
            } else {
                // Gracefully degrade to pointer position for custom-drawn editors without native caret APIs.
                Some(follow_cursor_or_center())
            }
        }
        WindowPopupPosition::RememberLast => {
            if let Some((rx, ry)) = remembered_origin {
                if !all_work_areas.is_empty() {
                    // Multi-monitor hot-unplug guard: verify remembered origin still intersects an online monitor.
                    let matched_monitor =
                        all_work_areas.iter().copied().find(|&(ml, mt, mr, mb)| {
                            let pad = 48;
                            rx + phys_w > ml + pad
                                && rx < mr - pad
                                && ry + phys_h > mt + pad
                                && ry < mb - pad
                        });
                    if let Some((ml, mt, mr, mb)) = matched_monitor {
                        let mmin_x = ml + margin;
                        let mmax_x = (mr - phys_w - margin).max(mmin_x);
                        let mmin_y = mt + margin;
                        let mmax_y = (mb - phys_h - margin).max(mmin_y);
                        Some((rx.clamp(mmin_x, mmax_x), ry.clamp(mmin_y, mmax_y)))
                    } else {
                        // Remembered monitor was unplugged: safely recenter on the active monitor.
                        let x = (wl + (wr - wl - phys_w) / 2).clamp(min_x, max_x);
                        let y = (wt + (wb - wt - phys_h) / 2).clamp(min_y, max_y);
                        Some((x, y))
                    }
                } else if let Some((fwl, fwt, fwr, fwb)) = fallback_work_area
                    && rx >= fwl - phys_w / 2
                    && rx <= fwr
                    && ry >= fwt - phys_h / 2
                    && ry <= fwb
                {
                    let fmin_x = fwl + margin;
                    let fmax_x = (fwr - phys_w - margin).max(fmin_x);
                    let fmin_y = fwt + margin;
                    let fmax_y = (fwb - phys_h - margin).max(fmin_y);
                    Some((rx.clamp(fmin_x, fmax_x), ry.clamp(fmin_y, fmax_y)))
                } else {
                    Some((rx, ry))
                }
            } else {
                let x = (wl + (wr - wl - phys_w) / 2).clamp(min_x, max_x);
                let y = (wt + (wb - wt - phys_h) / 2).clamp(min_y, max_y);
                Some((x, y))
            }
        }
    }
}

/// Estimates DPI scale factor by matching physical monitor work-area width against GPUI logical display width.
fn estimate_display_scale_factor(
    work_area_phys: (i32, i32, i32, i32),
    logical_display_size: Option<(f32, f32)>,
) -> f32 {
    let Some((log_w, log_h)) = logical_display_size else {
        return 1.0;
    };
    if log_w <= 1.0 || log_h <= 1.0 {
        return 1.0;
    }
    let phys_w = (work_area_phys.2 - work_area_phys.0).max(1) as f32;
    let phys_h = (work_area_phys.3 - work_area_phys.1).max(1) as f32;
    // Pick the larger ratio because horizontal/vertical taskbars shrink only one axis of the work area.
    let raw = (phys_w / log_w).max(phys_h / log_h);
    if raw.is_finite() {
        raw.clamp(1.0, 4.0)
    } else {
        1.0
    }
}

/// Pre-computes logical `Bounds<Pixels>` for opening the main floating panel directly at its
/// target popup origin (eliminating the first-frame centered white flash before `SetWindowPos`).
fn compute_initial_popup_window_bounds(
    visual_size: (f32, f32),
    scale: f32,
    input: PopupPositionInput<'_>,
) -> Option<Bounds<gpui_kit::Pixels>> {
    let (visual_w, visual_h) = visual_size;
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let (px_x, px_y) = compute_popup_visual_origin(input)?;
    let pad = window_shadow_margin() * 2.0;
    let origin_x = px_x as f32 / scale - window_shadow_margin();
    let origin_y = px_y as f32 / scale - window_shadow_margin();
    Some(Bounds::new(
        point(px(origin_x), px(origin_y)),
        size(px(visual_w + pad), px(visual_h + pad)),
    ))
}

type ScreenRectI32 = (i32, i32, i32, i32);

/// Resolves live caret screen rect and its containing monitor work area when `FollowCaret` is active.
fn capture_caret_context(
    mode: WindowPopupPosition,
) -> (Option<ScreenRectI32>, Option<ScreenRectI32>) {
    if mode != WindowPopupPosition::FollowCaret {
        return (None, None);
    }
    let caret = foreground_caret_screen_rect();
    let work = caret.and_then(|(cl, ct, cr, cb)| {
        let cx = cl + (cr - cl) / 2;
        let cy = ct + (cb - ct) / 2;
        monitor_work_area_at(cx, cy)
    });
    (caret, work)
}

/// Pre-computes logical `Bounds<Pixels>` for opening the custom tray context menu directly beside
/// the tray anchor instead of flashing centered on screen before repositioning.
fn compute_initial_tray_menu_bounds(
    anchor_x: i32,
    anchor_y: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    scale: f32,
) -> Option<Bounds<gpui_kit::Pixels>> {
    let (wl, wt, wr, wb) = work_area?;
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let phys_w = (TRAY_MENU_WIDTH * scale).round() as i32;
    let phys_h = (TRAY_MENU_HEIGHT * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;
    let min_x = wl + margin;
    let max_x = (wr - phys_w - margin).max(min_x);
    let min_y = wt + margin;
    let max_y = (wb - phys_h - margin).max(min_y);
    let vis_x = (anchor_x - phys_w / 2).clamp(min_x, max_x);
    let vis_y = if anchor_y - phys_h - margin >= min_y {
        anchor_y - phys_h - margin
    } else {
        (anchor_y + margin).clamp(min_y, max_y)
    };
    let pad = window_shadow_margin() * 2.0;
    Some(Bounds::new(
        point(
            px(vis_x as f32 / scale - window_shadow_margin()),
            px(vis_y as f32 / scale - window_shadow_margin()),
        ),
        size(px(TRAY_MENU_WIDTH + pad), px(TRAY_MENU_HEIGHT + pad)),
    ))
}

/// Evaluates whether a focus-blur event should dismiss/collapse the main window.
fn should_dismiss_on_blur(blur_exempt: bool, on_settings: bool) -> bool {
    !blur_exempt && !on_settings
}

/// Gently clamps a desired logical panel height inside the active monitor's physical work area
/// so a tall remembered height never overflows when moving to a smaller secondary screen.
fn clamp_height_to_work_area(
    desired_logical_h: f32,
    work_area_phys: Option<(i32, i32, i32, i32)>,
    scale: f32,
) -> f32 {
    let clamped = AppConfig::clamp_window_height(desired_logical_h);
    let Some((_, wt, _, wb)) = work_area_phys else {
        return clamped;
    };
    let s = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let max_logical_h =
        ((wb - wt) as f32 / s - DOCK_MARGIN_LOGICAL * 2.0).max(AppConfig::WINDOW_HEIGHT_MIN);
    clamped.min(max_logical_h).round()
}

/// Computes the target physical visual `(x, y)` origin when expanding a slim panel (`cur_w`)
/// into a wider dual-pane / settings panel (`target_w`) inside `work_area`.
///
/// Preserves the user's existing edge gap whenever the panel is already tucked within
/// `[0, dock_margin]` of horizontal monitor edges, keeps `y` stationary during horizontal
/// drawer toggles unless completely off-screen, and only shifts `x` left when expanding
/// rightward would cross the effective right margin.
fn compute_drawer_expand_origin(
    pre_origin: (i32, i32),
    cur_w: i32,
    target_w: i32,
    cur_h: i32,
    work_area: Option<(i32, i32, i32, i32)>,
    dock_margin: i32,
) -> (i32, i32) {
    let (pre_x, pre_y) = pre_origin;
    let Some((wl, wt, wr, wb)) = work_area else {
        return (pre_x, pre_y);
    };
    let margin = dock_margin.max(0);
    let eff_left_margin = (pre_x - wl).clamp(0, margin);
    let eff_right_margin = (wr - (pre_x + cur_w)).clamp(0, margin);
    let max_x = (wr - eff_right_margin - target_w).max(wl);
    let min_x = (wl + eff_left_margin).min(max_x);
    let target_x = pre_x.clamp(min_x, max_x);

    // Horizontal drawer toggles do not alter window height, so keep `y` pinned unless the window
    // is practically off-screen vertically (preventing vertical bounce or bottom clipping when the
    // user parked the panel flush with or slightly overlapping the taskbar).
    let target_y = if pre_y + cur_h <= wt + 24 || pre_y >= wb - 24 {
        let max_y = (wb - margin - cur_h).max(wt);
        let min_y = (wt + margin).min(max_y);
        pre_y.clamp(min_y, max_y)
    } else {
        pre_y
    };

    (target_x, target_y)
}

/// Computes the exact target origin `(target_x, target_y)` and local morph offset `(to_x, to_y)`
/// when collapsing a wider panel (`phys_dual_w`) down to a narrower panel (`phys_slim_w`).
fn compute_slim_collapse_target(
    cur_origin: (i32, i32),
    settled_expand_origin: Option<(i32, i32)>,
    pre_expand_origin: Option<(i32, i32)>,
    work_area: Option<(i32, i32, i32, i32)>,
    panel_metrics: (i32, i32, i32, i32),
    scale: f32,
) -> (i32, i32, f32, f32) {
    let (phys_dual_w, phys_slim_w, _phys_h, phys_margin) = panel_metrics;
    let (cur_x, cur_y) = cur_origin;
    let unmoved = settled_expand_origin
        .is_some_and(|(sx, sy)| (cur_x - sx).abs() <= 4 && (cur_y - sy).abs() <= 4);
    let mut tx = match pre_expand_origin {
        Some((px_x, _)) if unmoved => px_x,
        _ => {
            let near_right = work_area
                .is_some_and(|(_, _, wr, _)| wr - (cur_x + phys_dual_w) <= phys_margin + 8);
            if near_right {
                cur_x + (phys_dual_w - phys_slim_w).max(0)
            } else {
                cur_x
            }
        }
    };

    if let Some((wl, _, wr, _)) = work_area {
        let margin = phys_margin.max(0);
        let eff_left_margin = (cur_x - wl).clamp(0, margin);
        let eff_right_margin = (wr - (cur_x + phys_dual_w)).clamp(0, margin);
        let max_x = (wr - eff_right_margin - phys_slim_w).max(wl);
        let min_x = (wl + eff_left_margin).min(max_x);
        tx = tx.clamp(min_x, max_x);
    }

    let max_span_x = (phys_dual_w - phys_slim_w).max(0);
    tx = tx.clamp(cur_x, cur_x + max_span_x);
    let ty = cur_y;

    let inv_scale = 1.0 / scale.max(0.5);
    let to_local_x = (tx - cur_x) as f32 * inv_scale;
    let to_local_y = 0.0;
    (tx, ty, to_local_x, to_local_y)
}

/// Confirms that `AppWorkspaceView::render` has advanced past `baseline_render` (triggering a
/// synchronous `WM_PAINT` first when `trigger_flush` is `true`) so GPUI's `FramePacer` throttling
/// in inactive or low-power states can never capture a pre-final frame or reveal an unpainted
/// resized swapchain beneath the freeze curtain.
///
/// Returns `false` if `geom_gen` changed (transition superseded/cancelled) before completion.
async fn wait_for_render_advance(
    this: &WeakEntity<AppWorkspaceView>,
    win_handle: AnyWindowHandle,
    geom_token: u64,
    baseline_render: u64,
    trigger_flush: bool,
    cx: &mut AsyncApp,
) -> bool {
    if trigger_flush {
        flush_own_window_paint();
    }
    for attempt in 0..8 {
        let mut valid = false;
        let mut advanced = false;
        let _ = this.update(cx, |ws, _| {
            valid = ws.geom_gen == geom_token;
            advanced = ws.render_count != baseline_render;
        });
        if !valid {
            return false;
        }
        if advanced {
            return true;
        }
        let _ = win_handle.update(cx, |_, window, _| {
            window.refresh();
        });
        if attempt > 0 && trigger_flush {
            flush_own_window_paint();
        }
        cx.background_executor()
            .timer(Duration::from_millis(8))
            .await;
    }
    let mut valid = false;
    let _ = this.update(cx, |ws, _| {
        valid = ws.geom_gen == geom_token;
    });
    valid
}

/// Bidirectional main-panel <-> settings page transition (`220ms`).
#[derive(Debug, Clone, Copy)]
struct PageTransition {
    to_settings: bool,
    started_at: Instant,
    duration_ms: f32,
}

impl PageTransition {
    fn raw_progress(&self, now: Instant) -> f32 {
        (now.saturating_duration_since(self.started_at).as_secs_f32() * 1000.0 / self.duration_ms)
            .clamp(0.0, 1.0)
    }

    fn eased_progress(&self, now: Instant) -> f32 {
        ease_out_expo_cubic(self.raw_progress(now))
    }
}

/// Global 280ms theme color cross-fade.
#[derive(Debug, Clone)]
struct ThemeTransition {
    from: ThemePalette,
    to: ThemePalette,
    started_at: Instant,
    duration_ms: f32,
}

enum ShellAction {
    Panel(PanelRequest),
    CapsuleExpandFull,
    WakeStandby,
}

fn sync_native_shadow_region(window: &Window, visual_radius: f32) {
    let scale = window.scale_factor();
    configure_custom_shadow_window(
        (window_shadow_margin() * scale).round() as i32,
        (visual_radius * scale).round() as i32,
    );
}

fn sync_native_shadow_region_scaled(scale: f32, visual_radius: f32) {
    configure_custom_shadow_window(
        (window_shadow_margin() * scale).round() as i32,
        (visual_radius * scale).round() as i32,
    );
}

fn resize_visual_window(window: &mut Window, visual_w: f32, visual_h: f32) {
    let pad = window_shadow_margin() * 2.0;
    window.resize(size(px(visual_w + pad), px(visual_h + pad)));
}

/// Unified single floating window workspace hosting the 3 clean window forms:
/// 1. Pure-icon floating mini-capsule (`38x58`)
/// 2. Full slim single-column panel (`328x420`)
/// 3. Full dual-pane panel & Settings center (`680x420`)
///
/// All stage transitions share the unified zero-reflow VSync GPU morph architecture.
pub struct AppWorkspaceView {
    runtime: Rc<AppRuntime>,
    on_action: Rc<dyn Fn(ShellAction)>,
    page: ActivePage,
    stage: FloatingStage,
    capsule_expand_trigger: CapsuleExpandTrigger,
    window_pinned: bool,
    hover_expanded_panel: bool,
    capsule_placement: CapsulePlacement,
    free_capsule_panel_offset: Option<(i32, i32)>,
    history_snapshot_dirty: bool,
    was_slim_before_settings: bool,
    pre_settings_origin: Option<(i32, i32)>,
    settings_settled_origin: Option<(i32, i32)>,
    pre_expand_origin: Option<(i32, i32)>,
    expanded_settled_origin: Option<(i32, i32)>,
    is_focused: bool,
    is_pointer_over: bool,
    hover_entered_at: Option<Instant>,
    hover_left_at: Option<Instant>,
    suppress_hover_until_leave: bool,
    history: Entity<HistoryPanel>,
    settings: Option<Entity<SettingsView>>,
    drag: BlindDragTracker,
    drag_velocity: DragVelocityTracker,

    window_geom_task: Option<Task<()>>,
    hover_open_task: Option<Task<()>>,
    geom_gen: u64,
    render_count: u64,
    pending_stage_transition: bool,
    locked_shell_rect: Option<(f32, f32, f32, f32)>,
    locked_shell_hide_content: bool,
    last_observed_visual_height: f32,
    pending_height_persist: Option<f32>,
    last_observed_visual_width: f32,
    last_observed_width_is_slim: bool,
    pending_width_persist: Option<(bool, f32)>,
    frame_scheduled: bool,

    shell_morph: Option<ShellMorphAnim>,
    capsule_hover_pop_start: Option<Instant>,
    capsule_scale_spring: Option<(SpringState, Instant)>,
    capsule_pulse_start: Option<Instant>,

    active_theme_sig: ThemeSignature,
    active_ui_scale_percent: u16,
    rendered_palette: ThemePalette,
    theme_transition: Option<ThemeTransition>,

    page_transition: Option<PageTransition>,
}

impl AppWorkspaceView {
    fn new(
        runtime: Rc<AppRuntime>,
        on_action: Rc<dyn Fn(ShellAction)>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let cfg = runtime.snapshot_config();
        let active_theme_sig = ThemeSignature::from_config(&cfg, window.appearance());
        let rendered_palette = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&rendered_palette, Some(window), cx);

        let history_rt = Rc::clone(&runtime);
        let action_for_panel = Rc::clone(&on_action);
        let history = cx.new(|cx| {
            HistoryPanel::new(
                history_rt,
                Rc::new(move |req| action_for_panel(ShellAction::Panel(req))),
                window,
                cx,
            )
        });

        Self {
            runtime,
            on_action,
            page: ActivePage::History,
            stage: FloatingStage::FullPanel,
            capsule_expand_trigger: cfg.capsule_expand_trigger,
            window_pinned: false,
            hover_expanded_panel: false,
            capsule_placement: CapsulePlacement::default(),
            free_capsule_panel_offset: None,
            history_snapshot_dirty: false,
            was_slim_before_settings: false,
            pre_settings_origin: None,
            settings_settled_origin: None,
            pre_expand_origin: None,
            expanded_settled_origin: None,
            is_focused: true,
            is_pointer_over: false,
            hover_entered_at: None,
            hover_left_at: None,
            suppress_hover_until_leave: false,
            history,
            settings: None,
            drag: BlindDragTracker,
            drag_velocity: DragVelocityTracker::new(),
            window_geom_task: None,
            hover_open_task: None,
            geom_gen: 0,
            render_count: 0,
            pending_stage_transition: false,
            locked_shell_rect: None,
            locked_shell_hide_content: false,
            last_observed_visual_height: cfg.effective_window_height(),
            pending_height_persist: None,
            last_observed_visual_width: if cfg.is_compact_mode {
                cfg.effective_slim_width()
            } else {
                cfg.effective_dual_width()
            },
            last_observed_width_is_slim: cfg.is_compact_mode,
            pending_width_persist: None,
            frame_scheduled: false,
            shell_morph: None,
            capsule_hover_pop_start: None,
            capsule_scale_spring: None,
            capsule_pulse_start: None,
            active_theme_sig,
            active_ui_scale_percent: cfg.normalized_ui_scale_percent(),
            rendered_palette,
            theme_transition: None,
            page_transition: None,
        }
    }

    pub fn is_on_settings(&self) -> bool {
        self.page == ActivePage::Settings
    }

    fn dual_width(&self) -> f32 {
        self.runtime.snapshot_config().effective_dual_width()
    }

    fn slim_width(&self) -> f32 {
        self.runtime.snapshot_config().effective_slim_width()
    }

    fn base_height(&self) -> f32 {
        self.runtime.snapshot_config().effective_window_height()
    }

    fn base_height_for_monitor(&self, scale: f32) -> f32 {
        clamp_height_to_work_area(self.base_height(), own_window_monitor_work_area(), scale)
    }

    pub fn take_pending_height_persist(&mut self) -> Option<f32> {
        self.pending_height_persist.take()
    }

    pub fn take_pending_width_persist(&mut self) -> Option<(bool, f32)> {
        self.pending_width_persist.take()
    }

    /// Reads the final resting viewport dimensions after a user border-resize drag completes,
    /// commits modified width (for the current slim/dual mode) and height to `AppRuntime`, and
    /// disarms `USER_RESIZE_ARMED`. Safe to invoke right before mode toggles or on mouse release.
    pub fn commit_user_resize_if_armed(&mut self, window: &Window, cx: &App) {
        if !USER_RESIZE_ARMED.swap(false, Ordering::AcqRel) {
            if let Some(h) = self.pending_height_persist.take() {
                self.runtime.persist_window_height(Some(h));
            }
            if let Some((is_slim, w)) = self.pending_width_persist.take() {
                self.runtime.persist_window_width(is_slim, Some(w));
            }
            return;
        }
        if self.stage == FloatingStage::MiniCapsuleIdle || self.is_morphing_or_locked() {
            self.pending_height_persist = None;
            self.pending_width_persist = None;
            return;
        }

        let observed_h =
            (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
        let pending_h = self.pending_height_persist.take();
        if observed_h >= AppConfig::WINDOW_HEIGHT_MIN {
            let clamped_h = AppConfig::clamp_window_height(observed_h);
            let h_changed = (clamped_h - self.base_height()).abs() >= 1.0 || pending_h.is_some();
            self.last_observed_visual_height = clamped_h;
            if h_changed {
                self.runtime.persist_window_height(Some(clamped_h));
            }
        } else if let Some(h) = pending_h {
            self.runtime.persist_window_height(Some(h));
        }

        let cur_is_slim = self.page == ActivePage::History && self.history.read(cx).is_slim();
        let observed_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let pending_w = self.pending_width_persist.take();
        let (configured_w, clamped_w) = if cur_is_slim {
            (self.slim_width(), AppConfig::clamp_slim_width(observed_w))
        } else {
            (self.dual_width(), AppConfig::clamp_dual_width(observed_w))
        };
        if observed_w >= 80.0 {
            let w_changed = (clamped_w - configured_w).abs() >= 1.0 || pending_w.is_some();
            self.last_observed_width_is_slim = cur_is_slim;
            self.last_observed_visual_width = clamped_w;
            if w_changed {
                self.runtime
                    .persist_window_width(cur_is_slim, Some(clamped_w));
                self.pre_expand_origin = None;
                self.expanded_settled_origin = None;
                self.pre_settings_origin = None;
                self.settings_settled_origin = None;
            }
        } else if let Some((is_slim, w)) = pending_w {
            self.runtime.persist_window_width(is_slim, Some(w));
        }
    }

    /// Reads the live physical visual `(origin, width, height)` directly from Win32 when
    /// available (zero DPI rounding drift), falling back cleanly to logical `window.viewport_size()`.
    fn current_physical_visual_metrics(
        window: &Window,
        fallback_w: f32,
        fallback_h: f32,
        scale: f32,
    ) -> (Option<(i32, i32)>, i32, i32, f32) {
        if let Some((l, t, r, b)) = own_window_visual_rect() {
            let phys_w = (r - l).max(24);
            let phys_h = (b - t).max(24);
            let logical_w = phys_w as f32 / scale.max(0.5);
            return (Some((l, t)), phys_w, phys_h, logical_w);
        }
        let actual_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let logical_w = if actual_w >= 80.0 {
            actual_w
        } else {
            fallback_w
        };
        let phys_w = (logical_w * scale).round() as i32;
        let phys_h = (fallback_h * scale).round() as i32;
        (own_window_visual_origin(), phys_w, phys_h, logical_w)
    }

    pub fn is_window_pinned(&self) -> bool {
        self.window_pinned
    }

    pub fn is_blur_exempt(&self, window: &mut Window, cx: &mut App) -> bool {
        if self.is_on_settings() || self.window_pinned || self.runtime.has_active_modal_dialog() {
            return true;
        }
        self.history
            .update(cx, |h, cx| h.is_blur_exempt(window, cx))
    }

    /// Dismisses transient history overlays (context menu / group dropdown) on outside clicks or blur.
    pub fn dismiss_transient_popovers(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.history
            .update(cx, |h, cx| h.dismiss_transient_popovers(cx))
    }

    /// Cancels any in-flight async geometry/morph/hover tasks and returns a fresh generation token
    /// so stale async continuations can never overwrite newer transitions or lock `pending_stage_transition`.
    fn cancel_pending_geometry(&mut self) -> u64 {
        self.geom_gen = self.geom_gen.wrapping_add(1);
        self.window_geom_task = None;
        self.hover_open_task = None;
        self.pending_stage_transition = false;
        self.locked_shell_rect = None;
        self.locked_shell_hide_content = false;
        self.shell_morph = None;
        self.geom_gen
    }

    pub fn is_morphing_or_locked(&self) -> bool {
        self.shell_morph.is_some()
            || self.locked_shell_rect.is_some()
            || self.pending_stage_transition
    }

    pub fn toggle_window_pin(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.window_pinned = !self.window_pinned;
        let pinned = self.window_pinned;
        if pinned {
            self.hover_expanded_panel = false;
        } else if !self.is_pointer_over {
            self.hover_left_at = Some(Instant::now());
        }
        self.history
            .update(cx, |h, cx| h.set_window_pinned(pinned, cx));
        cx.notify();
        pinned
    }

    pub fn finish_blind_drag(&mut self, window: &Window, cx: &mut Context<'_, Self>) -> bool {
        let now = Instant::now();
        let release_velocity = self.drag_velocity.velocity_px_per_sec(now);
        self.drag_velocity.reset();
        let was_dragging = self.drag.on_mouse_up();
        if was_dragging {
            self.hover_entered_at = None;
            self.hover_left_at = None;
            let scale = window.scale_factor().max(0.5);
            let auto_snap = self.runtime.snapshot_config().auto_edge_snap;
            let snap_phys = if auto_snap {
                (CAPSULE_SNAP_THRESHOLD_LOGICAL * scale).round() as i32
            } else {
                0
            };
            if self.stage == FloatingStage::MiniCapsuleIdle {
                let phys_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
                if let (Some(cur_rect), Some(work)) =
                    (own_window_visual_rect(), own_window_monitor_work_area())
                {
                    let outcome = compute_capsule_snap_after_drag_with_velocity(
                        ScreenRect::from_tuple(cur_rect),
                        ScreenRect::from_tuple(work),
                        phys_margin,
                        snap_phys,
                        scale,
                        release_velocity,
                    );
                    let moved_to_snap = cur_rect.0 != outcome.vis_x || cur_rect.1 != outcome.vis_y;
                    let size_changed = (cur_rect.2 - cur_rect.0) != outcome.phys_w
                        || (cur_rect.3 - cur_rect.1) != outcome.phys_h;
                    if size_changed {
                        sync_native_shadow_region_scaled(scale, CAPSULE_IDLE_RADIUS);
                        let _ = apply_own_window_visual_bounds(
                            outcome.vis_x,
                            outcome.vis_y,
                            outcome.phys_w,
                            outcome.phys_h,
                            None,
                        );
                    } else {
                        let _ = move_own_window_visual_to(outcome.vis_x, outcome.vis_y);
                    }
                    self.free_capsule_panel_offset = None;
                    self.capsule_placement = outcome.placement;
                    if moved_to_snap || size_changed {
                        self.capsule_scale_spring = Some((
                            SpringState::with_velocity(
                                1.0,
                                1.0,
                                -2.2,
                                SpringConfig::capsule_bounce(),
                            ),
                            now,
                        ));
                        self.schedule_animation_frame(window, cx);
                    }
                }
            } else if let Some((pl, pt, pr, pb)) = own_window_visual_rect() {
                // Silently persist last manually dragged panel position for `WindowPopupPosition::RememberLast`
                // without emitting `UiEvent::ConfigUpdated` (preventing post-drag list flicker).
                self.runtime.persist_window_origin((pl, pt));
                // FullPanel drag release: keep the panel freely in place without magnetic edge
                // snapping, while updating the 3-edge capsule placement (`Left`/`Right`/`Top`)
                // so subsequent blur-to-capsule collapses follow the user's drop edge cleanly.
                let (next_placement, next_offset) = update_placement_after_panel_drag(
                    ScreenRect::from_tuple((pl, pt, pr, pb)),
                    own_window_monitor_work_area().map(ScreenRect::from_tuple),
                    self.capsule_placement,
                    self.free_capsule_panel_offset,
                    scale,
                    snap_phys,
                );
                self.capsule_placement = next_placement;
                self.free_capsule_panel_offset = next_offset;
            }
        }
        was_dragging
    }

    fn has_active_animations(&self) -> bool {
        self.shell_morph.is_some()
            || self.theme_transition.is_some()
            || self.page_transition.is_some()
            || self.capsule_hover_pop_start.is_some()
            || self.capsule_scale_spring.is_some()
            || self.capsule_pulse_start.is_some()
    }

    /// Schedules a VSync-aligned `window.on_next_frame` callback to step active animations.
    /// Safe to invoke from any lifecycle phase (event handlers, async tasks, next-frame
    /// callbacks, or `Render::render`): `on_next_frame` schedules and wakes the platform frame
    /// source directly without touching `current_view()`.
    fn schedule_animation_frame(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        if self.frame_scheduled || !self.has_active_animations() {
            return;
        }
        self.frame_scheduled = true;
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = weak.update(cx, |ws, cx| {
                ws.frame_scheduled = false;
                ws.step_animations(window, cx);
            });
        });
    }

    /// Advances all active VSync shell animations, propagates interpolated theme state
    /// safely outside `render`, and executes completion transitions atomically.
    fn step_animations(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let now = Instant::now();

        // 1. 280ms global theme palette cross-fade.
        if let Some(tr) = &self.theme_transition {
            let raw_t = (now.saturating_duration_since(tr.started_at).as_secs_f32() * 1000.0
                / tr.duration_ms)
                .clamp(0.0, 1.0);
            let eased = ease_out_expo_cubic(raw_t);
            let current = ThemePalette::lerp(&tr.from, &tr.to, eased);
            self.rendered_palette = current.clone();
            self.history
                .update(cx, |h, cx| h.set_animated_palette(current.clone(), cx));
            if let Some(settings) = &self.settings {
                settings.update(cx, |s, cx| s.set_animated_palette(current, cx));
            }
            if raw_t >= 1.0 {
                self.theme_transition = None;
            }
        }

        // 2. Unified zero-reflow GPU shell morph.
        if let Some(mut morph) = self.shell_morph {
            let (_, _, _, _, _, p, done) = morph.advance(now);
            if !done {
                if let Some(drawer_vis) = morph.sample_drawer_visual(now) {
                    self.history
                        .update(cx, |h, cx| h.set_drawer_transition(Some(drawer_vis), cx));
                }
                if let Some(((sx, sy), (ex, ey))) = morph.glide_window {
                    let gx = (sx as f32 + (ex - sx) as f32 * p).round() as i32;
                    let gy = (sy as f32 + (ey - sy) as f32 * p).round() as i32;
                    let _ = move_own_window_visual_to(gx, gy);
                }
                self.shell_morph = Some(morph);
            } else {
                self.shell_morph = None;
                if morph.fluid_drawer.is_some() {
                    self.history
                        .update(cx, |h, cx| h.set_drawer_transition(None, cx));
                }
                match morph.completion {
                    MorphCompletion::None => {}
                    MorphCompletion::ShrinkToCapsuleIdle {
                        target_vis_origin,
                        capsule_w,
                        capsule_h,
                    } => {
                        // Lock shell at the exact final local coordinates until the microtask
                        // pre-commits `MiniCapsuleIdle` immediately prior to `SetWindowPos`,
                        // preventing synchronous `WM_SIZE` from ever rendering an offset frame.
                        self.geom_gen = self.geom_gen.wrapping_add(1);
                        let geom_token = self.geom_gen;
                        self.hover_open_task = None;
                        self.hover_expanded_panel = false;
                        self.is_focused = false;
                        self.locked_shell_rect =
                            Some((morph.to_x, morph.to_y, morph.to_w, morph.to_h));
                        self.locked_shell_hide_content = true;
                        self.capsule_hover_pop_start = None;
                        let scale = window.scale_factor();
                        let win_handle = window.window_handle();
                        let phys_w = (capsule_w * scale).round() as i32;
                        let phys_h = (capsule_h * scale).round() as i32;
                        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
                            let mut still_valid = false;
                            let _ = win_handle.update(cx, |_, _, cx| {
                                let _ = this.update(cx, |ws, _| {
                                    if ws.geom_gen != geom_token {
                                        return;
                                    }
                                    still_valid = true;
                                    if ws.page == ActivePage::Settings {
                                        ws.page = ActivePage::History;
                                    }
                                    ws.stage = FloatingStage::MiniCapsuleIdle;
                                    ws.locked_shell_rect = None;
                                    ws.locked_shell_hide_content = false;
                                    ws.capsule_scale_spring = Some((
                                        SpringState::with_velocity(
                                            1.0,
                                            1.0,
                                            -2.5,
                                            SpringConfig::capsule_bounce(),
                                        ),
                                        Instant::now(),
                                    ));
                                    if let Ok(mut sm) = ws.runtime.trigger_sm.lock() {
                                        sm.mark_hidden();
                                    }
                                });
                            });
                            if !still_valid {
                                return;
                            }
                            sync_native_shadow_region_scaled(scale, CAPSULE_IDLE_RADIUS);
                            let placed = target_vis_origin.is_some_and(|(tx, ty)| {
                                apply_own_window_visual_bounds(tx, ty, phys_w, phys_h, Some(true))
                            });
                            if placed {
                                flush_own_window_paint();
                            } else {
                                let _ = win_handle.update(cx, |_, window, _| {
                                    resize_visual_window(window, capsule_w, capsule_h);
                                });
                            }
                            let cursor_still_on_capsule =
                                is_cursor_over_own_window().unwrap_or(false);
                            let _ = win_handle.update(cx, |_, window, cx| {
                                let _ = this.update(cx, |ws, cx| {
                                    if ws.geom_gen != geom_token {
                                        return;
                                    }
                                    ws.is_pointer_over = cursor_still_on_capsule;
                                    ws.suppress_hover_until_leave = cursor_still_on_capsule;
                                    if !cursor_still_on_capsule {
                                        ws.hover_entered_at = None;
                                    }
                                    ws.schedule_animation_frame(window, cx);
                                    cx.notify();
                                });
                                window.refresh();
                            });
                        }));
                    }
                    MorphCompletion::ShrinkToPanel {
                        target_origin,
                        target_width,
                        target_height,
                        apply_slim,
                    } => {
                        // Commit the final slim/dual content layout immediately inside the
                        // existing large window at `(morph.to_x, morph.to_y, target_width, target_height)`
                        // so the `p = 1.0` frame painted right after this callback is already
                        // pixel-identical to the post-resize window (zero squashed dual reflow
                        // and zero content jump when the freeze curtain lifts).
                        self.geom_gen = self.geom_gen.wrapping_add(1);
                        let geom_token = self.geom_gen;
                        if let Some(slim_flag) = apply_slim {
                            self.history.update(cx, |h, cx| {
                                h.apply_slim_mode(slim_flag, window, cx);
                            });
                        }
                        self.pending_stage_transition = true;
                        self.locked_shell_rect =
                            Some((morph.to_x, morph.to_y, target_width, target_height));
                        self.locked_shell_hide_content = false;
                        let pre_handoff_render = self.render_count;
                        let scale = window.scale_factor();
                        let win_handle = window.window_handle();
                        let phys_w = (target_width * scale).round() as i32;
                        let phys_h = (target_height * scale).round() as i32;
                        let edge_margin_phys = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
                        let needs_curtain = morph.to_x.abs() > 0.5 || morph.to_y.abs() > 0.5;
                        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
                            // Confirm the `locked_shell_rect` settled frame actually rendered and
                            // presented before snapshotting it onto the freeze curtain.
                            if !wait_for_render_advance(
                                &this,
                                win_handle,
                                geom_token,
                                pre_handoff_render,
                                false,
                                cx,
                            )
                            .await
                            {
                                return;
                            }
                            let transition_guard = if needs_curtain {
                                target_origin.map(|(tx, ty)| {
                                    begin_atomic_window_transition(tx, ty, phys_w, phys_h, true)
                                })
                            } else {
                                None
                            };
                            let mut post_resize_baseline = 0u64;
                            let mut still_valid = false;
                            let _ = win_handle.update(cx, |_, window, cx| {
                                let _ = this.update(cx, |ws, cx| {
                                    if ws.geom_gen != geom_token {
                                        return;
                                    }
                                    still_valid = true;
                                    ws.locked_shell_rect = None;
                                    ws.locked_shell_hide_content = false;
                                    post_resize_baseline = ws.render_count;
                                    cx.notify();
                                });
                                window.refresh();
                            });
                            if !still_valid {
                                return;
                            }
                            sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
                            let placed = if let Some((tx, ty)) = target_origin {
                                apply_own_window_visual_bounds(tx, ty, phys_w, phys_h, None)
                            } else {
                                resize_own_window_clamped(phys_w, phys_h, None, edge_margin_phys)
                                    .is_some()
                            };
                            if placed {
                                if !wait_for_render_advance(
                                    &this,
                                    win_handle,
                                    geom_token,
                                    post_resize_baseline,
                                    true,
                                    cx,
                                )
                                .await
                                {
                                    return;
                                }
                            } else {
                                let _ = win_handle.update(cx, |_, window, _| {
                                    resize_visual_window(window, target_width, target_height);
                                });
                            }
                            if let Some(guard) = transition_guard {
                                guard.finish_after_paint();
                            }
                            let _ = win_handle.update(cx, |_, window, cx| {
                                let _ = this.update(cx, |ws, cx| {
                                    if ws.geom_gen != geom_token {
                                        return;
                                    }
                                    ws.pending_stage_transition = false;
                                    ws.schedule_animation_frame(window, cx);
                                    cx.notify();
                                });
                                window.refresh();
                            });
                        }));
                    }
                }
            }
        }

        // 3. Capsule micro animations (hover spring, physical settle/snap spring, capture pulse).
        if let Some(s) = self.capsule_hover_pop_start
            && now.saturating_duration_since(s).as_secs_f32() * 1000.0
                >= MotionSpec::CAPSULE_HOVER_SPRING_MS
        {
            self.capsule_hover_pop_start = None;
        }
        if let Some((mut spring, last_at)) = self.capsule_scale_spring {
            let dt = now.saturating_duration_since(last_at).as_secs_f32();
            spring.step(dt);
            if spring.is_settled() {
                self.capsule_scale_spring = None;
            } else {
                self.capsule_scale_spring = Some((spring, now));
            }
        }
        if let Some(s) = self.capsule_pulse_start
            && now.saturating_duration_since(s).as_secs_f32() * 1000.0 >= CAPSULE_PULSE_MS
        {
            self.capsule_pulse_start = None;
        }

        // 4. 220ms main-panel <-> settings transition.
        if let Some(tr) = self.page_transition
            && tr.raw_progress(now) >= 1.0
        {
            self.page_transition = None;
            if !tr.to_settings && self.page == ActivePage::History {
                self.settings = None;
            }
        }

        if self.has_active_animations() {
            self.schedule_animation_frame(window, cx);
        }
        cx.notify();
    }

    fn schedule_clamped_resize(
        &mut self,
        visual_w: f32,
        visual_h: f32,
        preferred_origin: Option<(i32, i32)>,
        record_settings_origin: bool,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        let geom_token = self.cancel_pending_geometry();
        let scale = window.scale_factor();
        let win_handle = window.window_handle();
        let phys_w = (visual_w * scale).round() as i32;
        let phys_h = (visual_h * scale).round() as i32;
        let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            let mut still_valid = false;
            let _ = this.update(cx, |ws, _| {
                still_valid = ws.geom_gen == geom_token;
            });
            if !still_valid {
                return;
            }
            sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
            let settled = resize_own_window_clamped(phys_w, phys_h, preferred_origin, phys_margin);
            if settled.is_none() {
                let _ = win_handle.update(cx, |_, window, _| {
                    resize_visual_window(window, visual_w, visual_h);
                });
            }
            if record_settings_origin {
                let _ = this.update(cx, |ws, _| {
                    if ws.geom_gen == geom_token {
                        ws.settings_settled_origin = settled;
                    }
                });
            }
        }));
    }

    /// Performs a zero-reflow pure-GPU `ShellMorphAnim` drawer toggle between slim and dual-pane
    /// modes (`180ms`), supporting edge-docked atomic freeze-curtain handoffs, mid-animation
    /// seamless reversals, high-DPI exact physical metrics, and custom width preservation.
    pub fn toggle_compact_animated(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.page != ActivePage::History || self.stage != FloatingStage::FullPanel {
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        let now = Instant::now();
        let interrupted_morph = self.shell_morph.map(|m| (m, m.sample(now)));
        let target_slim = match interrupted_morph {
            Some((
                ShellMorphAnim {
                    completion:
                        MorphCompletion::ShrinkToPanel {
                            apply_slim: Some(true),
                            ..
                        },
                    ..
                },
                _,
            )) => false,
            Some((
                ShellMorphAnim {
                    completion:
                        MorphCompletion::ShrinkToPanel {
                            apply_slim: Some(false),
                            ..
                        },
                    ..
                },
                _,
            )) => true,
            _ => !self.history.read(cx).is_slim(),
        };

        let cfg = self.runtime.snapshot_config();
        let cur_h = self.current_visual_height(window);
        let scale = window.scale_factor().max(0.5);
        let win_handle = window.window_handle();
        let edge_margin_phys = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let dual_w = self.dual_width();
        let slim_w = self.slim_width();

        // Fast-path seamless reversal when clicking toggle mid-shrink: the OS window is still
        // at its full pre-shrink size, so reverse smoothly in-place with zero `SetWindowPos`.
        if let Some((m, (mx, my, mw, mh, mr, _, _))) = interrupted_morph
            && !m.hold_at_start
            && matches!(
                m.completion,
                MorphCompletion::ShrinkToPanel {
                    apply_slim: Some(_),
                    ..
                }
            )
        {
            let _ = self.cancel_pending_geometry();
            let target_w = m.from_w.max(mw);
            let total_span = (target_w - m.to_w).abs().max(1.0);
            let remaining_span = (target_w - mw).abs().max(1.0);
            let remaining_ratio = (remaining_span / total_span).clamp(0.38, 1.0);
            let from_open = m.sample_drawer_visual(now).map_or(0.5, |d| d.open);
            let spec_slim_w = m.fluid_drawer.map_or(slim_w, |f| f.slim_w);
            // Inherit physical velocity along the width axis and convert to normalized progress
            // units/sec for the reversed trajectory so momentum decelerates naturally before reversing.
            let old_span = (m.to_w - m.from_w).abs();
            let width_vel = -m.current_velocity(now) * old_span;
            let inherited_vel = (width_vel / remaining_span).clamp(-12.0, 12.0);
            let morph = ShellMorphAnim {
                from_x: mx,
                from_y: my,
                from_w: mw,
                from_h: mh,
                from_r: mr,
                to_x: 0.0,
                to_y: 0.0,
                to_w: target_w,
                to_h: cur_h,
                to_r: LayoutSpec::WINDOW_RADIUS,
                inner_w: m.inner_w,
                inner_h: cur_h,
                fade_content: false,
                fluid_drawer: Some(FluidDrawerSpec {
                    from_open,
                    to_open: 1.0,
                    slim_w: spec_slim_w,
                    dual_w: target_w,
                }),
                hold_at_start: false,
                glide_window: None,
                completion: MorphCompletion::None,
                spring: Some(SpringState::with_velocity(
                    0.0,
                    1.0,
                    inherited_vel,
                    SpringConfig::drawer(),
                )),
                last_step_at: now,
                started_at: now,
                duration_ms: (MotionSpec::DRAWER_EXPAND_MS * remaining_ratio).max(70.0),
            };
            let initial_vis = morph.sample_drawer_visual(now);
            self.history
                .update(cx, |h, cx| h.set_drawer_transition(initial_vis, cx));
            self.shell_morph = Some(morph);
            self.schedule_animation_frame(window, cx);
            cx.notify();
            return;
        }

        let geom_token = self.cancel_pending_geometry();
        self.history
            .update(cx, |h, cx| h.set_drawer_transition(None, cx));

        if !target_slim {
            let (pre_origin, phys_start_w, phys_start_h, start_slim_w) =
                Self::current_physical_visual_metrics(window, slim_w, cur_h, scale);
            let phys_w = (dual_w * scale).round() as i32;
            let phys_h = (cur_h * scale).round() as i32;
            let work_area = own_window_monitor_work_area();

            // Edge case: user manually dragged slim wider than dual (e.g. slim=600, dual=560).
            // Shrink smoothly inside the existing window first, then atomically resize HWND.
            if dual_w < start_slim_w - 0.5 && cfg.smooth_collapse_animation {
                let (target_origin, to_x, to_y) = if let Some(cur_origin) = pre_origin {
                    let (tx, ty, lx, ly) = compute_slim_collapse_target(
                        cur_origin,
                        None,
                        None,
                        work_area,
                        (phys_start_w, phys_w, phys_start_h, edge_margin_phys),
                        scale,
                    );
                    (Some((tx, ty)), lx, ly)
                } else {
                    (None, 0.0, 0.0)
                };
                self.pre_expand_origin = pre_origin;
                self.expanded_settled_origin = target_origin;
                let morph = ShellMorphAnim {
                    from_x: 0.0,
                    from_y: 0.0,
                    from_w: start_slim_w,
                    from_h: cur_h,
                    from_r: LayoutSpec::WINDOW_RADIUS,
                    to_x,
                    to_y,
                    to_w: dual_w,
                    to_h: cur_h,
                    to_r: LayoutSpec::WINDOW_RADIUS,
                    inner_w: start_slim_w,
                    inner_h: cur_h,
                    fade_content: false,
                    fluid_drawer: Some(FluidDrawerSpec {
                        from_open: 0.0,
                        to_open: 1.0,
                        slim_w: start_slim_w,
                        dual_w,
                    }),
                    hold_at_start: false,
                    glide_window: None,
                    completion: MorphCompletion::ShrinkToPanel {
                        target_origin,
                        target_width: dual_w,
                        target_height: cur_h,
                        apply_slim: Some(false),
                    },
                    spring: Some(SpringState::new(0.0, 1.0, SpringConfig::drawer())),
                    last_step_at: now,
                    started_at: now,
                    duration_ms: MotionSpec::DRAWER_EXPAND_MS,
                };
                let initial_vis = morph.sample_drawer_visual(now);
                self.history.update(cx, |h, cx| {
                    h.apply_slim_mode(false, window, cx);
                    h.set_drawer_transition(initial_vis, cx);
                });
                self.shell_morph = Some(morph);
                self.schedule_animation_frame(window, cx);
                cx.notify();
                return;
            }

            // Slim -> Dual: compute an edge-respecting target origin `(sx, sy)` and use an atomic
            // freeze-curtain + DWM cloak handoff whenever the OS window origin must shift (e.g.
            // when docked near the right monitor edge), then run the 180ms pure-GPU stretch morph
            // from the exact pre-expand screen coordinates with zero tearing or flash.
            self.pre_expand_origin = pre_origin;
            self.expanded_settled_origin = None;
            let animate = cfg.smooth_collapse_animation;
            let predicted = pre_origin
                .map(|origin| {
                    compute_drawer_expand_origin(
                        origin,
                        phys_start_w,
                        phys_w,
                        phys_start_h,
                        work_area,
                        edge_margin_phys,
                    )
                })
                .or_else(|| {
                    predict_clamped_visual_origin(phys_w, phys_h, pre_origin, edge_margin_phys)
                });
            let (raw_from_x, origin_shifted) = match (pre_origin, predicted) {
                (Some((px_x, px_y)), Some((sx, sy))) => (
                    (px_x - sx) as f32 / scale,
                    (px_x - sx).abs() > 1 || (px_y - sy).abs() > 1,
                ),
                _ => (0.0, false),
            };
            let max_local_x = (dual_w - start_slim_w).max(0.0);
            let from_x = raw_from_x.clamp(0.0, max_local_x);
            let from_y = 0.0;
            let needs_curtain = origin_shifted || from_x.abs() > 0.5;

            self.window_geom_task = Some(cx.spawn(async move |this, cx| {
                let mut still_valid = false;
                let _ = this.update(cx, |ws, _| {
                    still_valid = ws.geom_gen == geom_token;
                });
                if !still_valid {
                    return;
                }

                let transition_guard = if needs_curtain {
                    pre_origin.map(|(px_x, px_y)| {
                        begin_atomic_window_transition(
                            px_x,
                            px_y,
                            phys_start_w,
                            phys_start_h,
                            false,
                        )
                    })
                } else {
                    None
                };
                let hold_at_start = transition_guard.as_ref().is_some_and(|g| g.is_active());
                let mut post_resize_baseline = 0u64;

                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        ws.locked_shell_rect = None;
                        ws.locked_shell_hide_content = false;
                        ws.expanded_settled_origin = predicted;
                        let clamped_slim_w = start_slim_w.min(dual_w);
                        ws.history.update(cx, |h, cx| {
                            h.apply_slim_mode(false, window, cx);
                            if animate {
                                h.set_drawer_transition(
                                    Some(DrawerTransitionVisual {
                                        open: 0.0,
                                        current_w: clamped_slim_w,
                                        slim_w: clamped_slim_w,
                                        dual_w,
                                    }),
                                    cx,
                                );
                            } else {
                                h.set_drawer_transition(None, cx);
                            }
                        });
                        if animate {
                            ws.shell_morph = Some(ShellMorphAnim {
                                from_x,
                                from_y,
                                from_w: clamped_slim_w,
                                from_h: cur_h,
                                from_r: LayoutSpec::WINDOW_RADIUS,
                                to_x: 0.0,
                                to_y: 0.0,
                                to_w: dual_w,
                                to_h: cur_h,
                                to_r: LayoutSpec::WINDOW_RADIUS,
                                inner_w: dual_w,
                                inner_h: cur_h,
                                fade_content: false,
                                fluid_drawer: Some(FluidDrawerSpec {
                                    from_open: 0.0,
                                    to_open: 1.0,
                                    slim_w: clamped_slim_w,
                                    dual_w,
                                }),
                                hold_at_start,
                                glide_window: None,
                                completion: MorphCompletion::None,
                                spring: Some(SpringState::new(0.0, 1.0, SpringConfig::drawer())),
                                last_step_at: Instant::now(),
                                started_at: Instant::now(),
                                duration_ms: MotionSpec::DRAWER_EXPAND_MS,
                            });
                        }
                        post_resize_baseline = ws.render_count;
                        cx.notify();
                    });
                    window.refresh();
                });

                sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
                let placed = if let Some((sx, sy)) = predicted {
                    apply_own_window_visual_bounds(sx, sy, phys_w, phys_h, None)
                } else {
                    resize_own_window_clamped(phys_w, phys_h, pre_origin, edge_margin_phys)
                        .is_some()
                };
                if placed {
                    if !wait_for_render_advance(
                        &this,
                        win_handle,
                        geom_token,
                        post_resize_baseline,
                        true,
                        cx,
                    )
                    .await
                    {
                        return;
                    }
                } else {
                    let _ = win_handle.update(cx, |_, window, _| {
                        resize_visual_window(window, dual_w, cur_h);
                    });
                }

                if let Some(guard) = transition_guard {
                    guard.finish_after_paint();
                }

                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        if let Some(morph) = ws.shell_morph.as_mut() {
                            let release_at = Instant::now();
                            morph.hold_at_start = false;
                            morph.started_at = release_at;
                            morph.last_step_at = release_at;
                        }
                        ws.schedule_animation_frame(window, cx);
                        cx.notify();
                    });
                    window.refresh();
                });
            }));
        } else {
            let (cur_origin, phys_dual_w, phys_cur_h, start_dual_w) =
                Self::current_physical_visual_metrics(window, dual_w, cur_h, scale);
            let phys_slim_w = (slim_w * scale).round() as i32;
            let phys_h = (cur_h * scale).round() as i32;
            let work_area = own_window_monitor_work_area();
            let (target_origin, to_x, to_y) = if let Some(origin) = cur_origin {
                let (tx, ty, lx, ly) = compute_slim_collapse_target(
                    origin,
                    self.expanded_settled_origin,
                    self.pre_expand_origin,
                    work_area,
                    (phys_dual_w, phys_slim_w, phys_cur_h, edge_margin_phys),
                    scale,
                );
                (Some((tx, ty)), lx, ly)
            } else {
                (None, 0.0, 0.0)
            };
            self.pre_expand_origin = None;
            self.expanded_settled_origin = None;

            if !cfg.smooth_collapse_animation {
                self.pending_stage_transition = true;
                let needs_curtain = to_x.abs() > 0.5
                    || to_y.abs() > 0.5
                    || cur_origin
                        .zip(target_origin)
                        .is_some_and(|((cx0, cy0), (tx, ty))| {
                            (cx0 - tx).abs() > 1 || (cy0 - ty).abs() > 1
                        });
                self.window_geom_task = Some(cx.spawn(async move |this, cx| {
                    let mut still_valid = false;
                    let _ = this.update(cx, |ws, _| {
                        still_valid = ws.geom_gen == geom_token;
                    });
                    if !still_valid {
                        return;
                    }
                    let transition_guard = if needs_curtain {
                        cur_origin.map(|(cx0, cy0)| {
                            begin_atomic_window_transition(cx0, cy0, phys_dual_w, phys_cur_h, false)
                        })
                    } else {
                        None
                    };
                    let mut post_resize_baseline = 0u64;
                    let _ = win_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |ws, cx| {
                            if ws.geom_gen != geom_token {
                                return;
                            }
                            ws.history.update(cx, |h, cx| {
                                h.apply_slim_mode(true, window, cx);
                            });
                            post_resize_baseline = ws.render_count;
                            cx.notify();
                        });
                        window.refresh();
                    });
                    sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
                    let placed = if let Some((tx, ty)) = target_origin {
                        apply_own_window_visual_bounds(tx, ty, phys_slim_w, phys_h, None)
                    } else {
                        resize_own_window_clamped(
                            phys_slim_w,
                            phys_h,
                            target_origin,
                            edge_margin_phys,
                        )
                        .is_some()
                    };
                    if placed {
                        if !wait_for_render_advance(
                            &this,
                            win_handle,
                            geom_token,
                            post_resize_baseline,
                            true,
                            cx,
                        )
                        .await
                        {
                            return;
                        }
                    } else {
                        let _ = win_handle.update(cx, |_, window, _| {
                            resize_visual_window(window, slim_w, cur_h);
                        });
                    }
                    if let Some(guard) = transition_guard {
                        guard.finish_after_paint();
                    }
                    let _ = win_handle.update(cx, |_, _, cx| {
                        let _ = this.update(cx, |ws, _| {
                            if ws.geom_gen == geom_token {
                                ws.pending_stage_transition = false;
                            }
                        });
                    });
                }));
                return;
            }

            // If interrupting an in-flight `Slim -> Dual` expand morph, start collapsing seamlessly
            // from the currently rendered intermediate rect while inheriting physical spring velocity.
            let (from_x, from_y, from_w, from_h, from_r, from_open, duration_ms, inherited_vel) =
                match interrupted_morph {
                    Some((m, (mx, my, mw, mh, mr, _, _)))
                        if !m.hold_at_start && matches!(m.completion, MorphCompletion::None) =>
                    {
                        let total_span = (start_dual_w - slim_w).abs().max(1.0);
                        let remaining_span = (mw - slim_w).abs().max(1.0);
                        let remaining_ratio = (remaining_span / total_span).clamp(0.38, 1.0);
                        let cur_open = m.sample_drawer_visual(now).map_or(0.5, |d| d.open);
                        let old_span = (m.to_w - m.from_w).abs();
                        let vel = (-m.current_velocity(now) * old_span / remaining_span)
                            .clamp(-12.0, 12.0);
                        (
                            mx,
                            my,
                            mw,
                            mh,
                            mr,
                            cur_open,
                            (MotionSpec::DRAWER_COLLAPSE_MS * remaining_ratio).max(70.0),
                            vel,
                        )
                    }
                    _ => (
                        0.0,
                        0.0,
                        start_dual_w,
                        cur_h,
                        LayoutSpec::WINDOW_RADIUS,
                        1.0,
                        MotionSpec::DRAWER_COLLAPSE_MS,
                        0.0,
                    ),
                };

            let morph = ShellMorphAnim {
                from_x,
                from_y,
                from_w,
                from_h,
                from_r,
                to_x,
                to_y,
                to_w: slim_w,
                to_h: cur_h,
                to_r: LayoutSpec::WINDOW_RADIUS,
                inner_w: start_dual_w,
                inner_h: cur_h,
                fade_content: false,
                fluid_drawer: Some(FluidDrawerSpec {
                    from_open,
                    to_open: 0.0,
                    slim_w,
                    dual_w: start_dual_w,
                }),
                hold_at_start: false,
                glide_window: None,
                completion: MorphCompletion::ShrinkToPanel {
                    target_origin,
                    target_width: slim_w,
                    target_height: cur_h,
                    apply_slim: Some(true),
                },
                spring: Some(SpringState::with_velocity(
                    0.0,
                    1.0,
                    inherited_vel,
                    SpringConfig::drawer(),
                )),
                last_step_at: now,
                started_at: now,
                duration_ms,
            };
            let initial_vis = morph.sample_drawer_visual(now);
            self.history
                .update(cx, |h, cx| h.set_drawer_transition(initial_vis, cx));
            self.shell_morph = Some(morph);
            self.schedule_animation_frame(window, cx);
            cx.notify();
        }
    }

    fn start_page_transition(&mut self, to_settings: bool, cx: &mut Context<'_, Self>) {
        let duration_ms = if to_settings {
            MotionSpec::SETTINGS_ENTER_MS
        } else {
            MotionSpec::SETTINGS_EXIT_MS
        };
        self.page_transition = Some(PageTransition {
            to_settings,
            started_at: Instant::now(),
            duration_ms,
        });
        cx.notify();
    }

    /// Triggers a `280ms` VSync-driven global `ThemePalette::lerp` cross-fade.
    fn sync_theme_transition(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let cfg = self.runtime.snapshot_config();
        let next_sig = ThemeSignature::from_config(&cfg, window.appearance());
        if next_sig == self.active_theme_sig {
            return;
        }
        self.active_theme_sig = next_sig;
        let from = self.rendered_palette.clone();
        let to = ThemePalette::resolve_for_config(&cfg, window.appearance());
        sync_component_theme(&to, Some(window), cx);

        self.theme_transition = Some(ThemeTransition {
            from,
            to,
            started_at: Instant::now(),
            duration_ms: MotionSpec::THEME_CROSSFADE_MS,
        });
        self.schedule_animation_frame(window, cx);
        cx.notify();
    }

    fn current_visual_height(&self, window: &Window) -> f32 {
        let raw_h =
            (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
        if raw_h >= AppConfig::WINDOW_HEIGHT_MIN * 0.5 {
            AppConfig::clamp_window_height(raw_h)
        } else {
            self.base_height_for_monitor(window.scale_factor())
        }
    }

    fn ensure_settings_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<SettingsView> {
        if let Some(existing) = &self.settings {
            return existing.clone();
        }
        let weak_close = cx.weak_entity();
        let settings_rt = Rc::clone(&self.runtime);
        let created = cx.new(|cx| {
            SettingsView::new(
                settings_rt,
                Rc::new(move |win, app| {
                    let _ = weak_close.update(app, |ws, cx| ws.exit_settings(win, cx));
                }),
                window,
                cx,
            )
        });
        self.settings = Some(created.clone());
        created
    }

    fn prepare_settings_for_capsule_expand(
        &mut self,
        target_tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.was_slim_before_settings = self.history.read(cx).is_slim();
        self.pre_settings_origin = None;
        self.settings_settled_origin = None;
        let rendered_palette = self.rendered_palette.clone();
        let settings_view = self.ensure_settings_view(window, cx);
        settings_view.update(cx, |s, cx| {
            if let Some(tab) = target_tab {
                s.select_tab(tab, cx);
            } else {
                s.refresh_active_tab_metrics();
            }
            s.set_animated_palette(rendered_palette, cx);
        });
        self.page = ActivePage::Settings;
    }

    pub fn open_settings(
        &mut self,
        target_tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.page == ActivePage::Settings {
            if let Some(tab) = target_tab
                && let Some(settings_view) = &self.settings
            {
                settings_view.update(cx, |s, cx| s.select_tab(tab, cx));
            }
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        let slim_now = self.history.read(cx).is_slim();
        self.was_slim_before_settings = slim_now;
        let geom_token = self.cancel_pending_geometry();
        self.is_focused = true;
        self.stage = FloatingStage::FullPanel;

        let cur_h = self.current_visual_height(window);
        let cur_visual_w = f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0;
        let rendered_palette = self.rendered_palette.clone();
        let settings_view = self.ensure_settings_view(window, cx);
        settings_view.update(cx, |s, cx| {
            if let Some(tab) = target_tab {
                s.select_tab(tab, cx);
            } else {
                s.refresh_active_tab_metrics();
            }
            s.set_animated_palette(rendered_palette, cx);
            s.focus_self(window, cx);
        });

        let dual_w = self.dual_width();
        let slim_w = self.slim_width();
        if slim_now || cur_visual_w < dual_w {
            let scale = window.scale_factor().max(0.5);
            let win_handle = window.window_handle();
            let (origin, phys_start_w, phys_start_h, start_w) =
                Self::current_physical_visual_metrics(window, slim_w, cur_h, scale);
            self.pre_settings_origin = origin;
            self.settings_settled_origin = None;
            let phys_w = (dual_w * scale).round() as i32;
            let phys_h = (cur_h * scale).round() as i32;
            let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
            let work_area = own_window_monitor_work_area();
            let predicted = origin
                .map(|orig| {
                    compute_drawer_expand_origin(
                        orig,
                        phys_start_w,
                        phys_w,
                        phys_start_h,
                        work_area,
                        phys_margin,
                    )
                })
                .or_else(|| predict_clamped_visual_origin(phys_w, phys_h, origin, phys_margin));
            let (raw_from_x, origin_shifted) = match (origin, predicted) {
                (Some((px_x, px_y)), Some((sx, sy))) => (
                    (px_x - sx) as f32 / scale,
                    (px_x - sx).abs() > 1 || (px_y - sy).abs() > 1,
                ),
                _ => (0.0, false),
            };
            let max_local_x = (dual_w - start_w).max(0.0);
            let from_x = raw_from_x.clamp(0.0, max_local_x);
            let from_y = 0.0;
            let needs_curtain = origin_shifted || from_x.abs() > 0.5;

            self.window_geom_task = Some(cx.spawn(async move |this, cx| {
                let mut still_valid = false;
                let _ = this.update(cx, |ws, _| {
                    still_valid = ws.geom_gen == geom_token;
                });
                if !still_valid {
                    return;
                }

                let transition_guard = if needs_curtain {
                    origin.map(|(px_x, px_y)| {
                        begin_atomic_window_transition(
                            px_x,
                            px_y,
                            phys_start_w,
                            phys_start_h,
                            false,
                        )
                    })
                } else {
                    None
                };
                let hold_at_start = transition_guard.as_ref().is_some_and(|g| g.is_active());
                let mut post_resize_baseline = 0u64;

                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        ws.locked_shell_rect = None;
                        ws.locked_shell_hide_content = false;
                        ws.page = ActivePage::Settings;
                        ws.settings_settled_origin = predicted;
                        ws.shell_morph = Some(ShellMorphAnim {
                            from_x,
                            from_y,
                            from_w: start_w.min(dual_w),
                            from_h: cur_h,
                            from_r: LayoutSpec::WINDOW_RADIUS,
                            to_x: 0.0,
                            to_y: 0.0,
                            to_w: dual_w,
                            to_h: cur_h,
                            to_r: LayoutSpec::WINDOW_RADIUS,
                            inner_w: dual_w,
                            inner_h: cur_h,
                            fade_content: true,
                            fluid_drawer: None,
                            hold_at_start,
                            glide_window: None,
                            completion: MorphCompletion::None,
                            spring: Some(SpringState::new(0.0, 1.0, SpringConfig::drawer())),
                            last_step_at: Instant::now(),
                            started_at: Instant::now(),
                            duration_ms: MotionSpec::DRAWER_EXPAND_MS,
                        });
                        post_resize_baseline = ws.render_count;
                        cx.notify();
                    });
                    window.refresh();
                });

                sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
                let placed = if let Some((sx, sy)) = predicted {
                    apply_own_window_visual_bounds(sx, sy, phys_w, phys_h, None)
                } else {
                    resize_own_window_clamped(phys_w, phys_h, origin, phys_margin).is_some()
                };
                if placed {
                    if !wait_for_render_advance(
                        &this,
                        win_handle,
                        geom_token,
                        post_resize_baseline,
                        true,
                        cx,
                    )
                    .await
                    {
                        return;
                    }
                } else {
                    let _ = win_handle.update(cx, |_, window, _| {
                        resize_visual_window(window, dual_w, cur_h);
                    });
                }

                if let Some(guard) = transition_guard {
                    guard.finish_after_paint();
                }

                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        if ws.geom_gen != geom_token {
                            return;
                        }
                        if let Some(morph) = ws.shell_morph.as_mut() {
                            let release_at = Instant::now();
                            morph.hold_at_start = false;
                            morph.started_at = release_at;
                            morph.last_step_at = release_at;
                        }
                        ws.schedule_animation_frame(window, cx);
                        cx.notify();
                    });
                    window.refresh();
                });
            }));
        } else {
            self.pre_settings_origin = None;
            self.settings_settled_origin = None;
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            self.page = ActivePage::Settings;
            self.start_page_transition(true, cx);
            cx.notify();
        }
    }

    pub fn exit_settings(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.page == ActivePage::History {
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        self.page = ActivePage::History;
        self.is_focused = true;
        self.stage = FloatingStage::FullPanel;

        let cur_h = self.current_visual_height(window);
        let slim_restore = self.history.read(cx).is_slim();
        let need_refresh = self.history_snapshot_dirty;
        self.history_snapshot_dirty = false;
        let palette = self.rendered_palette.clone();
        self.history.update(cx, |h, cx| {
            h.set_animated_palette(palette, cx);
            if need_refresh {
                h.refresh_items(cx);
            }
            h.focus_search(window, cx);
        });

        if self.was_slim_before_settings || slim_restore {
            let dual_w = self.dual_width();
            let slim_w = self.slim_width();
            let scale = window.scale_factor().max(0.5);
            let (cur_origin, phys_dual_w, phys_cur_h, start_dual_w) =
                Self::current_physical_visual_metrics(window, dual_w, cur_h, scale);
            let phys_slim_w = (slim_w * scale).round() as i32;
            let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
            let work_area = own_window_monitor_work_area();
            let (target_origin, to_x, to_y) = if let Some(origin) = cur_origin {
                let (tx, ty, lx, ly) = compute_slim_collapse_target(
                    origin,
                    self.settings_settled_origin,
                    self.pre_settings_origin,
                    work_area,
                    (phys_dual_w, phys_slim_w, phys_cur_h, phys_margin),
                    scale,
                );
                (Some((tx, ty)), lx, ly)
            } else {
                (None, 0.0, 0.0)
            };
            self.was_slim_before_settings = false;
            self.pre_settings_origin = None;
            self.settings_settled_origin = None;

            self.shell_morph = Some(ShellMorphAnim {
                from_x: 0.0,
                from_y: 0.0,
                from_w: start_dual_w,
                from_h: cur_h,
                from_r: LayoutSpec::WINDOW_RADIUS,
                to_x,
                to_y,
                to_w: slim_w,
                to_h: cur_h,
                to_r: LayoutSpec::WINDOW_RADIUS,
                inner_w: slim_w,
                inner_h: cur_h,
                fade_content: false,
                fluid_drawer: None,
                hold_at_start: false,
                glide_window: None,
                completion: MorphCompletion::ShrinkToPanel {
                    target_origin,
                    target_width: slim_w,
                    target_height: cur_h,
                    apply_slim: None,
                },
                spring: Some(SpringState::new(0.0, 1.0, SpringConfig::drawer())),
                last_step_at: Instant::now(),
                started_at: Instant::now(),
                duration_ms: MotionSpec::DRAWER_COLLAPSE_MS,
            });
            self.schedule_animation_frame(window, cx);
            cx.notify();
        } else {
            self.was_slim_before_settings = false;
            self.pre_settings_origin = None;
            self.settings_settled_origin = None;
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            self.start_page_transition(false, cx);
            cx.notify();
        }
    }

    /// Smoothly morphs the active floating panel (`328x420` slim or `680x420` dual) directly
    /// into the `38x58` vertical oval mini-capsule (`220ms` zero-reflow GPU morph + landing bounce),
    /// converging to the exact physical capsule coordinates without any end-of-animation jump.
    pub fn enter_mini_capsule_idle(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.stage == FloatingStage::MiniCapsuleIdle {
            return;
        }
        if self.shell_morph.is_some_and(|m| m.is_closing_to_idle()) {
            return;
        }
        self.commit_user_resize_if_armed(window, cx);
        self.is_focused = false;
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.suppress_hover_until_leave = self.is_pointer_over;
        self.capsule_hover_pop_start = None;
        self.page_transition = None;
        let prev_morph = self.shell_morph;
        let _ = self.cancel_pending_geometry();
        self.history
            .update(cx, |h, cx| h.set_drawer_transition(None, cx));
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_hidden();
        }

        let now = Instant::now();
        let scale = window.scale_factor().max(0.5);
        let cur_h = self.current_visual_height(window);
        let fallback_w = if self.page == ActivePage::Settings || !self.history.read(cx).is_slim() {
            self.dual_width()
        } else {
            self.slim_width()
        };
        let actual_w =
            (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
        let cur_w =
            if (AppConfig::SLIM_WIDTH_MIN..=AppConfig::DUAL_WIDTH_MAX + 4.0).contains(&actual_w) {
                actual_w
            } else {
                fallback_w
            };
        let (from_x, from_y, from_w, from_h, from_r) = if let Some(m) = prev_morph {
            let (cx_loc, cy_loc, cw, ch, cr, _, _) = m.sample(now);
            (cx_loc, cy_loc, cw, ch, cr)
        } else {
            (0.0, 0.0, cur_w, cur_h, LayoutSpec::WINDOW_RADIUS)
        };

        let phys_cap_margin = (CAPSULE_DOCK_MARGIN_LOGICAL * scale).round() as i32;
        let phys_overhang = (CAPSULE_OVERHANG_ALLOWANCE_LOGICAL * scale).round() as i32;
        let (default_cap_w, default_cap_h) = self.capsule_placement.capsule_logical_size();

        let (target_vis_origin, to_x, to_y, cap_w, cap_h, glide_window) =
            if let (Some(panel_rect), Some(work)) =
                (own_window_visual_rect(), own_window_monitor_work_area())
            {
                let plan = compute_capsule_collapse_plan(
                    ScreenRect::from_tuple(panel_rect),
                    ScreenRect::from_tuple(work),
                    self.capsule_placement,
                    phys_cap_margin,
                    phys_overhang,
                    scale,
                );
                self.capsule_placement = plan.updated_placement;
                (
                    Some((plan.cap_x, plan.cap_y)),
                    plan.to_local_x,
                    plan.to_local_y,
                    plan.cap_logical_w,
                    plan.cap_logical_h,
                    plan.glide_window,
                )
            } else {
                (
                    None,
                    cur_w - default_cap_w,
                    (cur_h - default_cap_h) * 0.5,
                    default_cap_w,
                    default_cap_h,
                    None,
                )
            };

        self.shell_morph = Some(ShellMorphAnim {
            from_x,
            from_y,
            from_w,
            from_h,
            from_r,
            to_x,
            to_y,
            to_w: cap_w,
            to_h: cap_h,
            to_r: CAPSULE_IDLE_RADIUS,
            inner_w: cur_w,
            inner_h: cur_h,
            fade_content: true,
            fluid_drawer: None,
            hold_at_start: false,
            glide_window,
            completion: MorphCompletion::ShrinkToCapsuleIdle {
                target_vis_origin,
                capsule_w: cap_w,
                capsule_h: cap_h,
            },
            spring: None,
            last_step_at: now,
            started_at: now,
            duration_ms: MotionSpec::CAPSULE_COLLAPSE_MS,
        });
        self.schedule_animation_frame(window, cx);
        cx.notify();
    }

    /// Returns `true` when resting peacefully in mini-capsule standby with no active animations.
    pub fn is_quiet_capsule_idle(&self) -> bool {
        self.stage == FloatingStage::MiniCapsuleIdle
            && !self.is_pointer_over
            && self.shell_morph.is_none()
            && self.capsule_hover_pop_start.is_none()
            && self.capsule_scale_spring.is_none()
            && self.capsule_pulse_start.is_none()
            && self.page_transition.is_none()
    }

    /// Releases any retained full-resolution preview image from `HistoryPanel` for immediate GPU
    /// memory reclamation when collapsing to capsule standby or hiding.
    pub fn release_full_preview_image(&mut self, cx: &mut Context<'_, Self>) -> Option<Arc<Image>> {
        self.history
            .update(cx, |h, _cx| h.release_full_preview_image())
    }

    /// Tier-1 (10s standby) reclamation: drops lazy `SettingsView`, `HistoryPanel` parsed preview
    /// `item_cache`, full-resolution preview image, and text editor buffers.
    pub fn reclaim_light_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Arc<Image>> {
        if self.page == ActivePage::History {
            self.settings = None;
        }
        self.history
            .update(cx, |h, cx| h.reclaim_light_idle_caches(window, cx))
    }

    /// Tier-2 (60s deep standby) reclamation: runs Tier-1 cleanup and returns any retained preview
    /// `Arc<Image>` handle for explicit GPU atlas release.
    pub fn reclaim_deep_idle_caches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Arc<Image>> {
        if self.page == ActivePage::History {
            self.settings = None;
        }
        self.history
            .update(cx, |h, cx| h.reclaim_deep_idle_caches(window, cx))
    }

    /// Expands cleanly from the `38x58` mini-capsule directly into the full slim (`328x420`)
    /// or dual-pane (`680x420`) floating panel using exact local `(from_x, from_y) -> (0, 0)`
    /// coordinates pre-committed prior to `SetWindowPos`, eliminating any first-frame flash.
    pub fn restore_full_panel(
        &mut self,
        allow_expand: bool,
        from_hover: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let now = Instant::now();
        if !from_hover {
            self.is_focused = true;
            self.hover_expanded_panel = false;
        }
        self.hover_entered_at = None;
        self.hover_left_at = None;
        self.capsule_hover_pop_start = None;
        self.capsule_scale_spring = None;

        // If currently morphing back down to the mini-capsule (or awaiting the post-morph
        // microtask while `locked_shell_rect` is still set), cancel and reverse seamlessly in place.
        if allow_expand
            && self.stage == FloatingStage::FullPanel
            && (self.shell_morph.is_some_and(|m| m.is_closing_to_idle())
                || self.locked_shell_rect.is_some())
        {
            self.suppress_hover_until_leave = false;
            let (cx_loc, cy_loc, cw, ch, cr) = if let Some(m) = self.shell_morph {
                let (x, y, w, h, r, _, _) = m.sample(now);
                (x, y, w, h, r)
            } else if let Some((lx, ly, lw, lh)) = self.locked_shell_rect {
                (lx, ly, lw, lh, CAPSULE_IDLE_RADIUS)
            } else {
                (
                    0.0,
                    0.0,
                    CAPSULE_IDLE_WIDTH,
                    CAPSULE_IDLE_HEIGHT,
                    CAPSULE_IDLE_RADIUS,
                )
            };
            let _ = self.cancel_pending_geometry();
            if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                sm.mark_shown();
            }
            let target_w = if self.page == ActivePage::Settings || !self.history.read(cx).is_slim()
            {
                self.dual_width()
            } else {
                self.slim_width()
            };
            let target_h = self.base_height_for_monitor(window.scale_factor());
            if from_hover {
                self.hover_expanded_panel = true;
            }
            self.shell_morph = Some(ShellMorphAnim {
                from_x: cx_loc,
                from_y: cy_loc,
                from_w: cw,
                from_h: ch,
                from_r: cr,
                to_x: 0.0,
                to_y: 0.0,
                to_w: target_w,
                to_h: target_h,
                to_r: LayoutSpec::WINDOW_RADIUS,
                inner_w: target_w,
                inner_h: target_h,
                fade_content: true,
                fluid_drawer: None,
                hold_at_start: false,
                glide_window: None,
                completion: MorphCompletion::None,
                spring: None,
                last_step_at: now,
                started_at: now,
                duration_ms: MotionSpec::FULL_EXPAND_MS,
            });
            self.schedule_animation_frame(window, cx);
            cx.notify();
            return;
        }

        let was_standby = self.stage != FloatingStage::FullPanel;
        if !was_standby || !allow_expand || self.pending_stage_transition {
            cx.notify();
            return;
        }

        let geom_token = self.cancel_pending_geometry();
        self.pending_stage_transition = true;
        self.hover_expanded_panel = from_hover;
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_shown();
        }

        let (start_w, start_h) = self.capsule_placement.capsule_logical_size();
        let start_r = CAPSULE_IDLE_RADIUS;

        let target_w = if self.page == ActivePage::Settings || !self.history.read(cx).is_slim() {
            self.dual_width()
        } else {
            self.slim_width()
        };
        let scale = window.scale_factor().max(0.5);
        let target_h = self.base_height_for_monitor(scale);
        let win_handle = window.window_handle();
        let phys_w = (target_w * scale).round() as i32;
        let phys_h = (target_h * scale).round() as i32;
        let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;

        let cfg = self.runtime.snapshot_config();
        let all_monitors = all_monitor_work_areas();
        let (caret_rect, caret_work_area) = capture_caret_context(cfg.popup_position);
        let (target_panel_origin, from_x, from_y) = if !from_hover
            && cfg.popup_position != WindowPopupPosition::AutoEdge
            && let Some((px_x, px_y)) = compute_popup_visual_origin(PopupPositionInput {
                mode: cfg.popup_position,
                phys_w,
                phys_h,
                margin: phys_margin,
                cursor_pos: cursor_screen_pos(),
                cursor_work_area: cursor_monitor_work_area(),
                caret_rect,
                caret_work_area,
                remembered_origin: cfg.remembered_window_origin,
                fallback_work_area: own_window_monitor_work_area(),
                all_work_areas: &all_monitors,
            }) {
            (Some((px_x, px_y)), 0.0, 0.0)
        } else if let (Some(cap_rect), Some(work)) =
            (own_window_visual_rect(), own_window_monitor_work_area())
        {
            let (px_x, px_y, new_free_offset) = compute_panel_bounds_from_capsule(
                ScreenRect::from_tuple(cap_rect),
                ScreenRect::from_tuple(work),
                self.capsule_placement,
                self.free_capsule_panel_offset,
                phys_w,
                phys_h,
                phys_margin,
            );
            if new_free_offset.is_some() {
                self.free_capsule_panel_offset = new_free_offset;
            }
            let lx = (cap_rect.0 - px_x) as f32 / scale;
            let ly = (cap_rect.1 - px_y) as f32 / scale;
            (Some((px_x, px_y)), lx, ly)
        } else {
            (None, 0.0, 0.0)
        };

        self.window_geom_task = Some(cx.spawn(async move |this, cx| {
            // Step 1: Pre-commit FullPanel stage and exact `(from_x, from_y)` morph into memory
            // before calling `SetWindowPos`, so the synchronous Win32 `WM_SIZE` repaint renders
            // the capsule silhouette at the exact physical screen coordinates with 0.0px shift.
            let mut still_valid = false;
            let _ = win_handle.update(cx, |_, _, cx| {
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    still_valid = true;
                    ws.pending_stage_transition = false;
                    ws.locked_shell_rect = None;
                    ws.stage = FloatingStage::FullPanel;
                    if ws.page == ActivePage::History && ws.history_snapshot_dirty {
                        ws.history_snapshot_dirty = false;
                        ws.history.update(cx, |h, cx| h.refresh_items(cx));
                    }
                    ws.shell_morph = Some(ShellMorphAnim {
                        from_x,
                        from_y,
                        from_w: start_w,
                        from_h: start_h,
                        from_r: start_r,
                        to_x: 0.0,
                        to_y: 0.0,
                        to_w: target_w,
                        to_h: target_h,
                        to_r: LayoutSpec::WINDOW_RADIUS,
                        inner_w: target_w,
                        inner_h: target_h,
                        fade_content: true,
                        fluid_drawer: None,
                        hold_at_start: false,
                        glide_window: None,
                        completion: MorphCompletion::None,
                        spring: None,
                        last_step_at: Instant::now(),
                        started_at: Instant::now(),
                        duration_ms: MotionSpec::FULL_EXPAND_MS,
                    });
                });
            });
            if !still_valid {
                return;
            }

            // Step 2: Atomically relocate and resize the native HWND in one `SetWindowPos` call.
            sync_native_shadow_region_scaled(scale, LayoutSpec::WINDOW_RADIUS);
            let placed = if let Some((px_x, px_y)) = target_panel_origin {
                apply_own_window_visual_bounds(px_x, px_y, phys_w, phys_h, None)
            } else {
                resize_own_window_clamped(phys_w, phys_h, None, phys_margin).is_some()
            };
            if placed {
                flush_own_window_paint();
            } else {
                let _ = win_handle.update(cx, |_, window, _| {
                    resize_visual_window(window, target_w, target_h);
                });
            }

            // Step 3: Activate focus (when non-hover) and kick off VSync animation frames.
            let _ = win_handle.update(cx, |_, window, cx| {
                let mut active_gen = false;
                let _ = this.update(cx, |ws, cx| {
                    if ws.geom_gen != geom_token {
                        return;
                    }
                    active_gen = true;
                    if !from_hover {
                        if ws.page == ActivePage::Settings {
                            if let Some(settings) = &ws.settings {
                                settings.update(cx, |s, cx| s.focus_self(window, cx));
                            }
                        } else {
                            ws.history.update(cx, |h, cx| h.focus_search(window, cx));
                        }
                    }
                    ws.schedule_animation_frame(window, cx);
                    cx.notify();
                });
                if active_gen && !from_hover {
                    window.activate_window();
                }
                if active_gen {
                    window.refresh();
                }
            });
        }));
    }

    pub fn tick_capsule_hover(
        &mut self,
        now: Instant,
        effective_over: Option<bool>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if is_blind_dragging() {
            return false;
        }
        let mut left_window = false;
        if let Some(over) = effective_over
            && self.is_pointer_over != over
        {
            self.is_pointer_over = over;
            if over {
                if !self.suppress_hover_until_leave {
                    self.hover_entered_at = Some(now);
                    self.hover_left_at = None;
                    if self.stage == FloatingStage::MiniCapsuleIdle
                        && !self.pending_stage_transition
                    {
                        self.capsule_hover_pop_start = Some(now);
                        self.capsule_scale_spring = None;
                        self.schedule_animation_frame(window, cx);
                    } else if self.stage == FloatingStage::FullPanel
                        && self.capsule_expand_trigger == CapsuleExpandTrigger::Hover
                        && self.shell_morph.is_some_and(|m| m.is_closing_to_idle())
                    {
                        self.restore_full_panel(true, true, window, cx);
                    }
                }
            } else {
                left_window = true;
                self.suppress_hover_until_leave = false;
                self.hover_left_at = Some(now);
                self.hover_entered_at = None;
                if self.stage == FloatingStage::MiniCapsuleIdle {
                    self.capsule_hover_pop_start = None;
                }
            }
            cx.notify();
        }

        if self.pending_stage_transition {
            return left_window;
        }

        match self.stage {
            FloatingStage::MiniCapsuleIdle => {
                if self.capsule_expand_trigger == CapsuleExpandTrigger::Hover
                    && self.is_pointer_over
                    && !self.suppress_hover_until_leave
                    && let Some(entered) = self.hover_entered_at
                    && now.duration_since(entered)
                        >= Duration::from_millis(MotionSpec::CAPSULE_HOVER_OPEN_MS)
                {
                    self.restore_full_panel(true, true, window, cx);
                }
            }
            FloatingStage::FullPanel => {
                let already_closing = self.shell_morph.is_some_and(|m| m.is_closing_to_idle());
                let editing = self.history.read(cx).is_editing_inline();
                if self.hover_expanded_panel
                    && !self.window_pinned
                    && !self.is_focused
                    && !self.is_on_settings()
                    && !editing
                    && !already_closing
                    && !self.is_pointer_over
                    && let Some(left) = self.hover_left_at
                    && now.duration_since(left) >= Duration::from_millis(CAPSULE_LEAVE_COLLAPSE_MS)
                {
                    self.enter_mini_capsule_idle(window, cx);
                }
            }
        }
        left_window
    }

    pub fn refresh_events(
        &mut self,
        history_changed: bool,
        config_changed: bool,
        update_changed: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if config_changed {
            let cfg = self.runtime.snapshot_config();
            self.capsule_expand_trigger = cfg.capsule_expand_trigger;
            self.sync_theme_transition(window, cx);
            let next_scale_pct = cfg.normalized_ui_scale_percent();
            if next_scale_pct != self.active_ui_scale_percent {
                self.active_ui_scale_percent = next_scale_pct;
                if self.stage == FloatingStage::FullPanel {
                    let target_w =
                        if self.page == ActivePage::Settings || !self.history.read(cx).is_slim() {
                            self.dual_width()
                        } else {
                            self.slim_width()
                        };
                    let target_h = self.base_height_for_monitor(window.scale_factor());
                    self.schedule_clamped_resize(target_w, target_h, None, false, window, cx);
                }
            }
            self.history.update(cx, |view, cx| {
                view.refresh_locale_placeholders(window, cx);
                view.refresh_items(cx);
            });
            if let Some(settings) = &self.settings {
                settings.update(cx, |view, cx| {
                    view.refresh_locale_placeholders(window, cx);
                });
            }
        }

        if history_changed {
            if self.stage == FloatingStage::MiniCapsuleIdle {
                self.history_snapshot_dirty = true;
                self.capsule_pulse_start = Some(Instant::now());
                self.schedule_animation_frame(window, cx);
            } else if self.page == ActivePage::Settings {
                self.history_snapshot_dirty = true;
                if let Some(settings) = &self.settings {
                    settings.update(cx, |view, cx| {
                        view.refresh_active_tab_metrics();
                        cx.notify();
                    });
                }
            } else {
                self.history_snapshot_dirty = false;
                self.history.update(cx, |view, cx| {
                    view.refresh_items(cx);
                });
            }
        } else if update_changed {
            self.history.update(cx, |_, cx| cx.notify());
            if let Some(settings) = &self.settings {
                settings.update(cx, |_, cx| cx.notify());
            }
        } else if self.page == ActivePage::Settings
            && let Some(settings) = &self.settings
        {
            settings.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }
}

impl Render for AppWorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.render_count = self.render_count.wrapping_add(1);
        let now = Instant::now();
        if !self.has_active_animations() {
            let cfg = self.runtime.snapshot_config();
            let resolved = ThemeSignature::from_config(&cfg, window.appearance());
            if resolved != self.active_theme_sig && self.theme_transition.is_none() {
                self.sync_theme_transition(window, cx);
            }
        }

        self.schedule_animation_frame(window, cx);

        let palette = self.rendered_palette.clone();
        let is_capsule_mode = self.stage == FloatingStage::MiniCapsuleIdle;

        // Track user-resized full-panel dimensions strictly while `USER_RESIZE_ARMED` is active
        // (armed by dragging one of the 8 resize handles) so programmatic slim/dual toggles,
        // capsule transitions, or settings switches can never overwrite persisted custom sizes.
        if !is_capsule_mode
            && !self.is_morphing_or_locked()
            && USER_RESIZE_ARMED.load(Ordering::Acquire)
        {
            let observed_h =
                (f32::from(window.viewport_size().height) - window_shadow_margin() * 2.0).round();
            if observed_h >= AppConfig::WINDOW_HEIGHT_MIN {
                let clamped_h = AppConfig::clamp_window_height(observed_h);
                if (clamped_h - self.base_height()).abs() >= 1.0
                    && (clamped_h - self.last_observed_visual_height).abs() >= 1.0
                {
                    self.last_observed_visual_height = clamped_h;
                    self.pending_height_persist = Some(clamped_h);
                }
            }

            let cur_is_slim = self.page == ActivePage::History && self.history.read(cx).is_slim();
            let observed_w =
                (f32::from(window.viewport_size().width) - window_shadow_margin() * 2.0).round();
            let (configured_w, clamped_w) = if cur_is_slim {
                (self.slim_width(), AppConfig::clamp_slim_width(observed_w))
            } else {
                (self.dual_width(), AppConfig::clamp_dual_width(observed_w))
            };
            if observed_w >= 80.0
                && (clamped_w - configured_w).abs() >= 1.0
                && (cur_is_slim != self.last_observed_width_is_slim
                    || (clamped_w - self.last_observed_visual_width).abs() >= 1.0)
            {
                self.last_observed_width_is_slim = cur_is_slim;
                self.last_observed_visual_width = clamped_w;
                self.pending_width_persist = Some((cur_is_slim, clamped_w));
            }
        }

        let morph_sample = self.shell_morph.map(|m| (m, m.sample(now)));
        let locked_rect = self.locked_shell_rect;

        let capsule_scale = if self.stage == FloatingStage::MiniCapsuleIdle {
            if let Some(pop_start) = self.capsule_hover_pop_start {
                let t = (now.saturating_duration_since(pop_start).as_secs_f32() * 1000.0
                    / MotionSpec::CAPSULE_HOVER_SPRING_MS)
                    .clamp(0.0, 1.0);
                1.0 + (MotionSpec::CAPSULE_HOVER_ICON_SCALE - 1.0) * spring_overshoot(t)
            } else if let Some((mut spring, last_at)) = self.capsule_scale_spring {
                let dt = now.saturating_duration_since(last_at).as_secs_f32();
                spring.step(dt).clamp(0.88, 1.12)
            } else {
                1.0
            }
        } else {
            1.0
        };

        let morph_content_opacity = match morph_sample {
            Some((m, (_, _, _, _, _, p, _))) if m.fade_content => {
                if m.is_closing_to_idle() {
                    (1.0 - p * 1.35).clamp(0.0, 1.0)
                } else {
                    (0.22 + p * 0.78).clamp(0.0, 1.0)
                }
            }
            _ => 1.0,
        };

        let capsule_pulse_strength = if self.stage == FloatingStage::MiniCapsuleIdle {
            self.capsule_pulse_start.map_or(0.0, |start| {
                let t = (now.saturating_duration_since(start).as_secs_f32() * 1000.0
                    / CAPSULE_PULSE_MS)
                    .clamp(0.0, 1.0);
                if t < 0.25 {
                    t / 0.25
                } else {
                    1.0 - (t - 0.25) / 0.75
                }
            })
        } else {
            0.0
        };

        let body: AnyElement = match self.stage {
            FloatingStage::MiniCapsuleIdle => {
                let act = Rc::clone(&self.on_action);
                render_idle_mini_capsule(
                    self.capsule_placement.is_horizontal(),
                    capsule_scale,
                    1.0,
                    capsule_pulse_strength,
                    &palette,
                    Rc::new(move || act(ShellAction::CapsuleExpandFull)),
                )
            }
            FloatingStage::FullPanel => {
                let base_content = match self.page {
                    ActivePage::History => self.history.clone().into_any_element(),
                    ActivePage::Settings => self.settings.clone().map_or_else(
                        || self.history.clone().into_any_element(),
                        |s| s.into_any_element(),
                    ),
                };
                let content_with_morph = if let Some((m, _)) = morph_sample {
                    if m.fluid_drawer.is_some() {
                        div()
                            .size_full()
                            .opacity(morph_content_opacity)
                            .child(base_content)
                            .into_any_element()
                    } else {
                        div()
                            .w(px(m.inner_w))
                            .h(px(m.inner_h))
                            .flex_shrink_0()
                            .opacity(morph_content_opacity)
                            .child(base_content)
                            .into_any_element()
                    }
                } else if self.locked_shell_hide_content {
                    div()
                        .size_full()
                        .opacity(0.0)
                        .child(base_content)
                        .into_any_element()
                } else {
                    base_content
                };
                if let Some(tr) = self.page_transition {
                    let p = tr.eased_progress(now);
                    let offset_x = if tr.to_settings {
                        lerp_f32(MotionSpec::SETTINGS_ENTER_SLIDE_X, 0.0, p)
                    } else {
                        lerp_f32(MotionSpec::SETTINGS_EXIT_SLIDE_X, 0.0, p)
                    };
                    div()
                        .relative()
                        .left(px(offset_x))
                        .size_full()
                        .opacity(p)
                        .child(content_with_morph)
                        .into_any_element()
                } else {
                    content_with_morph
                }
            }
        };

        let shell_radius = if let Some((_, (_, _, _, _, r, _, _))) = morph_sample {
            r
        } else {
            match self.stage {
                FloatingStage::MiniCapsuleIdle => 999.0,
                FloatingStage::FullPanel => LayoutSpec::WINDOW_RADIUS,
            }
        };

        let capsule_glass = if is_capsule_mode {
            Some(capsule_liquid_glass_style(
                palette.is_dark,
                self.is_pointer_over,
                is_blind_dragging(),
                capsule_pulse_strength,
            ))
        } else {
            None
        };

        let shell_shadows = capsule_glass
            .as_ref()
            .map_or_else(|| palette.window_shadows(), |glass| glass.shadows.clone());

        let mut shell_el = div()
            .id("clipboardx-window-shell")
            .font_family(crate::theme::ui_font_family())
            .rounded(px(shell_radius))
            .bg(if let Some(glass) = capsule_glass {
                glass.bg
            } else {
                palette.bg_window.into()
            })
            .shadow(shell_shadows)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &gpui_kit::MouseDownEvent, window, _| {
                    this.hover_open_task = None;
                    this.drag_velocity.reset();
                    if let Some(pos) = cursor_screen_pos() {
                        this.drag_velocity.record(pos, Instant::now());
                    }
                    this.drag.on_mouse_down(ev.position, window.scale_factor());
                    (this.on_action)(ShellAction::WakeStandby);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev, window, cx| {
                if this.drag.on_mouse_move(ev, window) {
                    if let Some(pos) = cursor_screen_pos() {
                        this.drag_velocity.record(pos, Instant::now());
                    }
                    if this.shell_morph.is_some() || this.hover_open_task.is_some() {
                        let _ = this.cancel_pending_geometry();
                        this.history
                            .update(cx, |h, cx| h.set_drawer_transition(None, cx));
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_blind_drag(window, cx);
                }),
            )
            .child(
                div()
                    .size_full()
                    .rounded(px(shell_radius))
                    .overflow_hidden()
                    .child(body),
            )
            .when(
                !is_capsule_mode && locked_rect.is_none() && morph_sample.is_none(),
                |el| el.children(window_resize_handles()),
            );

        // Direct native WM_MOUSEMOVE / toolkit hover listener: wakes capsule expansion with 0ms
        // latency instead of waiting for the 60ms background poll (and remains 100% immune to
        // Windows UIPI `GetCursorPos` restrictions when an elevated app holds foreground focus).
        shell_el = shell_el.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
            let now = Instant::now();
            if *hovered {
                if this.stage == FloatingStage::MiniCapsuleIdle {
                    this.runtime.remember_foreground_window();
                    (this.on_action)(ShellAction::WakeStandby);
                    this.is_pointer_over = true;
                    if !this.suppress_hover_until_leave
                        && !this.pending_stage_transition
                        && !is_blind_dragging()
                    {
                        this.hover_entered_at = Some(now);
                        this.hover_left_at = None;
                        this.capsule_hover_pop_start = Some(now);
                        this.capsule_scale_spring = None;
                        this.schedule_animation_frame(window, cx);
                        if this.capsule_expand_trigger == CapsuleExpandTrigger::Hover {
                            let geom_token = this.geom_gen;
                            let win_handle = window.window_handle();
                            this.hover_open_task = Some(cx.spawn(async move |weak, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(MotionSpec::CAPSULE_HOVER_OPEN_MS))
                                    .await;
                                let _ = win_handle.update(cx, |_, window, cx| {
                                    let _ = weak.update(cx, |ws, cx| {
                                        if ws.geom_gen == geom_token
                                            && ws.stage == FloatingStage::MiniCapsuleIdle
                                            && ws.is_pointer_over
                                            && !ws.suppress_hover_until_leave
                                            && !ws.pending_stage_transition
                                            && !is_blind_dragging()
                                            && ws.capsule_expand_trigger
                                                == CapsuleExpandTrigger::Hover
                                        {
                                            ws.restore_full_panel(true, true, window, cx);
                                        }
                                    });
                                });
                            }));
                        }
                        cx.notify();
                    }
                } else if !this.is_pointer_over {
                    this.is_pointer_over = true;
                    this.hover_entered_at = Some(now);
                    this.hover_left_at = None;
                    cx.notify();
                }
            } else if this.stage == FloatingStage::MiniCapsuleIdle {
                this.hover_open_task = None;
                this.is_pointer_over = false;
                this.suppress_hover_until_leave = false;
                this.hover_left_at = Some(now);
                this.hover_entered_at = None;
                this.capsule_hover_pop_start = None;
                if let Some((ref mut spring, _)) = this.capsule_scale_spring {
                    spring.retarget(1.0);
                }
                cx.notify();
            } else if is_cursor_over_own_window().is_none() && this.is_pointer_over {
                this.is_pointer_over = false;
                this.suppress_hover_until_leave = false;
                this.hover_left_at = Some(now);
                this.hover_entered_at = None;
                cx.notify();
            }
        }));

        let scale = window.scale_factor().max(0.5);
        if let Some((lx, ly, lw, lh)) = locked_rect {
            shell_el = shell_el
                .absolute()
                .left(px(snap_to_physical_px(window_shadow_margin() + lx, scale)))
                .top(px(snap_to_physical_px(window_shadow_margin() + ly, scale)))
                .w(px(snap_to_physical_px(lw, scale)))
                .h(px(snap_to_physical_px(lh, scale)));
        } else if let Some((_, (mx, my, mw, mh, _, _, _))) = morph_sample {
            shell_el = shell_el
                .absolute()
                .left(px(snap_to_physical_px(window_shadow_margin() + mx, scale)))
                .top(px(snap_to_physical_px(window_shadow_margin() + my, scale)))
                .w(px(snap_to_physical_px(mw, scale)))
                .h(px(snap_to_physical_px(mh, scale)));
        } else {
            shell_el = shell_el.relative().size_full();
        }

        div()
            .id("clipboardx-shadow-host")
            .relative()
            .size_full()
            .p(px(window_shadow_margin()))
            .bg(gpui_kit::transparent_black())
            .on_mouse_move(cx.listener(|this, ev, window, cx| {
                if this.drag.on_mouse_move(ev, window) {
                    if let Some(pos) = cursor_screen_pos() {
                        this.drag_velocity.record(pos, Instant::now());
                    }
                    if this.shell_morph.is_some() || this.hover_open_task.is_some() {
                        let _ = this.cancel_pending_geometry();
                        this.history
                            .update(cx, |h, cx| h.set_drawer_transition(None, cx));
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_blind_drag(window, cx);
                }),
            )
            .child(shell_el)
    }
}

fn window_resize_handles() -> Vec<AnyElement> {
    const EDGE: f32 = 4.0;
    const CORNER: f32 = 10.0;

    vec![
        resize_handle(
            "resize-n",
            WindowResizeEdge::Top,
            ResizeEdge::Top,
            CursorStyle::ResizeUpDown,
            |d| d.top_0().left(px(CORNER)).right(px(CORNER)).h(px(EDGE)),
        ),
        resize_handle(
            "resize-s",
            WindowResizeEdge::Bottom,
            ResizeEdge::Bottom,
            CursorStyle::ResizeUpDown,
            |d| d.bottom_0().left(px(CORNER)).right(px(CORNER)).h(px(EDGE)),
        ),
        resize_handle(
            "resize-w",
            WindowResizeEdge::Left,
            ResizeEdge::Left,
            CursorStyle::ResizeLeftRight,
            |d| d.left_0().top(px(CORNER)).bottom(px(CORNER)).w(px(EDGE)),
        ),
        resize_handle(
            "resize-e",
            WindowResizeEdge::Right,
            ResizeEdge::Right,
            CursorStyle::ResizeLeftRight,
            |d| d.right_0().top(px(CORNER)).bottom(px(CORNER)).w(px(EDGE)),
        ),
        resize_handle(
            "resize-nw",
            WindowResizeEdge::TopLeft,
            ResizeEdge::TopLeft,
            CursorStyle::ResizeUpLeftDownRight,
            |d| d.top_0().left_0().size(px(CORNER)),
        ),
        resize_handle(
            "resize-ne",
            WindowResizeEdge::TopRight,
            ResizeEdge::TopRight,
            CursorStyle::ResizeUpRightDownLeft,
            |d| d.top_0().right_0().size(px(CORNER)),
        ),
        resize_handle(
            "resize-sw",
            WindowResizeEdge::BottomLeft,
            ResizeEdge::BottomLeft,
            CursorStyle::ResizeUpRightDownLeft,
            |d| d.bottom_0().left_0().size(px(CORNER)),
        ),
        resize_handle(
            "resize-se",
            WindowResizeEdge::BottomRight,
            ResizeEdge::BottomRight,
            CursorStyle::ResizeUpLeftDownRight,
            |d| d.bottom_0().right_0().size(px(CORNER)),
        ),
    ]
}

fn resize_handle(
    id: &'static str,
    native_edge: WindowResizeEdge,
    gpui_edge: ResizeEdge,
    cursor: CursorStyle,
    position: impl FnOnce(gpui_kit::Stateful<gpui_kit::Div>) -> gpui_kit::Stateful<gpui_kit::Div>,
) -> AnyElement {
    position(div().id(id).absolute().cursor(cursor))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            reset_blind_drag_click_guard();
            USER_RESIZE_ARMED.store(true, Ordering::Release);
            cx.stop_propagation();
            policy::start_borderless_window_resize(native_edge, gpui_edge, window);
        })
        .into_any_element()
}

/// Progressive memory reclamation tiers while resting quietly in capsule or tray standby.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleReclaimTier {
    /// Active panel or quiet for `< 10s`.
    Active,
    /// Quiet for `>= 10s`: lazy `SettingsView`, `item_cache` parsed previews, and editor buffers cleared.
    LightReclaimed,
    /// Quiet for `>= 60s`: hidden hover preview HWND destroyed, GPU thumbnail atlas dropped,
    /// SQLite page caches shrunk, and OS working set trimmed.
    DeepReclaimed,
}

/// Evaluates whether a quiet standby duration crosses into the next reclamation tier.
fn next_idle_reclaim_tier(
    current: IdleReclaimTier,
    idle_elapsed: Duration,
) -> Option<IdleReclaimTier> {
    match current {
        IdleReclaimTier::Active if idle_elapsed >= Duration::from_secs(IDLE_LIGHT_RECLAIM_SECS) => {
            Some(IdleReclaimTier::LightReclaimed)
        }
        IdleReclaimTier::LightReclaimed
            if idle_elapsed >= Duration::from_secs(IDLE_DEEP_RECLAIM_SECS) =>
        {
            Some(IdleReclaimTier::DeepReclaimed)
        }
        _ => None,
    }
}

/// Adaptive event-pump interval policy that runs at 60Hz during active pointer/hotkey gestures
/// and backs off progressively in quiet capsule/tray standby to eliminate idle CPU wakeups.
fn compute_standby_poll_interval(
    active_gesture: bool,
    quiet_standby: bool,
    tier: IdleReclaimTier,
) -> Duration {
    if active_gesture {
        Duration::from_millis(16)
    } else if !quiet_standby {
        Duration::from_millis(32)
    } else {
        match tier {
            IdleReclaimTier::Active => Duration::from_millis(120),
            IdleReclaimTier::LightReclaimed => Duration::from_millis(240),
            IdleReclaimTier::DeepReclaimed => Duration::from_millis(360),
        }
    }
}

/// Computes the physical screen rectangle of the hover preview card using the exact same layout
/// rules as `position_hover_preview_popup` so the Safe Hover Triangle matches the on-screen card.
fn compute_hover_card_screen_rect(
    main_rect: (i32, i32, i32, i32),
    work_area: Option<(i32, i32, i32, i32)>,
    placement: HoverPopupPlacement,
    on_left: bool,
) -> HoverCardRect {
    let (main_l, main_t, main_r, main_b) = main_rect;
    let gap = placement.gap_phys.max(0);
    let canvas_h = placement.phys_canvas_h.max(24);
    let card_w = placement
        .phys_card_w
        .clamp(24, placement.phys_canvas_w.max(24));
    let card_h = placement.phys_card_h.clamp(24, canvas_h);
    let pad_y = (canvas_h - card_h).max(0) / 2;

    let card_left = if on_left {
        main_l - gap - card_w
    } else {
        main_r + gap
    };
    let anchor_y = placement.phys_row_center_y.clamp(main_t, main_b);
    let canvas_y = if let Some((_, wt, _, wb)) = work_area {
        let min_vis_y = wt + 6 - pad_y;
        let max_vis_y = (wb - 6 - pad_y - card_h).max(min_vis_y);
        (anchor_y - canvas_h / 2).clamp(min_vis_y, max_vis_y)
    } else {
        anchor_y - canvas_h / 2
    };
    let card_top = canvas_y + pad_y;
    HoverCardRect::from_i32(
        card_left,
        card_top,
        card_left + card_w,
        card_top + card_h,
        on_left,
    )
}

/// Coordinates the single resident borderless floating window, custom shadow passthrough,
/// docked oval capsule hover/expand lifecycle, non-activating
/// reusable smart hover preview popup, custom GPUI tray context menu, dual-mode hotkeys, and live UI sync.
pub struct ShellController {
    runtime: Rc<AppRuntime>,
    active_window: Option<(AnyWindowHandle, Entity<AppWorkspaceView>)>,
    tray_menu_window: Option<(AnyWindowHandle, Instant)>,
    hover_preview_window: Option<(AnyWindowHandle, Entity<HoverPreviewPopupView>)>,
    hover_preview_visible: bool,
    hover_preview_active_target: Option<HoverPreviewTarget>,
    hover_preview_last_req: Option<HoverPreviewRequest>,
    hover_preview_last_shown_at: Option<Instant>,
    hover_preview_pending: Option<(HoverPreviewRequest, Instant)>,
    hover_preview_aim_deferred: bool,
    hover_preview_leave_at: Option<Instant>,
    hover_preview_keyboard_pinned: bool,
    hover_aim: HoverAimTracker,
    action_rx: mpsc::Receiver<ShellAction>,
    action_tx: mpsc::Sender<ShellAction>,
    tray_menu_rx: mpsc::Receiver<TrayAction>,
    tray_menu_tx: mpsc::Sender<TrayAction>,
    pin_stickers: Vec<(u64, AnyWindowHandle, Entity<PinStickerView>)>,
    pin_sticker_seq: u64,
    pin_close_rx: mpsc::Receiver<u64>,
    pin_close_tx: mpsc::Sender<u64>,
    wake_drain: Rc<dyn Fn()>,
    last_window_focused: bool,
    last_any_mouse_down: bool,
    awaiting_initial_focus: bool,
    panel_opened_at: Option<Instant>,
    blur_started_at: Option<Instant>,
    suppress_focus_expand_until: Option<Instant>,
    suppress_blur_until: Option<Instant>,
    quiet_idle_since: Option<Instant>,
    idle_reclaim_tier: IdleReclaimTier,
    startup_trim_at: Option<Instant>,
}

impl ShellController {
    /// Launches the background OS event pump and displays the initial popup window
    /// (or parks silently in capsule/tray standby when `--minimized` is passed at OS login).
    pub fn start(runtime: Rc<AppRuntime>, start_minimized: bool, cx: &mut App) {
        let (action_tx, action_rx) = mpsc::channel();
        let (tray_menu_tx, tray_menu_rx) = mpsc::channel();
        let (pin_close_tx, pin_close_rx) = mpsc::channel();
        let runtime_for_wake = Rc::clone(&runtime);
        let controller = Rc::new(RefCell::new(Self {
            runtime,
            active_window: None,
            tray_menu_window: None,
            hover_preview_window: None,
            hover_preview_visible: false,
            hover_preview_active_target: None,
            hover_preview_last_req: None,
            hover_preview_last_shown_at: None,
            hover_preview_pending: None,
            hover_preview_aim_deferred: false,
            hover_preview_leave_at: None,
            hover_preview_keyboard_pinned: false,
            hover_aim: HoverAimTracker::new(),
            action_rx,
            action_tx,
            tray_menu_rx,
            tray_menu_tx,
            pin_stickers: Vec::new(),
            pin_sticker_seq: 0,
            pin_close_rx,
            pin_close_tx,
            wake_drain: Rc::new(|| {}),
            last_window_focused: false,
            last_any_mouse_down: false,
            awaiting_initial_focus: false,
            panel_opened_at: None,
            blur_started_at: None,
            suppress_focus_expand_until: None,
            suppress_blur_until: Some(Instant::now() + Duration::from_millis(400)),
            quiet_idle_since: None,
            idle_reclaim_tier: IdleReclaimTier::Active,
            startup_trim_at: Some(Instant::now() + Duration::from_millis(450)),
        }));

        // Zero-latency microtask dispatcher: wakes immediately on UI hover/tab/click actions
        // without waiting for the background OS polling loop or risking RefCell re-entrancy.
        let async_app = cx.to_async();
        let wake_ctrl = Rc::clone(&controller);
        let wake_pending = Rc::new(Cell::new(false));
        let wake_drain: Rc<dyn Fn()> = Rc::new(move || {
            if wake_pending.replace(true) {
                return;
            }
            let ctrl = Rc::clone(&wake_ctrl);
            let flag = Rc::clone(&wake_pending);
            async_app
                .spawn(async move |cx| {
                    flag.set(false);
                    cx.update(|cx| {
                        ctrl.borrow_mut().drain_pending_actions(cx);
                    });
                })
                .detach();
        });
        controller.borrow_mut().wake_drain = wake_drain;

        // Event-driven wakeup flag set by background capture/OCR/maintenance threads.
        let bg_wake_tx = controller.borrow().action_tx.clone();
        runtime_for_wake.set_ui_wakeup(Arc::new(move || {
            let _ = bg_wake_tx.send(ShellAction::WakeStandby);
        }));

        if start_minimized {
            let blur_mode = controller.borrow().runtime.snapshot_config().blur_behavior;
            if blur_mode == WindowBlurBehavior::DockRightCapsule {
                controller.borrow_mut().show_panel(cx);
                controller.borrow_mut().last_window_focused = false;
                controller.borrow_mut().awaiting_initial_focus = false;
                controller.borrow_mut().panel_opened_at = None;
                controller.borrow_mut().suppress_focus_expand_until =
                    Some(Instant::now() + Duration::from_millis(800));
                controller.borrow_mut().enter_standby_for_config(cx);
            }
        } else {
            controller.borrow_mut().show_panel(cx);
        }

        let pump_ctrl = Rc::clone(&controller);
        cx.spawn(async move |cx| {
            loop {
                let interval = cx.update(|cx| pump_ctrl.borrow().recommended_poll_interval(cx));
                cx.background_executor().timer(interval).await;

                cx.update(|cx| {
                    pump_ctrl.borrow_mut().tick(cx);
                });
            }
        })
        .detach();
    }

    fn is_quiet_standby(&self, cx: &App) -> bool {
        if self.tray_menu_window.is_some()
            || self.hover_preview_visible
            || self.hover_preview_pending.is_some()
            || is_blind_dragging()
            || is_hotkey_held()
        {
            return false;
        }
        let needs_hotkey_poll = self
            .runtime
            .trigger_sm
            .lock()
            .map(|sm| sm.needs_modifier_polling())
            .unwrap_or(false);
        if needs_hotkey_poll {
            return false;
        }
        match &self.active_window {
            None => true,
            Some((_, view)) => view.read(cx).is_quiet_capsule_idle(),
        }
    }

    fn recommended_poll_interval(&self, cx: &App) -> Duration {
        let active_gesture = self.hover_preview_pending.is_some()
            || self.hover_preview_leave_at.is_some()
            || is_blind_dragging()
            || is_hotkey_held();
        let quiet = self.is_quiet_standby(cx);
        compute_standby_poll_interval(active_gesture, quiet, self.idle_reclaim_tier)
    }

    fn close_tray_menu(&mut self, cx: &mut App) {
        if let Some((handle, _)) = self.tray_menu_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        reset_transient_popup_hwnd();
    }

    fn is_pointer_over_hover_preview(&self, cx: &App) -> bool {
        if !self.hover_preview_visible {
            return false;
        }
        // Keep the hover card pinned open while dragging its bottom resize handle (and briefly
        // after release) even if the cursor overshoots past the max/min height boundary.
        if self
            .hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_resize_guard_active())
        {
            return true;
        }
        if let Some(over) = is_cursor_over_hover_preview() {
            return over;
        }
        self.hover_preview_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_pointer_inside())
    }

    /// Hides the hover preview popup without destroying its OS window or GPU swapchain
    /// on Windows so hovering the next item displays instantaneously (< 1ms).
    fn close_hover_preview(&mut self, cx: &mut App) {
        self.hover_preview_active_target = None;
        self.hover_preview_last_req = None;
        self.hover_preview_pending = None;
        self.hover_preview_aim_deferred = false;
        self.hover_preview_leave_at = None;
        self.hover_preview_keyboard_pinned = false;
        self.hover_aim.clear();
        if let Some((handle, view)) = &self.hover_preview_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, _, cx| {
                view.update(cx, |v, _| v.clear_pointer_inside());
            });
        }
        if !self.hover_preview_visible {
            return;
        }
        self.hover_preview_visible = false;
        if own_window_visual_rect().is_some() {
            hide_hover_preview_popup();
        } else {
            if let Some((handle, _)) = self.hover_preview_window.take() {
                let _ = handle.update(cx, |_, window, _| {
                    window.remove_window();
                });
            }
            reset_hover_preview_popup_hwnd();
        }
    }

    /// Permanently tears down the cached hover preview popup window on application quit or deep standby.
    fn destroy_hover_preview(&mut self, cx: &mut App) {
        self.hover_preview_active_target = None;
        self.hover_preview_last_req = None;
        self.hover_preview_pending = None;
        self.hover_preview_aim_deferred = false;
        self.hover_preview_leave_at = None;
        self.hover_preview_keyboard_pinned = false;
        self.hover_preview_visible = false;
        self.hover_aim.clear();
        if let Some((handle, _)) = self.hover_preview_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
        reset_hover_preview_popup_hwnd();
    }

    fn request_hover_preview(&mut self, req_opt: Option<HoverPreviewRequest>, cx: &mut App) {
        match req_opt {
            Some(req) => {
                self.hover_preview_leave_at = None;
                self.hover_preview_keyboard_pinned = req.immediate;
                if self.hover_preview_visible
                    && self.hover_preview_active_target == Some(req.target)
                    && self.hover_preview_last_req.is_some_and(|prev| {
                        (prev.row_visual_center_y - req.row_visual_center_y).abs() < 1.0
                    })
                {
                    return;
                }
                if req.immediate {
                    self.hover_preview_pending = None;
                    self.hover_preview_aim_deferred = false;
                    self.show_hover_preview_now(req, cx);
                } else if self.hover_preview_visible {
                    let now = Instant::now();
                    // Safe Hover Triangle corridor: if the pointer is moving diagonally toward
                    // the active floating preview card (e.g. to select text or click OCR), defer
                    // switching to crossed neighboring rows until the pointer leaves the corridor.
                    if self.hover_preview_active_target != Some(req.target)
                        && self
                            .hover_aim
                            .should_defer_row_switch(cursor_screen_pos(), now)
                    {
                        self.hover_preview_pending = Some((req, now));
                        self.hover_preview_aim_deferred = true;
                        return;
                    }
                    self.hover_preview_aim_deferred = false;
                    let cooled_down = self.hover_preview_last_shown_at.is_none_or(|last| {
                        now.saturating_duration_since(last)
                            >= Duration::from_millis(HOVER_SCRUB_COALESCE_MS)
                    });
                    if cooled_down {
                        self.hover_preview_pending = None;
                        self.show_hover_preview_now(req, cx);
                    } else {
                        self.hover_preview_pending = Some((req, now));
                    }
                } else {
                    self.hover_preview_aim_deferred = false;
                    self.hover_preview_pending = Some((req, Instant::now()));
                }
            }
            None => {
                self.hover_preview_pending = None;
                self.hover_preview_aim_deferred = false;
                if self.hover_preview_visible && !self.is_pointer_over_hover_preview(cx) {
                    self.hover_preview_keyboard_pinned = false;
                    self.hover_preview_leave_at = Some(Instant::now());
                }
            }
        }
    }

    fn poll_hover_preview_lifecycle(&mut self, now: Instant, cx: &mut App) {
        if is_blind_dragging() {
            self.close_hover_preview(cx);
            return;
        }
        if self.hover_preview_visible {
            if self.is_pointer_over_hover_preview(cx) {
                // Pointer reached the preview card safely: cancel any neighbor-row switch that
                // was deferred while crossing the Safe Hover Triangle corridor.
                if self.hover_preview_aim_deferred {
                    self.hover_preview_pending = None;
                    self.hover_preview_aim_deferred = false;
                }
            } else if let Some(cur_pos) = cursor_screen_pos() {
                if self.hover_preview_aim_deferred {
                    if !self.hover_aim.should_defer_row_switch(Some(cur_pos), now)
                        && let Some((req, _)) = self.hover_preview_pending.take()
                    {
                        self.hover_preview_aim_deferred = false;
                        self.show_hover_preview_now(req, cx);
                        return;
                    }
                } else {
                    self.hover_aim.observe_pointer(cur_pos, now);
                }
            }
        }

        let pending_delay_ms = if self.hover_preview_visible {
            HOVER_SCRUB_COALESCE_MS
        } else {
            HOVER_OPEN_DEBOUNCE_MS
        };
        if !self.hover_preview_aim_deferred
            && let Some((req, queued_at)) = self.hover_preview_pending
            && now.saturating_duration_since(queued_at) >= Duration::from_millis(pending_delay_ms)
        {
            self.hover_preview_pending = None;
            self.show_hover_preview_now(req, cx);
            return;
        }
        if !self.hover_preview_visible {
            return;
        }
        if let Some((handle, view)) = self.hover_preview_window.as_ref().cloned()
            && view.read(cx).is_resizing_height()
        {
            let left_down = is_left_mouse_button_down();
            let _ = handle.update(cx, |_, win, cx| {
                view.update(cx, |v, cx| {
                    v.poll_height_resize(left_down, win, cx);
                });
            });
            self.hover_preview_leave_at = None;
            return;
        }
        let over_preview = self.is_pointer_over_hover_preview(cx);
        if over_preview {
            self.hover_preview_leave_at = None;
            self.hover_preview_keyboard_pinned = false;
            return;
        }
        let action = next_hover_bridge_action(
            self.hover_preview_leave_at,
            self.hover_preview_keyboard_pinned,
            over_preview,
            is_cursor_over_own_window().unwrap_or(true),
            now,
        );
        match action {
            HoverBridgeAction::KeepOpen => {}
            HoverBridgeAction::ArmGraceTimer(at) => {
                self.hover_preview_leave_at = Some(at);
            }
            HoverBridgeAction::CloseNow => {
                self.close_hover_preview(cx);
            }
        }
    }

    fn show_hover_preview_now(&mut self, req: HoverPreviewRequest, cx: &mut App) {
        if self.tray_menu_window.is_some() {
            return;
        }
        let Some((main_handle, ws_entity)) = self.active_window.as_ref().cloned() else {
            self.close_hover_preview(cx);
            return;
        };

        let mut scale = 1.0_f32;
        let mut main_bounds_opt: Option<Bounds<gpui_kit::Pixels>> = None;
        let mut content_opt = None;
        let mut blocked = false;
        let ok = main_handle
            .update(cx, |_, win, cx| {
                scale = win.scale_factor();
                main_bounds_opt = Some(win.bounds());
                ws_entity.update(cx, |ws, cx| {
                    if ws.is_morphing_or_locked()
                        || ws.is_on_settings()
                        || ws.stage != FloatingStage::FullPanel
                        || !ws.history.read(cx).is_slim()
                    {
                        blocked = true;
                        return;
                    }
                    content_opt = ws
                        .history
                        .update(cx, |h, _| h.resolve_hover_preview_content(req.target));
                });
            })
            .is_ok();
        if !ok || blocked {
            self.close_hover_preview(cx);
            return;
        }
        let Some(content) = content_opt else {
            self.close_hover_preview(cx);
            return;
        };

        let custom_hover_h = self.runtime.snapshot_config().hover_preview_height;
        let geom = compute_spec_geometry_with_height(&content, custom_hover_h);
        let row_center_y = if let Some((_, main_t, _, main_b)) = own_window_visual_rect() {
            let computed = main_t + (req.row_visual_center_y * scale).round() as i32;
            computed.clamp(main_t + 20, (main_b - 20).max(main_t + 20))
        } else {
            cursor_screen_y().unwrap_or(300)
        };

        let placement = HoverPopupPlacement {
            phys_canvas_w: (HOVER_POPUP_CANVAS_WIDTH * scale).round() as i32,
            phys_canvas_h: (HOVER_POPUP_CANVAS_HEIGHT * scale).round() as i32,
            phys_card_w: (geom.card_w * scale).round() as i32,
            phys_card_h: (geom.card_h * scale).round() as i32,
            phys_card_radius: (HOVER_CARD_RADIUS * scale).round() as i32,
            phys_shadow_margin: (window_shadow_margin() * scale).round() as i32,
            phys_row_center_y: row_center_y,
            gap_phys: (HOVER_CARD_GAP * scale).round() as i32,
        };

        let pad = window_shadow_margin() * 2.0;
        let total_w = HOVER_POPUP_CANVAS_WIDTH + pad;
        let total_h = HOVER_POPUP_CANVAS_HEIGHT + pad;

        if let Some((handle, view)) = &self.hover_preview_window {
            let view = view.clone();
            let animate_entrance = !self.hover_preview_visible;
            let has_native_positioning = own_window_visual_rect().is_some();
            let on_left = if has_native_positioning {
                position_hover_preview_popup(placement)
            } else {
                main_bounds_opt
                    .map(|mb| {
                        compute_logical_popup_bounds(
                            mb,
                            req.row_visual_center_y,
                            geom.card_w,
                            total_w,
                            total_h,
                        )
                        .1
                    })
                    .unwrap_or(true)
            };
            let spec = HoverPreviewSpec {
                content: content.clone(),
                geometry: geom,
                opened_on_left: on_left,
                anchor_row_center_y: row_center_y,
            };
            let ok = handle
                .update(cx, |_, win, cx| {
                    view.update(cx, |v, cx| v.update_spec(spec, animate_entrance, win, cx));
                })
                .is_ok();
            if ok {
                let now = Instant::now();
                self.hover_preview_visible = true;
                self.hover_preview_active_target = Some(req.target);
                self.hover_preview_last_req = Some(req);
                self.hover_preview_last_shown_at = Some(now);
                self.hover_preview_aim_deferred = false;
                if let Some(main_rect) = own_window_visual_rect() {
                    let card_rect = compute_hover_card_screen_rect(
                        main_rect,
                        own_window_monitor_work_area(),
                        placement,
                        on_left,
                    );
                    self.hover_aim
                        .set_target_card(card_rect, cursor_screen_pos(), now);
                }
                return;
            }
            self.hover_preview_window = None;
            self.hover_preview_visible = false;
            reset_hover_preview_popup_hwnd();
        }

        let (bounds, initial_on_left) =
            if let Some((main_l, main_t, main_r, main_b)) = own_window_visual_rect() {
                let inv_scale = 1.0 / scale.max(0.5);
                let fits_left = main_l as f32 * inv_scale - HOVER_CARD_GAP - geom.card_w >= 4.0;
                let (vis_x, on_left) = if fits_left {
                    (
                        main_l as f32 * inv_scale - HOVER_CARD_GAP - HOVER_POPUP_CANVAS_WIDTH,
                        true,
                    )
                } else {
                    (main_r as f32 * inv_scale + HOVER_CARD_GAP, false)
                };
                let anchor_y = row_center_y.clamp(main_t, main_b) as f32 * inv_scale;
                let vis_y = (anchor_y - HOVER_POPUP_CANVAS_HEIGHT * 0.5).max(4.0);
                (
                    WindowBounds::Windowed(Bounds::new(
                        point(
                            px(vis_x - window_shadow_margin()),
                            px(vis_y - window_shadow_margin()),
                        ),
                        size(px(total_w), px(total_h)),
                    )),
                    on_left,
                )
            } else if let Some(mb) = main_bounds_opt {
                let (b, on_left) = compute_logical_popup_bounds(
                    mb,
                    req.row_visual_center_y,
                    geom.card_w,
                    total_w,
                    total_h,
                );
                (WindowBounds::Windowed(b), on_left)
            } else {
                (
                    WindowBounds::centered(size(px(total_w), px(total_h)), cx),
                    true,
                )
            };

        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: None,
            focus: false,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            inactive_frame_interval: None,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let runtime = Rc::clone(&self.runtime);
        let mut built_view: Option<Entity<HoverPreviewPopupView>> = None;
        let initial_spec = HoverPreviewSpec {
            content,
            geometry: geom,
            opened_on_left: initial_on_left,
            anchor_row_center_y: row_center_y,
        };
        let opened = cx.open_window(options, |window, cx| {
            register_hover_preview_hwnd();
            let view = cx.new(|cx| HoverPreviewPopupView::new(runtime, initial_spec, window, cx));
            built_view = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        if let (Ok(handle), Some(view)) = (opened, built_view) {
            let effective_on_left = if own_window_visual_rect().is_some() {
                let on_left = position_hover_preview_popup(placement);
                if on_left != initial_on_left {
                    let _ = handle.update(cx, |_, _, cx| {
                        view.update(cx, |v, cx| v.set_opened_on_left(on_left, cx));
                    });
                }
                on_left
            } else {
                initial_on_left
            };
            let now = Instant::now();
            self.hover_preview_window = Some((handle.into(), view));
            self.hover_preview_visible = true;
            self.hover_preview_active_target = Some(req.target);
            self.hover_preview_last_req = Some(req);
            self.hover_preview_last_shown_at = Some(now);
            self.hover_preview_aim_deferred = false;
            if let Some(main_rect) = own_window_visual_rect() {
                let card_rect = compute_hover_card_screen_rect(
                    main_rect,
                    own_window_monitor_work_area(),
                    placement,
                    effective_on_left,
                );
                self.hover_aim
                    .set_target_card(card_rect, cursor_screen_pos(), now);
            }
        }
    }

    fn is_full_panel_visible(&self, cx: &App) -> bool {
        self.active_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).stage == FloatingStage::FullPanel)
    }

    fn estimated_target_scale(&self, work_area: Option<(i32, i32, i32, i32)>, cx: &App) -> f32 {
        let Some(work) = work_area else {
            return 1.0;
        };
        let logical_size = cx.primary_display().map(|d| {
            let b = d.bounds();
            (f32::from(b.size.width), f32::from(b.size.height))
        });
        estimate_display_scale_factor(work, logical_size)
    }

    fn open_tray_menu(&mut self, anchor_x: i32, anchor_y: i32, cx: &mut App) {
        self.close_hover_preview(cx);
        self.close_tray_menu(cx);

        let pad = window_shadow_margin() * 2.0;
        let work_area = cursor_monitor_work_area().or_else(own_window_monitor_work_area);
        let scale_est = self.estimated_target_scale(work_area, cx);
        let bounds = compute_initial_tray_menu_bounds(anchor_x, anchor_y, work_area, scale_est)
            .map(WindowBounds::Windowed)
            .unwrap_or_else(|| {
                WindowBounds::centered(
                    size(px(TRAY_MENU_WIDTH + pad), px(TRAY_MENU_HEIGHT + pad)),
                    cx,
                )
            });
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let runtime = Rc::clone(&self.runtime);
        let tx = self.tray_menu_tx.clone();
        let wake_tray = Rc::clone(&self.wake_drain);
        let opened = cx.open_window(options, |window, cx| {
            register_tray_popup_hwnd();
            let scale = window.scale_factor();
            let phys_w = (TRAY_MENU_WIDTH * scale).round() as i32;
            let phys_h = (TRAY_MENU_HEIGHT * scale).round() as i32;
            let phys_margin = (window_shadow_margin() * scale).round() as i32;
            cx.spawn(async move |_| {
                configure_transient_popup_window(anchor_x, anchor_y, phys_w, phys_h, phys_margin);
            })
            .detach();

            let view = cx.new(|cx| {
                TrayMenuView::new(
                    runtime,
                    Rc::new(move |act| {
                        let _ = tx.send(act);
                        wake_tray();
                    }),
                    window,
                    cx,
                )
            });
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        match opened {
            Ok(handle) => {
                self.tray_menu_window = Some((handle.into(), Instant::now()));
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to open custom tray context menu");
            }
        }
    }

    fn open_pin_sticker(&mut self, item_id: ClipItemId, cx: &mut App) {
        self.close_hover_preview(cx);
        let Ok(item) = self.runtime.service.get_item(item_id) else {
            return;
        };
        let prepared = PreparedPreview::from_item(&item);

        let (image, image_dims) = if item.summary.kind == ClipKind::Image {
            let dims = (prepared.image_dims.0 as u32, prepared.image_dims.1 as u32);
            if let Some(full) = self.runtime.get_or_load_image_full(item_id) {
                let resolved_dims = if dims.0 > 0 && dims.1 > 0 {
                    dims
                } else {
                    (full.orig_w, full.orig_h)
                };
                (Some(full.image), resolved_dims)
            } else {
                (None, dims)
            }
        } else if item.summary.subtype == SmartSubtype::Base64 {
            (load_data_uri_image(item.full_text.trim()), (0, 0))
        } else {
            (None, (0, 0))
        };

        let (base_w, base_h) = compute_pin_base_size(&item, &prepared, image_dims);
        let (total_w, total_h) = pin_window_total_size(base_w, base_h);

        let sticker_id = self.pin_sticker_seq;
        self.pin_sticker_seq = self.pin_sticker_seq.wrapping_add(1);
        let (dx, dy) = next_cascade_offset(sticker_id);

        let base_bounds = WindowBounds::centered(size(total_w, total_h), cx);
        let cascaded_bounds = match base_bounds {
            WindowBounds::Windowed(b) => WindowBounds::Windowed(Bounds::new(
                point(b.origin.x + px(dx), b.origin.y + px(dy)),
                b.size,
            )),
            other => other,
        };

        let options = WindowOptions {
            window_bounds: Some(cascaded_bounds),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: true,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let payload = PinStickerPayload {
            sticker_id,
            item: Rc::new(item),
            prepared: Rc::new(prepared),
            image,
            base_w,
            base_h,
        };

        let runtime = Rc::clone(&self.runtime);
        let close_tx = self.pin_close_tx.clone();
        let wake = Rc::clone(&self.wake_drain);
        let mut built_view: Option<Entity<PinStickerView>> = None;

        let opened = cx.open_window(options, |window, cx| {
            let on_close = Rc::new(move |sid: u64, _cx: &mut App| {
                let _ = close_tx.send(sid);
                wake();
            });
            let view = cx.new(|cx| PinStickerView::new(runtime, payload, on_close, window, cx));
            built_view = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        match (opened, built_view) {
            (Ok(handle), Some(view)) => {
                self.pin_stickers.push((sticker_id, handle.into(), view));
                clipboardx_platform::configure_pin_sticker_window();
                cx.spawn(async move |_| {
                    clipboardx_platform::configure_pin_sticker_window();
                })
                .detach();
                if self.runtime.snapshot_config().pin_hide_panel_after_pin {
                    self.handle_after_paste(cx);
                }
            }
            (Err(err), _) => {
                tracing::warn!(error = %err, "failed to open pinned desktop sticker window");
            }
            (Ok(_), None) => {}
        }
    }

    fn sync_pin_stickers_theme(&mut self, cx: &mut App) {
        self.pin_stickers.retain(|(_, handle, view)| {
            let view = view.clone();
            handle
                .update(cx, |_, window, cx| {
                    view.update(cx, |v, cx| v.sync_theme(window, cx));
                })
                .is_ok()
        });
    }

    fn close_all_pin_stickers(&mut self, cx: &mut App) {
        for (_, handle, _) in self.pin_stickers.drain(..) {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
    }

    fn ensure_window(&mut self, settings_target: Option<Option<SettingsTab>>, cx: &mut App) {
        let open_settings_immediately = settings_target.is_some();
        let target_tab = settings_target.flatten();
        self.runtime.remember_foreground_window();
        self.quiet_idle_since = None;
        self.idle_reclaim_tier = IdleReclaimTier::Active;
        self.close_hover_preview(cx);
        self.close_tray_menu(cx);
        self.suppress_blur_until = Some(Instant::now() + Duration::from_millis(380));
        self.blur_started_at = None;

        let cfg = self.runtime.snapshot_config();

        if let Some((handle, view)) = &self.active_window {
            let view = view.clone();
            let mut is_pinned = false;
            let mut was_capsule_standby = false;
            let res = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    is_pinned = ws.is_window_pinned();
                    was_capsule_standby = ws.stage != FloatingStage::FullPanel;
                    if was_capsule_standby && open_settings_immediately {
                        ws.prepare_settings_for_capsule_expand(target_tab, window, cx);
                        ws.restore_full_panel(true, false, window, cx);
                    } else {
                        ws.restore_full_panel(true, false, window, cx);
                        if open_settings_immediately {
                            ws.open_settings(target_tab, window, cx);
                        } else if ws.history_snapshot_dirty && !was_capsule_standby {
                            ws.history_snapshot_dirty = false;
                            ws.history.update(cx, |h, cx| h.refresh_items(cx));
                        }
                    }
                });
                remember_own_window_hwnd();
                if !was_capsule_standby {
                    window.activate_window();
                    sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
                }
            });
            if res.is_ok() {
                let keep_topmost = is_pinned || cfg.blur_behavior != WindowBlurBehavior::AutoHide;
                if !was_capsule_standby {
                    bring_own_window_to_front(keep_topmost);
                } else {
                    set_own_window_topmost(keep_topmost);
                }
                let focused_now = policy::is_panel_initially_focused(
                    is_own_process_foreground(),
                    own_window_visual_rect().is_some(),
                );
                self.last_window_focused = focused_now;
                self.awaiting_initial_focus = !focused_now;
                self.panel_opened_at = Some(Instant::now());
                if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                    sm.mark_shown();
                }
                return;
            }
            self.active_window = None;
        }

        self.runtime.remember_foreground_window();

        let visual_w = if open_settings_immediately || !cfg.is_compact_mode {
            cfg.effective_dual_width()
        } else {
            cfg.effective_slim_width()
        };
        let cursor_pos = cursor_screen_pos();
        let cursor_work = cursor_monitor_work_area();
        let fallback_work = own_window_monitor_work_area();
        let all_monitors = all_monitor_work_areas();
        let (caret_rect, caret_work) = capture_caret_context(cfg.popup_position);
        let scale_est = self.estimated_target_scale(
            caret_work
                .or(cursor_work)
                .or(fallback_work)
                .or_else(|| all_monitors.first().copied()),
            cx,
        );
        let visual_h = clamp_height_to_work_area(
            cfg.effective_window_height(),
            caret_work.or(cursor_work).or(fallback_work),
            scale_est,
        );
        let pad = window_shadow_margin() * 2.0;

        let est_phys_w = (visual_w * scale_est).round() as i32;
        let est_phys_h = (visual_h * scale_est).round() as i32;
        let est_margin = (DOCK_MARGIN_LOGICAL * scale_est).round() as i32;
        let bounds = compute_initial_popup_window_bounds(
            (visual_w, visual_h),
            scale_est,
            PopupPositionInput {
                mode: cfg.popup_position,
                phys_w: est_phys_w,
                phys_h: est_phys_h,
                margin: est_margin,
                cursor_pos,
                cursor_work_area: cursor_work,
                caret_rect,
                caret_work_area: caret_work,
                remembered_origin: cfg.remembered_window_origin,
                fallback_work_area: fallback_work,
                all_work_areas: &all_monitors,
            },
        )
        .map(WindowBounds::Windowed)
        .unwrap_or_else(|| {
            WindowBounds::centered(size(px(visual_w + pad), px(visual_h + pad)), cx)
        });
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: true,
            is_resizable: true,
            is_minimizable: false,
            // Disable GPUI's default 30fps inactive-window throttle so hover-expanding from the
            // unfocused mini-capsule animates at the exact same native refresh rate as `Alt+V`.
            inactive_frame_interval: None,
            window_min_size: Some(size(
                px(CAPSULE_IDLE_WIDTH + pad),
                px(CAPSULE_IDLE_HEIGHT + pad),
            )),
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let runtime = Rc::clone(&self.runtime);
        let tx = self.action_tx.clone();
        let wake_actions = Rc::clone(&self.wake_drain);
        let mut built_view: Option<Entity<AppWorkspaceView>> = None;
        let opened = cx.open_window(options, |window, cx| {
            remember_own_window_hwnd();
            sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
            let rt = Rc::clone(&runtime);
            let act_tx = tx.clone();
            let wake = Rc::clone(&wake_actions);
            let view = cx.new(|cx| {
                let mut ws = AppWorkspaceView::new(
                    rt,
                    Rc::new(move |act| {
                        let _ = act_tx.send(act);
                        wake();
                    }),
                    window,
                    cx,
                );
                if open_settings_immediately {
                    ws.open_settings(target_tab, window, cx);
                }
                ws
            });
            built_view = Some(view.clone());
            cx.new(|cx| {
                gpui_kit::base::Root::new(view, window, cx).bg(gpui_kit::transparent_black())
            })
        });

        match (opened, built_view) {
            (Ok(handle), Some(view)) => {
                let any_handle: AnyWindowHandle = handle.into();
                remember_own_window_hwnd();
                let mut scale = 1.0_f32;
                let _ = any_handle.update(cx, |_, window, _| {
                    scale = window.scale_factor().max(0.5);
                    sync_native_shadow_region(window, LayoutSpec::WINDOW_RADIUS);
                });
                let phys_w = (visual_w * scale).round() as i32;
                let phys_h = (visual_h * scale).round() as i32;
                let phys_margin = (DOCK_MARGIN_LOGICAL * scale).round() as i32;
                let keep_topmost = cfg.blur_behavior != WindowBlurBehavior::AutoHide;
                if let Some((px_x, px_y)) = compute_popup_visual_origin(PopupPositionInput {
                    mode: cfg.popup_position,
                    phys_w,
                    phys_h,
                    margin: phys_margin,
                    cursor_pos,
                    cursor_work_area: cursor_work,
                    caret_rect,
                    caret_work_area: caret_work,
                    remembered_origin: cfg.remembered_window_origin,
                    fallback_work_area: fallback_work,
                    all_work_areas: &all_monitors,
                }) {
                    apply_own_window_visual_bounds(px_x, px_y, phys_w, phys_h, Some(keep_topmost));
                }
                bring_own_window_to_front(keep_topmost);
                let focused_now = policy::is_panel_initially_focused(
                    is_own_process_foreground(),
                    own_window_visual_rect().is_some(),
                );
                self.active_window = Some((any_handle, view));
                self.last_window_focused = focused_now;
                self.awaiting_initial_focus = !focused_now;
                self.panel_opened_at = Some(Instant::now());
                if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                    sm.mark_shown();
                }
            }
            (Err(err), _) => {
                tracing::error!(error = %err, "failed to open ClipboardX floating panel");
            }
            (Ok(_), None) => {
                tracing::error!("floating panel opened without constructing workspace view");
            }
        }
    }

    fn show_panel(&mut self, cx: &mut App) {
        self.ensure_window(None, cx);
    }

    fn show_settings_inline(&mut self, cx: &mut App) {
        self.ensure_window(Some(None), cx);
    }

    fn show_settings_tab_inline(&mut self, tab: SettingsTab, cx: &mut App) {
        self.ensure_window(Some(Some(tab)), cx);
    }

    fn hide_panel(&mut self, cx: &mut App) {
        reset_window_input_arbiter();
        self.destroy_hover_preview(cx);
        let mut full_images = self.runtime.drain_full_image_cache();
        full_images.extend(self.runtime.take_evicted_gpu_images());
        if let Some((handle, view)) = self.active_window.take() {
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(extra) = view.update(cx, |ws, cx| ws.release_full_preview_image(cx)) {
                    full_images.push(extra);
                }
                for image in full_images.drain(..) {
                    release_gpu_image(image, Some(window), cx);
                }
                window.remove_window();
            });
        }
        for image in full_images {
            release_gpu_image(image, None, cx);
        }
        clipboardx_platform::reset_own_window_hwnd();
        self.last_window_focused = false;
        self.awaiting_initial_focus = false;
        self.panel_opened_at = None;
        self.blur_started_at = None;
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_hidden();
        }
        self.quiet_idle_since = None;
        self.idle_reclaim_tier = IdleReclaimTier::Active;
    }

    fn enter_standby_for_config(&mut self, cx: &mut App) {
        reset_window_input_arbiter();
        self.close_hover_preview(cx);
        self.last_window_focused = false;
        self.awaiting_initial_focus = false;
        self.panel_opened_at = None;
        self.blur_started_at = None;
        if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
            sm.mark_hidden();
        }
        let cfg = self.runtime.snapshot_config();
        match cfg.blur_behavior {
            WindowBlurBehavior::DockRightCapsule => {
                let mut full_images = self.runtime.drain_full_image_cache();
                full_images.extend(self.runtime.take_evicted_gpu_images());
                if let Some((handle, view)) = &self.active_window {
                    let view = view.clone();
                    let _ = handle.update(cx, |_, window, cx| {
                        if let Some(extra) =
                            view.update(cx, |ws, cx| ws.release_full_preview_image(cx))
                        {
                            full_images.push(extra);
                        }
                        for image in full_images.drain(..) {
                            release_gpu_image(image, Some(window), cx);
                        }
                        view.update(cx, |ws, cx| ws.enter_mini_capsule_idle(window, cx));
                    });
                }
                for image in full_images {
                    release_gpu_image(image, None, cx);
                }
                self.quiet_idle_since = None;
                self.idle_reclaim_tier = IdleReclaimTier::Active;
            }
            WindowBlurBehavior::AutoHide => {
                self.hide_panel(cx);
            }
        }
    }

    /// Tier-1 standby reclamation (`10s` quiet capsule/tray): clears lazy `SettingsView`,
    /// `HistoryPanel` parsed `item_cache`, full-resolution preview images, and text/editor buffers
    /// while retaining warm thumbnails and the pooled hover popup HWND for instant re-open.
    fn perform_light_idle_reclaim(&mut self, cx: &mut App) {
        let can_reclaim = match &self.active_window {
            None => true,
            Some((_, view)) => view.read(cx).is_quiet_capsule_idle(),
        };
        if !can_reclaim {
            return;
        }
        let mut full_images = self.runtime.drain_full_image_cache();
        full_images.extend(self.runtime.take_evicted_gpu_images());
        if let Some((handle, view)) = &self.active_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(extra) =
                    view.update(cx, |ws, cx| ws.reclaim_light_idle_caches(window, cx))
                {
                    full_images.push(extra);
                }
                for image in full_images.drain(..) {
                    release_gpu_image(image, Some(window), cx);
                }
                self.runtime.flush_evicted_gpu_images(Some(window), cx);
            });
        } else {
            for image in full_images.drain(..) {
                release_gpu_image(image, None, cx);
            }
            self.runtime.flush_evicted_gpu_images(None, cx);
        }
        for image in full_images {
            release_gpu_image(image, None, cx);
        }
    }

    /// Tier-2 deep standby reclamation (`60s` quiet capsule/tray): destroys the hidden hover
    /// preview native window (freeing its resident DXGI SwapChain), drops all GPU thumbnail
    /// textures via `window.drop_image` + `remove_asset`, shrinks SQLite page caches, and trims
    /// the OS process working set.
    fn perform_deep_idle_reclaim(&mut self, cx: &mut App) {
        let can_reclaim = match &self.active_window {
            None => true,
            Some((_, view)) => view.read(cx).is_quiet_capsule_idle(),
        };
        if !can_reclaim {
            return;
        }
        self.destroy_hover_preview(cx);

        let mut images = self.runtime.drain_image_cache();
        if let Some((handle, view)) = &self.active_window {
            let view = view.clone();
            let _ = handle.update(cx, |_, window, cx| {
                if let Some(extra) =
                    view.update(cx, |ws, cx| ws.reclaim_deep_idle_caches(window, cx))
                {
                    images.push(extra);
                }
                for image in images.drain(..) {
                    release_gpu_image(image, Some(window), cx);
                }
            });
        }
        for image in images {
            release_gpu_image(image, None, cx);
        }

        self.runtime.reclaim_storage_memory();
        let _ = cleanup_stale_temp_drag_pngs(Duration::from_secs(300));
        trim_process_working_set();
    }

    fn handle_after_paste(&mut self, cx: &mut App) {
        self.close_hover_preview(cx);
        let is_pinned = self
            .active_window
            .as_ref()
            .is_some_and(|(_, view)| view.read(cx).is_window_pinned());
        if is_pinned {
            return;
        }
        let cfg = self.runtime.snapshot_config();
        if cfg.blur_behavior == WindowBlurBehavior::AutoHide {
            self.hide_panel(cx);
            return;
        }
        self.suppress_focus_expand_until = Some(Instant::now() + Duration::from_millis(420));
        self.last_window_focused = false;
        self.blur_started_at = None;
        self.enter_standby_for_config(cx);
    }

    fn handle_tray_action(&mut self, action: TrayAction, cx: &mut App) {
        match action {
            TrayAction::ShowOrHide => {
                self.close_tray_menu(cx);
                let is_full_visible_and_active =
                    (self.last_window_focused || self.awaiting_initial_focus)
                        && self.active_window.as_ref().is_some_and(|(_, view)| {
                            view.read(cx).stage == FloatingStage::FullPanel
                        });
                if is_full_visible_and_active {
                    let blur_mode = self.runtime.snapshot_config().blur_behavior;
                    if blur_mode == WindowBlurBehavior::AutoHide {
                        self.hide_panel(cx);
                    } else {
                        self.last_window_focused = false;
                        self.blur_started_at = None;
                        self.suppress_focus_expand_until =
                            Some(Instant::now() + Duration::from_millis(360));
                        self.enter_standby_for_config(cx);
                    }
                } else {
                    self.show_panel(cx);
                }
            }
            TrayAction::OpenMenu { x, y } => {
                self.open_tray_menu(x, y, cx);
            }
            TrayAction::TogglePause => {
                self.close_tray_menu(cx);
                let _ = self.runtime.toggle_pause();
                self.runtime.notify_ui(UiEvent::HistoryUpdated);
            }
            TrayAction::OpenSettings => {
                self.show_settings_inline(cx);
            }
            TrayAction::Quit => {
                self.close_all_pin_stickers(cx);
                self.destroy_hover_preview(cx);
                self.close_tray_menu(cx);
                cx.quit();
            }
        }
    }

    fn poll_tray_menu_focus(&mut self, cx: &mut App) {
        let Some((handle, opened_at)) = self.tray_menu_window else {
            return;
        };
        if opened_at.elapsed() < Duration::from_millis(220) {
            return;
        }
        let mut still_active = false;
        let ok = handle
            .update(cx, |_, window, _| {
                still_active = window.is_window_active();
            })
            .is_ok();
        if !ok {
            self.tray_menu_window = None;
        } else if !still_active {
            self.close_tray_menu(cx);
        }
    }

    fn poll_focus_and_docking(&mut self, cx: &mut App) {
        if self.tray_menu_window.is_some() {
            return;
        }
        if is_blind_dragging() {
            if !is_left_mouse_button_down()
                && let Some((handle, view)) = self.active_window.as_ref().cloned()
            {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        ws.finish_blind_drag(window, cx);
                        cx.notify();
                    });
                });
            } else {
                return;
            }
        }

        let os_fg = is_own_process_foreground();

        if !os_fg {
            self.runtime.remember_foreground_window();
        }

        let Some((handle, view)) = self.active_window.as_ref().cloned() else {
            return;
        };

        let now = Instant::now();
        let cfg = self.runtime.snapshot_config();

        let (
            ws_stage,
            ws_pointer_over,
            ws_hover_entered,
            ws_hover_left,
            ws_hover_expanded,
            on_settings,
            window_pinned,
        ) = {
            let ws = view.read(cx);
            (
                ws.stage,
                ws.is_pointer_over,
                ws.hover_entered_at,
                ws.hover_left_at,
                ws.hover_expanded_panel,
                ws.is_on_settings(),
                ws.is_window_pinned(),
            )
        };

        let in_capsule = ws_stage == FloatingStage::MiniCapsuleIdle;
        let over_preview = self.is_pointer_over_hover_preview(cx);
        let cursor_over_opt =
            is_cursor_over_own_window().map(|over_main| over_main || over_preview);
        let hover_state_changed = cursor_over_opt.is_some_and(|over| over != ws_pointer_over);
        let capsule_timer_pending = (in_capsule && ws_pointer_over && ws_hover_entered.is_some())
            || (ws_stage == FloatingStage::FullPanel
                && ws_hover_expanded
                && !window_pinned
                && !ws_pointer_over
                && ws_hover_left.is_some());

        let mut left_window = false;
        let mut blur_exempt =
            on_settings || window_pinned || self.runtime.has_active_modal_dialog();
        if os_fg {
            remember_own_window_hwnd();
        }
        let now_focused = {
            let need_window_update =
                policy::needs_window_active_poll(hover_state_changed, capsule_timer_pending, os_fg);
            let mut main_active = false;
            if need_window_update {
                let ok = handle
                    .update(cx, |_, window, cx| {
                        main_active = window.is_window_active();
                        blur_exempt = view.update(cx, |ws, cx| ws.is_blur_exempt(window, cx));
                        if hover_state_changed || capsule_timer_pending {
                            view.update(cx, |ws, cx| {
                                left_window =
                                    ws.tick_capsule_hover(now, cursor_over_opt, window, cx);
                            });
                        }
                    })
                    .is_ok();
                if !ok {
                    self.active_window = None;
                    if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                        sm.mark_hidden();
                    }
                    self.close_hover_preview(cx);
                    return;
                }
            }
            let mut preview_active = false;
            if !policy::is_windows()
                && self.hover_preview_visible
                && let Some((preview_handle, _)) = self.hover_preview_window.as_ref().cloned()
            {
                let _ = preview_handle.update(cx, |_, window, _| {
                    preview_active = window.is_window_active();
                });
            }
            policy::resolve_panel_focus(os_fg, main_active, preview_active)
        };

        if left_window && self.hover_preview_visible && !over_preview {
            self.hover_preview_keyboard_pinned = false;
            self.hover_preview_leave_at.get_or_insert(now);
        }

        let any_mouse_down = is_any_mouse_button_down();
        let mouse_just_pressed = any_mouse_down && !self.last_any_mouse_down;
        self.last_any_mouse_down = any_mouse_down;

        if !in_capsule
            && !over_preview
            && !any_mouse_down
            && is_cursor_over_own_window() == Some(true)
        {
            clipboardx_platform::restore_main_window_focus_from_hover_preview();
        }

        // Immediately dismiss transient popovers (context menu / group dropdown) whenever the user
        // clicks outside the panel or the window loses foreground focus, even while pinned on top.
        if !in_capsule && (!now_focused || (mouse_just_pressed && cursor_over_opt == Some(false))) {
            let _ = handle.update(cx, |_, _, cx| {
                view.update(cx, |ws, cx| {
                    ws.dismiss_transient_popovers(cx);
                });
            });
        }

        if !any_mouse_down {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    ws.commit_user_resize_if_armed(window, cx);
                });
            });
            let pending_h = view.update(cx, |ws, _| ws.take_pending_height_persist());
            if let Some(h) = pending_h {
                self.runtime.persist_window_height(Some(h));
            }
            let pending_w = view.update(cx, |ws, _| ws.take_pending_width_persist());
            if let Some((is_slim, w)) = pending_w {
                self.runtime.persist_window_width(is_slim, Some(w));
            }
        }

        if now_focused {
            self.blur_started_at = None;
            self.awaiting_initial_focus = false;
            if !self.last_window_focused {
                self.last_window_focused = true;
                let allow_expand = !in_capsule
                    && self
                        .suppress_focus_expand_until
                        .is_none_or(|until| now >= until);
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        ws.restore_full_panel(allow_expand, false, window, cx);
                    });
                });
            }
        } else {
            if !should_dismiss_on_blur(blur_exempt, on_settings) {
                self.blur_started_at = None;
                self.last_window_focused = false;
                return;
            }
            if self.suppress_blur_until.is_some_and(|until| now < until) {
                return;
            }
            if self.last_window_focused {
                let blur_since = *self.blur_started_at.get_or_insert(now);
                if now.duration_since(blur_since) < Duration::from_millis(120) {
                    return;
                }
                self.last_window_focused = false;
                self.awaiting_initial_focus = false;
                if cfg.blur_behavior == WindowBlurBehavior::AutoHide {
                    self.hide_panel(cx);
                } else if !in_capsule {
                    self.enter_standby_for_config(cx);
                }
            } else if self.awaiting_initial_focus && !in_capsule {
                // When launched or woken while an elevated terminal/IDE holds Windows foreground
                // lock, keep the panel visibly open instead of auto-collapsing after 500ms; only
                // dismiss on a fresh rising-edge mouse click outside the panel after grace period.
                let grace_elapsed = self
                    .panel_opened_at
                    .is_none_or(|opened| now.duration_since(opened) >= Duration::from_millis(600));
                let clicked_outside =
                    cursor_over_opt == Some(false) && !over_preview && mouse_just_pressed;
                if grace_elapsed && clicked_outside {
                    self.awaiting_initial_focus = false;
                    self.panel_opened_at = None;
                    if cfg.blur_behavior == WindowBlurBehavior::AutoHide {
                        self.hide_panel(cx);
                    } else {
                        self.enter_standby_for_config(cx);
                    }
                }
            }
        }
    }

    fn drain_pending_actions(&mut self, cx: &mut App) {
        while let Ok(closed_sid) = self.pin_close_rx.try_recv() {
            self.pin_stickers.retain(|(sid, _, _)| *sid != closed_sid);
        }

        while let Ok(act) = self.tray_menu_rx.try_recv() {
            self.handle_tray_action(act, cx);
        }

        while let Ok(act) = self.action_rx.try_recv() {
            match act {
                ShellAction::Panel(PanelRequest::HideWindow) => {
                    self.close_hover_preview(cx);
                    if let Some((handle, view)) = &self.active_window {
                        let view = view.clone();
                        let _ = handle.update(cx, |_, _, cx| {
                            view.update(cx, |ws, cx| {
                                if ws.is_window_pinned() {
                                    ws.toggle_window_pin(cx);
                                }
                            });
                        });
                    }
                    let blur_mode = self.runtime.snapshot_config().blur_behavior;
                    if blur_mode == WindowBlurBehavior::DockRightCapsule {
                        let prev_token = self
                            .runtime
                            .last_foreground
                            .lock()
                            .ok()
                            .and_then(|guard| *guard);
                        if let Some(target) = prev_token {
                            let _ = self.runtime.platform.restore_foreground_window(target);
                        }
                        self.last_window_focused = false;
                        self.blur_started_at = None;
                        self.suppress_focus_expand_until =
                            Some(Instant::now() + Duration::from_millis(520));
                        self.enter_standby_for_config(cx);
                    } else {
                        self.hide_panel(cx);
                    }
                }
                ShellAction::Panel(PanelRequest::AfterPaste) => self.handle_after_paste(cx),
                ShellAction::Panel(PanelRequest::OpenSettings) => self.show_settings_inline(cx),
                ShellAction::Panel(PanelRequest::OpenSettingsAbout) => {
                    self.show_settings_tab_inline(SettingsTab::AboutUpdates, cx)
                }
                ShellAction::Panel(PanelRequest::ToggleCompact) => {
                    self.close_hover_preview(cx);
                    if let Some((handle, view)) = &self.active_window {
                        let view = view.clone();
                        let _ = handle.update(cx, |_, window, cx| {
                            view.update(cx, |ws, cx| ws.toggle_compact_animated(window, cx));
                        });
                    }
                }
                ShellAction::Panel(PanelRequest::ToggleWindowPin) => {
                    if let Some((handle, view)) = &self.active_window {
                        let view = view.clone();
                        let mut pinned = false;
                        let _ = handle.update(cx, |_, _, cx| {
                            view.update(cx, |ws, cx| {
                                pinned = ws.toggle_window_pin(cx);
                            });
                        });
                        let cfg = self.runtime.snapshot_config();
                        set_own_window_topmost(
                            pinned || cfg.blur_behavior != WindowBlurBehavior::AutoHide,
                        );
                    }
                }
                ShellAction::Panel(PanelRequest::HoverPreview(req)) => {
                    self.request_hover_preview(req, cx);
                }
                ShellAction::Panel(PanelRequest::PinToScreen(item_id)) => {
                    self.open_pin_sticker(item_id, cx);
                }
                ShellAction::CapsuleExpandFull => {
                    self.close_hover_preview(cx);
                    self.show_panel(cx);
                }
                ShellAction::WakeStandby => {
                    // Explicit wakeup from capsule hover/click or background UI event.
                    self.quiet_idle_since = None;
                }
            }
        }
    }

    fn tick(&mut self, cx: &mut App) {
        self.drain_pending_actions(cx);

        // Zero-wakeup standby fast path: while deeply or quietly parked in capsule/tray standby
        // with no popup menus, hover cards, or active drags, skip OS foreground/cursor/button
        // polling and GPUI window updates altogether. Native `on_hover` / `on_mouse_down` events
        // wake the capsule with 0ms latency, while global hotkeys / tray / UI events still drain
        // cleanly below.
        let skip_window_polling = self.is_quiet_standby(cx)
            && self.idle_reclaim_tier != IdleReclaimTier::Active
            && self.tray_menu_window.is_none()
            && !self.hover_preview_visible
            && self.hover_preview_pending.is_none()
            && !is_blind_dragging();

        if !skip_window_polling {
            self.poll_tray_menu_focus(cx);
            self.poll_hover_preview_lifecycle(Instant::now(), cx);
            self.poll_focus_and_docking(cx);
        }

        let cfg = self.runtime.snapshot_config();
        let (hk_event, toggle_outcome) = self
            .runtime
            .handle_hotkey_tick(self.is_full_panel_visible(cx));

        if let Some(ev) = hk_event {
            match ev {
                HotkeyEventKind::TogglePanelPressed => match toggle_outcome {
                    TriggerOutcome::Show => {
                        // Arm HotkeyHeld BEFORE opening or expanding the panel so neither
                        // initial `HistoryPanel::new` nor async `restore_full_panel` can ever
                        // race search-box focus while the physical trigger key is still held.
                        let armed_hotkey_hold = is_hotkey_main_key_held(&cfg.toggle_hotkey)
                            && arm_hotkey_hold(&cfg.toggle_hotkey);
                        self.show_panel(cx);
                        if armed_hotkey_hold
                            && let Some((handle, view)) = self.active_window.as_ref().cloned()
                        {
                            let _ = handle.update(cx, |_, window, cx| {
                                view.update(cx, |ws, cx| {
                                    ws.history.update(cx, |h, cx| {
                                        h.focus_panel_host(window, cx);
                                    });
                                });
                            });
                        }
                    }
                    TriggerOutcome::Hide => {
                        if cfg.blur_behavior == WindowBlurBehavior::AutoHide {
                            self.hide_panel(cx);
                        } else {
                            self.last_window_focused = false;
                            self.blur_started_at = None;
                            self.suppress_focus_expand_until =
                                Some(Instant::now() + Duration::from_millis(360));
                            self.enter_standby_for_config(cx);
                        }
                    }
                    TriggerOutcome::None => {}
                },
                HotkeyEventKind::ToggleCompactPressed => {
                    self.close_hover_preview(cx);
                    if let Some((handle, view)) = &self.active_window {
                        let view = view.clone();
                        let _ = handle.update(cx, |_, window, cx| {
                            view.update(cx, |ws, cx| ws.toggle_compact_animated(window, cx));
                        });
                    }
                }
                HotkeyEventKind::TogglePausePressed => {
                    let _ = self.runtime.toggle_pause();
                    self.runtime.notify_ui(UiEvent::HistoryUpdated);
                }
            }
        }

        let needs_poll = self
            .runtime
            .trigger_sm
            .lock()
            .map(|sm| sm.needs_modifier_polling())
            .unwrap_or(false);
        if needs_poll {
            let held = is_hotkey_any_key_held(&cfg.toggle_hotkey);
            let outcome = self
                .runtime
                .trigger_sm
                .lock()
                .map(|mut sm| {
                    sm.on_modifier_tick(
                        cfg.hotkey_trigger_mode,
                        held,
                        cfg.hold_threshold_ms,
                        Instant::now(),
                    )
                })
                .unwrap_or(TriggerOutcome::None);
            if outcome == TriggerOutcome::Hide {
                if cfg.blur_behavior == WindowBlurBehavior::AutoHide {
                    self.hide_panel(cx);
                } else {
                    self.last_window_focused = false;
                    self.blur_started_at = None;
                    self.suppress_focus_expand_until =
                        Some(Instant::now() + Duration::from_millis(360));
                    self.enter_standby_for_config(cx);
                }
            }
        }

        // Release the arbiter's `HotkeyHeld` phase as soon as the physical trigger key lifts,
        // seamlessly handing focus to the search box with zero leaked repeat characters.
        if is_hotkey_held()
            && poll_hotkey_physical_release(is_hotkey_main_key_held(&cfg.toggle_hotkey))
            && let Some((handle, view)) = self.active_window.as_ref().cloned()
        {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |ws, cx| {
                    ws.history.update(cx, |h, cx| {
                        h.focus_search_if_unlocked(window, cx);
                    });
                });
            });
        }

        if let Some(action) = self.runtime.poll_tray_action() {
            self.handle_tray_action(action, cx);
        }

        let updates = self.runtime.drain_ui_events();
        if !updates.is_empty() {
            if updates.contains(&UiEvent::TogglePanelFromCli) {
                if self.is_full_panel_visible(cx) {
                    if cfg.blur_behavior == WindowBlurBehavior::AutoHide {
                        self.hide_panel(cx);
                    } else {
                        self.last_window_focused = false;
                        self.blur_started_at = None;
                        self.suppress_focus_expand_until =
                            Some(Instant::now() + Duration::from_millis(360));
                        self.enter_standby_for_config(cx);
                    }
                } else {
                    self.show_panel(cx);
                }
            } else if updates.contains(&UiEvent::ActivateExistingInstance) {
                self.show_panel(cx);
            }
            let config_changed = updates.contains(&UiEvent::ConfigUpdated);
            let history_changed = updates.contains(&UiEvent::HistoryUpdated);
            let update_changed = updates.contains(&UiEvent::UpdateStateChanged);
            if config_changed {
                let is_pinned = self
                    .active_window
                    .as_ref()
                    .is_some_and(|(_, view)| view.read(cx).is_window_pinned());
                let topmost = is_pinned || cfg.blur_behavior != WindowBlurBehavior::AutoHide;
                set_own_window_topmost(topmost);
                self.sync_pin_stickers_theme(cx);
            }
            if let Some((handle, view)) = &self.active_window {
                let view = view.clone();
                let res = handle.update(cx, |_, window, cx| {
                    view.update(cx, |ws, cx| {
                        ws.refresh_events(
                            history_changed,
                            config_changed,
                            update_changed,
                            window,
                            cx,
                        )
                    });
                });
                if res.is_err() {
                    self.active_window = None;
                    if let Ok(mut sm) = self.runtime.trigger_sm.lock() {
                        sm.mark_hidden();
                    }
                }
            }
            if history_changed {
                self.quiet_idle_since = None;
                if self.hover_preview_visible
                    && let Some(req) = self.hover_preview_last_req
                {
                    self.show_hover_preview_now(req, cx);
                }
            }
        }

        let now = Instant::now();
        if let Some(trim_due) = self.startup_trim_at
            && now >= trim_due
        {
            self.startup_trim_at = None;
            self.runtime.reclaim_storage_memory();
            trim_process_working_set();
        }

        // Tiered idle memory reclamation state machine:
        // - Tier 1 (10s): clears lazy SettingsView, HistoryPanel item_cache, and editor buffers.
        // - Tier 2 (60s): destroys hidden HoverPreviewPopupView HWND swapchain, releases all GPU
        //   thumbnail textures via `window.drop_image`, shrinks SQLite caches & trims working set.
        if self.is_quiet_standby(cx) {
            let since = *self.quiet_idle_since.get_or_insert(now);
            let elapsed = now.duration_since(since);
            if let Some(next_tier) = next_idle_reclaim_tier(self.idle_reclaim_tier, elapsed) {
                self.idle_reclaim_tier = next_tier;
                match next_tier {
                    IdleReclaimTier::LightReclaimed => self.perform_light_idle_reclaim(cx),
                    IdleReclaimTier::DeepReclaimed => self.perform_deep_idle_reclaim(cx),
                    IdleReclaimTier::Active => {}
                }
            }
        } else {
            self.quiet_idle_since = None;
            self.idle_reclaim_tier = IdleReclaimTier::Active;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverBridgeAction {
    KeepOpen,
    ArmGraceTimer(Instant),
    CloseNow,
}

/// Evaluates the 140ms cross-gap bridge state machine between the slim list and the external
/// hover preview card so moving across the `8px` gap keeps the popup alive, while leaving both
/// windows dismisses it cleanly.
fn next_hover_bridge_action(
    leave_at: Option<Instant>,
    keyboard_pinned: bool,
    over_preview: bool,
    over_main_window: bool,
    now: Instant,
) -> HoverBridgeAction {
    if over_preview || keyboard_pinned {
        return HoverBridgeAction::KeepOpen;
    }
    if let Some(left) = leave_at {
        if now.saturating_duration_since(left) >= Duration::from_millis(HOVER_BRIDGE_GRACE_MS) {
            HoverBridgeAction::CloseNow
        } else {
            HoverBridgeAction::KeepOpen
        }
    } else if !over_main_window {
        HoverBridgeAction::ArmGraceTimer(now)
    } else {
        HoverBridgeAction::KeepOpen
    }
}

/// Computes logical popup bounds beside the main window on non-Windows platforms.
fn compute_logical_popup_bounds(
    main_bounds: Bounds<gpui_kit::Pixels>,
    row_visual_center_y: f32,
    card_w: f32,
    total_w: f32,
    total_h: f32,
) -> (Bounds<gpui_kit::Pixels>, bool) {
    let main_vis_x = f32::from(main_bounds.origin.x) + window_shadow_margin();
    let main_vis_y = f32::from(main_bounds.origin.y) + window_shadow_margin();
    let main_vis_r =
        f32::from(main_bounds.origin.x + main_bounds.size.width) - window_shadow_margin();
    let fits_left = main_vis_x - HOVER_CARD_GAP - card_w >= 4.0;
    let (vis_x, on_left) = if fits_left {
        (main_vis_x - HOVER_CARD_GAP - HOVER_POPUP_CANVAS_WIDTH, true)
    } else {
        (main_vis_r + HOVER_CARD_GAP, false)
    };
    let anchor_y = main_vis_y + row_visual_center_y;
    let vis_y = (anchor_y - HOVER_POPUP_CANVAS_HEIGHT * 0.5).max(4.0);
    (
        Bounds::new(
            point(
                px(vis_x - window_shadow_margin()),
                px(vis_y - window_shadow_margin()),
            ),
            size(px(total_w), px(total_h)),
        ),
        on_left,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_bridge_keeps_popup_alive_across_gap_and_closes_after_grace() {
        let t0 = Instant::now();
        // Pointer leaves row: grace timer armed at t0 -> stays open at +80ms across the 8px gap
        assert_eq!(
            next_hover_bridge_action(
                Some(t0),
                false,
                false,
                false,
                t0 + Duration::from_millis(80)
            ),
            HoverBridgeAction::KeepOpen
        );
        // Pointer enters preview card -> stays open indefinitely
        assert_eq!(
            next_hover_bridge_action(
                Some(t0),
                false,
                true,
                false,
                t0 + Duration::from_millis(500)
            ),
            HoverBridgeAction::KeepOpen
        );
        // Grace timer expires without entering preview card -> closes
        assert_eq!(
            next_hover_bridge_action(
                Some(t0),
                false,
                false,
                false,
                t0 + Duration::from_millis(HOVER_BRIDGE_GRACE_MS + 5)
            ),
            HoverBridgeAction::CloseNow
        );
        // Keyboard-pinned preview stays open even when mouse rests outside both windows
        assert_eq!(
            next_hover_bridge_action(None, true, false, false, t0 + Duration::from_secs(5)),
            HoverBridgeAction::KeepOpen
        );
        // Leaving preview directly into desktop arms the grace timer
        let t_leave = t0 + Duration::from_secs(2);
        assert_eq!(
            next_hover_bridge_action(None, false, false, false, t_leave),
            HoverBridgeAction::ArmGraceTimer(t_leave)
        );
    }

    #[test]
    fn shell_morph_interpolates_offsets_dimensions_and_radius_smoothly() {
        let start = Instant::now();
        let morph = ShellMorphAnim {
            from_x: 145.0,
            from_y: 181.0,
            from_w: CAPSULE_IDLE_WIDTH,
            from_h: CAPSULE_IDLE_HEIGHT,
            from_r: CAPSULE_IDLE_RADIUS,
            to_x: 0.0,
            to_y: 0.0,
            to_w: LayoutSpec::WINDOW_SLIM_WIDTH,
            to_h: LayoutSpec::WINDOW_HEIGHT,
            to_r: LayoutSpec::WINDOW_RADIUS,
            inner_w: LayoutSpec::WINDOW_SLIM_WIDTH,
            inner_h: LayoutSpec::WINDOW_HEIGHT,
            fade_content: true,
            fluid_drawer: None,
            hold_at_start: false,
            glide_window: None,
            completion: MorphCompletion::None,
            spring: None,
            last_step_at: start,
            started_at: start,
            duration_ms: MotionSpec::FULL_EXPAND_MS,
        };

        let (x0, y0, w0, h0, r0, p0, done0) = morph.sample(start);
        assert_eq!(
            (x0, y0, w0, h0, r0, p0, done0),
            (145.0, 181.0, 38.0, 58.0, 19.0, 0.0, false)
        );

        let (xm, ym, wm, hm, rm, pm, donem) = morph.sample(start + Duration::from_millis(90));
        assert!(xm > 0.0 && xm < 145.0);
        assert!(ym > 0.0 && ym < 181.0);
        assert!(wm > CAPSULE_IDLE_WIDTH && wm < LayoutSpec::WINDOW_SLIM_WIDTH);
        assert!(hm > CAPSULE_IDLE_HEIGHT && hm < LayoutSpec::WINDOW_HEIGHT);
        assert!(rm < CAPSULE_IDLE_RADIUS && rm > LayoutSpec::WINDOW_RADIUS);
        assert!(pm > 0.85 && pm < 1.0);
        assert!(!donem);

        let (x1, y1, w1, h1, r1, p1, done1) = morph.sample(start + Duration::from_millis(240));
        assert_eq!(
            (x1, y1, w1, h1, r1, p1, done1),
            (
                0.0,
                0.0,
                LayoutSpec::WINDOW_SLIM_WIDTH,
                LayoutSpec::WINDOW_HEIGHT,
                LayoutSpec::WINDOW_RADIUS,
                1.0,
                true
            )
        );
    }

    #[test]
    fn free_mid_screen_capsule_expand_and_collapse_preserve_exact_pixel_continuity() {
        let work = ScreenRect::from_tuple((0, 0, 1920, 1040));
        // Free capsule parked near top-right (62px from right edge, outside snap threshold)
        let cap_rect = ScreenRect::from_tuple((1820, 60, 1858, 118));
        let placement = CapsulePlacement::Free {
            vis_x: 1820,
            vis_y: 60,
        };
        let (px_x, px_y, offset) =
            compute_panel_bounds_from_capsule(cap_rect, work, placement, None, 680, 420, 12);
        // Dual panel is clamped inside work area at (1228, 12), completely enclosing (1820..1858, 60..118)
        assert_eq!((px_x, px_y), (1228, 12));
        assert_eq!(offset, Some((592, 48)));
        // Initial expand frame renders at px_x + 592 == 1820, px_y + 48 == 60 (0px jump)
        assert_eq!(px_x + 592, cap_rect.left);
        assert_eq!(px_y + 48, cap_rect.top);

        // Collapsing back from (1228, 12, 1908, 432) converges purely in-place with no window glide
        let plan = compute_capsule_collapse_plan(
            ScreenRect::from_tuple((1228, 12, 1908, 432)),
            work,
            placement,
            10,
            16,
            1.0,
        );
        assert_eq!((plan.cap_x, plan.cap_y), (1820, 60));
        assert_eq!((plan.to_local_x, plan.to_local_y), (592.0, 48.0));
        assert!(plan.glide_window.is_none());
    }

    #[test]
    fn distant_panel_glides_smoothly_into_docked_capsule_with_zero_end_jump() {
        let work = ScreenRect::from_tuple((0, 0, 1920, 1040));
        let centered_panel = ScreenRect::from_tuple((796, 310, 1124, 730));
        let placement = CapsulePlacement::default();
        let plan = compute_capsule_collapse_plan(centered_panel, work, placement, 10, 16, 1.0);
        assert_eq!(plan.cap_x, 1920 - 38 - 10);
        assert!(plan.glide_window.is_some());
        if let Some(((sx, sy), (ex, ey))) = plan.glide_window {
            assert_eq!((sx, sy), (796, 310));
            // At p = 1.0, glided window origin + local shell offset matches exact capsule coordinates
            assert_eq!(ex + plan.to_local_x.round() as i32, plan.cap_x);
            assert_eq!(ey + plan.to_local_y.round() as i32, plan.cap_y);
        }
    }

    #[test]
    fn popup_position_supports_auto_edge_follow_cursor_caret_and_remember_last() {
        let work = Some((0, 0, 1920, 1040));
        let monitors = [(0, 0, 1920, 1040)];
        // AutoEdge docks cleanly against right edge, vertically centered.
        let edge = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::AutoEdge,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((400, 300)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(edge, Some((1920 - 680 - 12, (1040 - 420) / 2)));

        // FollowCursor tracks cursor and clamps cleanly when near bottom-right corner.
        let cur_mid = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::FollowCursor,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((300, 200)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(cur_mid, Some((318, 218)));
        let cur_corner = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::FollowCursor,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((1890, 1020)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(cur_corner, Some((1920 - 680 - 12, 1040 - 420 - 12)));

        // FollowCaret opens below caret when space allows, flips above near bottom, and falls back to cursor when absent.
        let caret_below = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::FollowCaret,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((100, 100)),
            cursor_work_area: work,
            caret_rect: Some((420, 240, 422, 260)),
            caret_work_area: work,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(caret_below, Some((420, 266)));

        let caret_above = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::FollowCaret,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((100, 100)),
            cursor_work_area: work,
            caret_rect: Some((420, 820, 422, 840)),
            caret_work_area: work,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(caret_above, Some((420, 820 - 6 - 420)));

        let caret_fallback = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::FollowCaret,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((300, 200)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: None,
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(caret_fallback, Some((318, 218)));

        // RememberLast restores previously dragged position safely when monitor is online,
        // and recenters on the active monitor if an external monitor was hot-unplugged.
        let remembered = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::RememberLast,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((100, 100)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: Some((520, 260)),
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(remembered, Some((520, 260)));

        let unplugged_fallback = compute_popup_visual_origin(PopupPositionInput {
            mode: WindowPopupPosition::RememberLast,
            phys_w: 680,
            phys_h: 420,
            margin: 12,
            cursor_pos: Some((100, 100)),
            cursor_work_area: work,
            caret_rect: None,
            caret_work_area: None,
            remembered_origin: Some((2600, 300)),
            fallback_work_area: work,
            all_work_areas: &monitors,
        });
        assert_eq!(
            unplugged_fallback,
            Some(((1920 - 680) / 2, (1040 - 420) / 2))
        );
    }

    #[test]
    fn partially_clamped_slim_to_dual_collapse_restores_exact_pre_expand_origin() {
        let work = Some((0, 0, 1920, 1040));
        // Slim panel at x=1400 expanded to Dual 680 -> clamped to sx=1228 (shifted left by 172px)
        let (tx, ty, lx, ly) = compute_slim_collapse_target(
            (1228, 280),
            Some((1228, 280)),
            Some((1400, 280)),
            work,
            (680, 328, 420, 12),
            1.0,
        );
        assert_eq!((tx, ty), (1400, 280));
        assert_eq!((lx, ly), (172.0, 0.0));
    }

    #[test]
    fn initial_popup_and_tray_bounds_land_directly_on_target_without_centered_flash() {
        let work = Some((0, 0, 2880, 1728));
        // 150% DPI display: 2880 phys / 1920 logical = 1.5
        let scale = estimate_display_scale_factor((0, 0, 2880, 1728), Some((1920.0, 1200.0)));
        assert!((scale - 1.5).abs() < 0.01);

        let monitors = [(0, 0, 2880, 1728)];
        let b = compute_initial_popup_window_bounds(
            (680.0, 420.0),
            scale,
            PopupPositionInput {
                mode: WindowPopupPosition::AutoEdge,
                phys_w: (680.0 * scale).round() as i32,
                phys_h: (420.0 * scale).round() as i32,
                margin: (DOCK_MARGIN_LOGICAL * scale).round() as i32,
                cursor_pos: Some((1000, 800)),
                cursor_work_area: work,
                caret_rect: None,
                caret_work_area: None,
                remembered_origin: None,
                fallback_work_area: work,
                all_work_areas: &monitors,
            },
        );
        let Some(bounds) = b else {
            return;
        };
        let expected_vis_x = (2880 - (680.0 * 1.5) as i32 - (12.0 * 1.5) as i32) as f32 / 1.5;
        assert!(
            (f32::from(bounds.origin.x) - (expected_vis_x - window_shadow_margin())).abs() < 1.0
        );
        assert_eq!(
            f32::from(bounds.size.width),
            680.0 + window_shadow_margin() * 2.0
        );

        let tray = compute_initial_tray_menu_bounds(2600, 1700, work, scale);
        assert!(tray.is_some());
        if let Some(tb) = tray {
            assert!(f32::from(tb.origin.x) > 1000.0);
            assert!(f32::from(tb.origin.y) > 500.0);
        }
    }

    #[test]
    fn blur_dismiss_respects_settings_and_exemption_guards() {
        assert!(should_dismiss_on_blur(false, false));
        assert!(!should_dismiss_on_blur(true, false));
        assert!(!should_dismiss_on_blur(false, true));
        assert!(!should_dismiss_on_blur(true, true));
    }

    #[test]
    fn remembered_tall_height_clamps_gently_to_work_area_and_survives_slim_dual_toggle() {
        // Tall custom height 680px fits cleanly on a 1080p work area (1040px tall).
        let h_1080 = clamp_height_to_work_area(680.0, Some((0, 0, 1920, 1040)), 1.0);
        assert_eq!(h_1080, 680.0);

        // On a smaller 768p secondary monitor (work area 720px tall), clamps gently without overflowing.
        let h_small = clamp_height_to_work_area(900.0, Some((0, 0, 1366, 720)), 1.0);
        assert_eq!(h_small, 720.0 - DOCK_MARGIN_LOGICAL * 2.0);

        // Collapsing dual -> slim preserves the custom 680px height without snapping back to 420px.
        let (tx, ty, lx, ly) = compute_slim_collapse_target(
            (1228, 120),
            Some((1228, 120)),
            Some((1400, 120)),
            Some((0, 0, 1920, 1040)),
            (680, 328, 680, 12),
            1.0,
        );
        assert_eq!((tx, ty), (1400, 120));
        assert_eq!((lx, ly), (172.0, 0.0));
    }

    #[test]
    fn edge_docked_drawer_expand_and_collapse_preserve_exact_edges_without_bounce() {
        let work = Some((0, 0, 1920, 1040));

        // 1. Flush against the right monitor edge (0px gap): expands left keeping right edge at 1920
        // without bouncing inward by 12px or overflowing `from_x + cur_w > target_w`.
        let flush_right_pre = (1592, 200);
        let flush_right_exp =
            compute_drawer_expand_origin(flush_right_pre, 328, 680, 420, work, 12);
        assert_eq!(flush_right_exp, (1240, 200));
        assert_eq!(flush_right_exp.0 + 680, 1920);
        assert_eq!(flush_right_pre.0 - flush_right_exp.0 + 328, 680);

        // Collapsing back from flush-right returns to exact (1592, 200) with zero edge drift.
        let (rx, ry, rlx, rly) = compute_slim_collapse_target(
            flush_right_exp,
            Some(flush_right_exp),
            Some(flush_right_pre),
            work,
            (680, 328, 420, 12),
            1.0,
        );
        assert_eq!((rx, ry), flush_right_pre);
        assert_eq!((rlx, rly), (352.0, 0.0));

        // 2. Flush against the left and top edges (0px gap): expands purely rightward with 0px origin shift.
        let flush_tl_pre = (0, 0);
        let flush_tl_exp = compute_drawer_expand_origin(flush_tl_pre, 328, 680, 420, work, 12);
        assert_eq!(flush_tl_exp, (0, 0));

        // 3. Flush against the bottom edge (0px gap): vertical origin stays pinned at 620.
        let flush_bottom_pre = (400, 620);
        let flush_bottom_exp =
            compute_drawer_expand_origin(flush_bottom_pre, 328, 680, 420, work, 12);
        assert_eq!(flush_bottom_exp, (400, 620));

        // 4. Custom remembered widths (slim=400, dual=820) tucked 4px from right edge:
        // preserves exact right edge at 1916 across both expand and collapse.
        let custom_pre = (1516, 180);
        let custom_exp = compute_drawer_expand_origin(custom_pre, 400, 820, 420, work, 12);
        assert_eq!(custom_exp, (1096, 180));
        assert_eq!(custom_exp.0 + 820, 1916);
        let (cx, cy, clx, cly) = compute_slim_collapse_target(
            custom_exp,
            Some(custom_exp),
            Some(custom_pre),
            work,
            (820, 400, 420, 12),
            1.0,
        );
        assert_eq!((cx, cy), custom_pre);
        assert_eq!((clx, cly), (420.0, 0.0));

        // 5. Panel slightly overlapping taskbar bottom edge stays vertically stationary (no vertical
        // jump or bottom clipping during horizontal drawer toggles).
        let overlap_bottom_pre = (1592, 650);
        let overlap_bottom_exp =
            compute_drawer_expand_origin(overlap_bottom_pre, 328, 680, 420, work, 12);
        assert_eq!(overlap_bottom_exp, (1240, 650));
        let (obx, oby, oblx, obly) = compute_slim_collapse_target(
            overlap_bottom_exp,
            Some(overlap_bottom_exp),
            Some(overlap_bottom_pre),
            work,
            (680, 328, 420, 12),
            1.0,
        );
        assert_eq!((obx, oby), overlap_bottom_pre);
        assert_eq!((oblx, obly), (352.0, 0.0));

        // 6. Negative-coordinate left monitor at 150% DPI: flush-right edge at x = 0 stays exact.
        let neg_work = Some((-2880, 0, 0, 1560));
        let neg_pre = (-492, 300); // 328 * 1.5 = 492px, right edge flush at 0
        let neg_exp = compute_drawer_expand_origin(neg_pre, 492, 1020, 630, neg_work, 18);
        assert_eq!(neg_exp, (-1020, 300));
        assert_eq!(neg_exp.0 + 1020, 0);
        let (nx, ny, nlx, nly) = compute_slim_collapse_target(
            neg_exp,
            Some(neg_exp),
            Some(neg_pre),
            neg_work,
            (1020, 492, 630, 18),
            1.5,
        );
        assert_eq!((nx, ny), neg_pre);
        assert!((nlx - 352.0).abs() < 0.01);
        assert_eq!(nly, 0.0);
    }

    #[test]
    fn shell_morph_hold_at_start_pins_first_frame_until_released() {
        let start = Instant::now();
        let mut morph = ShellMorphAnim {
            from_x: 352.0,
            from_y: 0.0,
            from_w: 328.0,
            from_h: 420.0,
            from_r: LayoutSpec::WINDOW_RADIUS,
            to_x: 0.0,
            to_y: 0.0,
            to_w: 680.0,
            to_h: 420.0,
            to_r: LayoutSpec::WINDOW_RADIUS,
            inner_w: 680.0,
            inner_h: 420.0,
            fade_content: false,
            fluid_drawer: None,
            hold_at_start: true,
            glide_window: None,
            completion: MorphCompletion::None,
            spring: None,
            last_step_at: start,
            started_at: start,
            duration_ms: MotionSpec::DRAWER_EXPAND_MS,
        };

        // Even 500ms later, `hold_at_start = true` pins progress strictly at 0.0 for zero-tear pre-paint.
        let held = morph.sample(start + Duration::from_millis(500));
        assert_eq!(
            held,
            (
                352.0,
                0.0,
                328.0,
                420.0,
                LayoutSpec::WINDOW_RADIUS,
                0.0,
                false
            )
        );

        // Once released, animation runs smoothly from start to target.
        morph.hold_at_start = false;
        let finished = morph.sample(start + Duration::from_millis(500));
        assert_eq!(
            finished,
            (0.0, 0.0, 680.0, 420.0, LayoutSpec::WINDOW_RADIUS, 1.0, true)
        );
    }

    #[test]
    fn tiered_idle_reclamation_transitions_at_10s_and_60s() {
        assert_eq!(
            next_idle_reclaim_tier(IdleReclaimTier::Active, Duration::from_secs(9)),
            None
        );
        assert_eq!(
            next_idle_reclaim_tier(IdleReclaimTier::Active, Duration::from_secs(10)),
            Some(IdleReclaimTier::LightReclaimed)
        );
        assert_eq!(
            next_idle_reclaim_tier(IdleReclaimTier::LightReclaimed, Duration::from_secs(59)),
            None
        );
        assert_eq!(
            next_idle_reclaim_tier(IdleReclaimTier::LightReclaimed, Duration::from_secs(60)),
            Some(IdleReclaimTier::DeepReclaimed)
        );
        assert_eq!(
            next_idle_reclaim_tier(IdleReclaimTier::DeepReclaimed, Duration::from_secs(600)),
            None
        );
    }

    #[test]
    fn standby_poll_interval_backs_off_progressively_while_idle() {
        assert_eq!(
            compute_standby_poll_interval(true, false, IdleReclaimTier::Active),
            Duration::from_millis(16)
        );
        assert_eq!(
            compute_standby_poll_interval(false, false, IdleReclaimTier::Active),
            Duration::from_millis(32)
        );
        assert_eq!(
            compute_standby_poll_interval(false, true, IdleReclaimTier::Active),
            Duration::from_millis(120)
        );
        assert_eq!(
            compute_standby_poll_interval(false, true, IdleReclaimTier::LightReclaimed),
            Duration::from_millis(240)
        );
        assert_eq!(
            compute_standby_poll_interval(false, true, IdleReclaimTier::DeepReclaimed),
            Duration::from_millis(360)
        );
    }
}
