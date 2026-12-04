//! Windows `WH_KEYBOARD_LL` low-level keyboard hook for runtime `Win+*` shortcut interception
//! and Settings shortcut recording capture.
//!
//! Pure-Rust decision state machines (`HookDecisionEngine`, `CaptureDecisionEngine`) live at the
//! top of this module with `#![forbid(unsafe_code)]`-equivalent safety, while Win32 hook FFI is
//! isolated strictly inside the private `win32_ll` submodule.

use std::time::{Duration, Instant};

use clipboardx_model::{HotkeyEventKind, PlatformError};
pub use clipboardx_platform_shared::HotkeyModifiers;

const VK_BACK: u32 = 0x08;
const VK_TAB: u32 = 0x09;
const VK_RETURN: u32 = 0x0D;
const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12;
const VK_CAPITAL: u32 = 0x14;
const VK_ESCAPE: u32 = 0x1B;
const VK_SPACE: u32 = 0x20;
const VK_PRIOR: u32 = 0x21;
const VK_NEXT: u32 = 0x22;
const VK_END: u32 = 0x23;
const VK_HOME: u32 = 0x24;
const VK_LEFT: u32 = 0x25;
const VK_UP: u32 = 0x26;
const VK_RIGHT: u32 = 0x27;
const VK_DOWN: u32 = 0x28;
const VK_INSERT: u32 = 0x2D;
const VK_DELETE: u32 = 0x2E;
const VK_L: u32 = 0x4C;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;
const VK_F1: u32 = 0x70;
const VK_F12: u32 = 0x7B;
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;
const VK_OEM_1: u32 = 0xBA;
const VK_OEM_PLUS: u32 = 0xBB;
const VK_OEM_COMMA: u32 = 0xBC;
const VK_OEM_MINUS: u32 = 0xBD;
const VK_OEM_PERIOD: u32 = 0xBE;
const VK_OEM_2: u32 = 0xBF;
const VK_OEM_3: u32 = 0xC0;
const VK_OEM_4: u32 = 0xDB;
const VK_OEM_5: u32 = 0xDC;
const VK_OEM_6: u32 = 0xDD;
const VK_OEM_7: u32 = 0xDE;

/// Maximum time a swallowed virtual-key stays latched without seeing its paired `KEYUP`.
/// If UAC, lock-screen, or an elevated window drops the `KEYUP`, the entry self-evicts so the
/// global shortcut never stays permanently swallowed.
const SWALLOWED_VK_TTL: Duration = Duration::from_secs(3);

/// Win32 power-management broadcast message ID (`WM_POWERBROADCAST`).
pub const WM_POWERBROADCAST_MSG: u32 = 0x0218;
/// System resumed from sleep/hibernation with user interaction (`PBT_APMRESUMESUSPEND`).
pub const PBT_APMRESUMESUSPEND_PARAM: usize = 0x0007;
/// System resumed automatically from sleep/hibernation (`PBT_APMRESUMEAUTOMATIC`).
pub const PBT_APMRESUMEAUTOMATIC_PARAM: usize = 0x0012;

/// Returns `true` when `(msg, wparam)` represents a Windows sleep/hibernate wake event that
/// requires reinstalling `WH_KEYBOARD_LL` and clearing any latched key state.
pub const fn is_power_resume_event(msg: u32, wparam: usize) -> bool {
    msg == WM_POWERBROADCAST_MSG
        && (wparam == PBT_APMRESUMESUSPEND_PARAM || wparam == PBT_APMRESUMEAUTOMATIC_PARAM)
}

/// One shortcut binding delegated to the Windows low-level keyboard hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookBinding {
    pub event: HotkeyEventKind,
    pub modifiers: HotkeyModifiers,
    pub vk: u32,
}

/// Normalized keyboard event fed into pure-Rust hook/capture decision engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawKeyInput {
    pub vk: u32,
    pub is_key_down: bool,
    pub is_injected_self: bool,
    pub physical_mods: HotkeyModifiers,
}

/// Output of [`HookDecisionEngine::process`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookDecision {
    pub suppress: bool,
    pub send_win_mask: bool,
    pub emit: Option<HotkeyEventKind>,
}

impl HookDecision {
    const PASS: Self = Self {
        suppress: false,
        send_win_mask: false,
        emit: None,
    };
}

/// Events emitted by the short-lived Settings hotkey capture guard on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturedHotkeyEvent {
    Cancelled,
    MissingModifier,
    ReservedBlocked(String),
    Unsupported(String),
    Captured(String),
}

/// Output of [`CaptureDecisionEngine::process`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureDecision {
    pub suppress: bool,
    pub send_win_mask: bool,
    pub event: Option<CapturedHotkeyEvent>,
}

impl CaptureDecision {
    const PASS: Self = Self {
        suppress: false,
        send_win_mask: false,
        event: None,
    };
}

/// Returns `true` for Windows security-reserved shortcuts (`Win+L`, `Ctrl+Alt+Delete`) that must
/// never be swallowed or overridden by a low-level hook.
pub const fn is_reserved_system_key(mods: HotkeyModifiers, vk: u32) -> bool {
    (mods.meta && vk == VK_L) || (mods.ctrl && mods.alt && vk == VK_DELETE)
}

const fn is_modifier_vk(vk: u32) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_CAPITAL
            | VK_LWIN
            | VK_RWIN
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
    )
}

fn format_canonical_hotkey(mods: HotkeyModifiers, canonical_key: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if mods.ctrl {
        parts.push("Ctrl");
    }
    if mods.alt {
        parts.push("Alt");
    }
    if mods.shift {
        parts.push("Shift");
    }
    if mods.meta {
        parts.push("Win");
    }
    parts.push(canonical_key);
    parts.join("+")
}

/// Maps a Win32 virtual-key code back into its canonical ClipboardX hotkey display token.
pub fn vk_to_canonical_key(vk: u32) -> Option<&'static str> {
    match vk {
        0x41 => Some("A"),
        0x42 => Some("B"),
        0x43 => Some("C"),
        0x44 => Some("D"),
        0x45 => Some("E"),
        0x46 => Some("F"),
        0x47 => Some("G"),
        0x48 => Some("H"),
        0x49 => Some("I"),
        0x4A => Some("J"),
        0x4B => Some("K"),
        0x4C => Some("L"),
        0x4D => Some("M"),
        0x4E => Some("N"),
        0x4F => Some("O"),
        0x50 => Some("P"),
        0x51 => Some("Q"),
        0x52 => Some("R"),
        0x53 => Some("S"),
        0x54 => Some("T"),
        0x55 => Some("U"),
        0x56 => Some("V"),
        0x57 => Some("W"),
        0x58 => Some("X"),
        0x59 => Some("Y"),
        0x5A => Some("Z"),
        0x30 => Some("0"),
        0x31 => Some("1"),
        0x32 => Some("2"),
        0x33 => Some("3"),
        0x34 => Some("4"),
        0x35 => Some("5"),
        0x36 => Some("6"),
        0x37 => Some("7"),
        0x38 => Some("8"),
        0x39 => Some("9"),
        0x70 => Some("F1"),
        0x71 => Some("F2"),
        0x72 => Some("F3"),
        0x73 => Some("F4"),
        0x74 => Some("F5"),
        0x75 => Some("F6"),
        0x76 => Some("F7"),
        0x77 => Some("F8"),
        0x78 => Some("F9"),
        0x79 => Some("F10"),
        0x7A => Some("F11"),
        0x7B => Some("F12"),
        VK_SPACE => Some("Space"),
        VK_TAB => Some("Tab"),
        VK_RETURN => Some("Enter"),
        VK_BACK => Some("Backspace"),
        VK_INSERT => Some("Insert"),
        VK_DELETE => Some("Delete"),
        VK_HOME => Some("Home"),
        VK_END => Some("End"),
        VK_PRIOR => Some("PageUp"),
        VK_NEXT => Some("PageDown"),
        VK_UP => Some("Up"),
        VK_DOWN => Some("Down"),
        VK_LEFT => Some("Left"),
        VK_RIGHT => Some("Right"),
        VK_OEM_5 => Some("\\"),
        VK_OEM_3 => Some("`"),
        VK_OEM_MINUS => Some("-"),
        VK_OEM_PLUS => Some("="),
        VK_OEM_4 => Some("["),
        VK_OEM_6 => Some("]"),
        VK_OEM_1 => Some(";"),
        VK_OEM_7 => Some("'"),
        VK_OEM_COMMA => Some(","),
        VK_OEM_PERIOD => Some("."),
        VK_OEM_2 => Some("/"),
        _ => None,
    }
}

/// Pure-Rust runtime hook state machine: matches overridden `Win+*` shortcuts, suppresses
/// auto-repeat and paired `KEYUP`, skips self-injected masks, and never blocks security keys.
#[derive(Debug, Clone)]
pub struct HookDecisionEngine {
    bindings: Vec<HookBinding>,
    swallowed_vks: Vec<(u32, Instant)>,
}

impl HookDecisionEngine {
    pub fn new(bindings: Vec<HookBinding>) -> Self {
        Self {
            bindings,
            swallowed_vks: Vec::new(),
        }
    }

    /// Clears all latched virtual-key entries (invoked on sleep/hibernate resume so any key
    /// whose `KEYUP` was lost across power transitions never remains stuck).
    pub fn reset_latched_state(&mut self) {
        self.swallowed_vks.clear();
    }

    pub fn process(&mut self, input: RawKeyInput) -> HookDecision {
        self.process_at(input, Instant::now())
    }

    pub fn process_at(&mut self, input: RawKeyInput, now: Instant) -> HookDecision {
        if input.is_injected_self {
            return HookDecision::PASS;
        }

        self.swallowed_vks
            .retain(|(_, since)| now.saturating_duration_since(*since) < SWALLOWED_VK_TTL);

        if is_reserved_system_key(input.physical_mods, input.vk) {
            return HookDecision::PASS;
        }

        if !input.is_key_down {
            if let Some(pos) = self
                .swallowed_vks
                .iter()
                .position(|&(vk, _)| vk == input.vk)
            {
                self.swallowed_vks.swap_remove(pos);
                return HookDecision {
                    suppress: true,
                    send_win_mask: false,
                    emit: None,
                };
            }
            return HookDecision::PASS;
        }

        if is_modifier_vk(input.vk) {
            return HookDecision::PASS;
        }

        let Some(binding) = self
            .bindings
            .iter()
            .find(|b| b.vk == input.vk && b.modifiers == input.physical_mods)
        else {
            return HookDecision::PASS;
        };

        if let Some((_, since)) = self
            .swallowed_vks
            .iter_mut()
            .find(|(vk, _)| *vk == input.vk)
        {
            *since = now;
            return HookDecision {
                suppress: true,
                send_win_mask: false,
                emit: None,
            };
        }

        self.swallowed_vks.push((input.vk, now));
        HookDecision {
            suppress: true,
            send_win_mask: binding.modifiers.meta,
            emit: Some(binding.event),
        }
    }
}

/// Pure-Rust recording state machine used while capturing a custom shortcut in Settings.
#[derive(Debug, Default, Clone)]
pub struct CaptureDecisionEngine {
    swallowed_vks: Vec<(u32, Instant)>,
}

impl CaptureDecisionEngine {
    pub fn new() -> Self {
        Self {
            swallowed_vks: Vec::new(),
        }
    }

    pub fn process(&mut self, input: RawKeyInput) -> CaptureDecision {
        self.process_at(input, Instant::now())
    }

    pub fn process_at(&mut self, input: RawKeyInput, now: Instant) -> CaptureDecision {
        if input.is_injected_self {
            return CaptureDecision::PASS;
        }

        self.swallowed_vks
            .retain(|(_, since)| now.saturating_duration_since(*since) < SWALLOWED_VK_TTL);

        if !input.is_key_down {
            if let Some(pos) = self
                .swallowed_vks
                .iter()
                .position(|&(vk, _)| vk == input.vk)
            {
                self.swallowed_vks.swap_remove(pos);
                return CaptureDecision {
                    suppress: true,
                    send_win_mask: false,
                    event: None,
                };
            }
            return CaptureDecision::PASS;
        }

        if is_modifier_vk(input.vk) {
            return CaptureDecision::PASS;
        }

        if is_reserved_system_key(input.physical_mods, input.vk) {
            let key_label = vk_to_canonical_key(input.vk).unwrap_or("Key");
            let spec = format_canonical_hotkey(input.physical_mods, key_label);
            // Never swallow Windows security keys (Win+L / Ctrl+Alt+Delete).
            return CaptureDecision {
                suppress: false,
                send_win_mask: false,
                event: Some(CapturedHotkeyEvent::ReservedBlocked(spec)),
            };
        }

        if let Some((_, since)) = self
            .swallowed_vks
            .iter_mut()
            .find(|(vk, _)| *vk == input.vk)
        {
            *since = now;
            return CaptureDecision {
                suppress: true,
                send_win_mask: false,
                event: None,
            };
        }

        self.swallowed_vks.push((input.vk, now));

        if input.vk == VK_ESCAPE {
            return CaptureDecision {
                suppress: true,
                send_win_mask: input.physical_mods.meta,
                event: Some(CapturedHotkeyEvent::Cancelled),
            };
        }

        let Some(canonical_key) = vk_to_canonical_key(input.vk) else {
            return CaptureDecision {
                suppress: true,
                send_win_mask: input.physical_mods.meta,
                event: Some(CapturedHotkeyEvent::Unsupported(format!(
                    "VK_0x{:02X}",
                    input.vk
                ))),
            };
        };

        let is_fn_key = (VK_F1..=VK_F12).contains(&input.vk);
        if !input.physical_mods.has_primary() && !is_fn_key {
            return CaptureDecision {
                suppress: true,
                send_win_mask: false,
                event: Some(CapturedHotkeyEvent::MissingModifier),
            };
        }

        let spec = format_canonical_hotkey(input.physical_mods, canonical_key);
        CaptureDecision {
            suppress: true,
            send_win_mask: input.physical_mods.meta,
            event: Some(CapturedHotkeyEvent::Captured(spec)),
        }
    }
}

/// Active Windows low-level keyboard hook for overridden `Win+*` system hotkeys.
pub struct WinHotkeyHook {
    inner: win32_ll::HookWorker<HotkeyEventKind>,
}

impl WinHotkeyHook {
    pub fn start(bindings: Vec<HookBinding>) -> Result<Self, PlatformError> {
        let inner = win32_ll::start_runtime_hook(bindings)?;
        Ok(Self { inner })
    }

    pub fn try_recv(&self) -> Option<HotkeyEventKind> {
        self.inner.try_recv()
    }
}

/// Short-lived Windows low-level keyboard hook active only while recording a hotkey in Settings.
pub struct WinHotkeyCaptureGuard {
    inner: win32_ll::HookWorker<CapturedHotkeyEvent>,
}

impl WinHotkeyCaptureGuard {
    pub fn start() -> Result<Option<Self>, PlatformError> {
        let inner = win32_ll::start_capture_hook()?;
        Ok(Some(Self { inner }))
    }

    pub fn try_recv(&self) -> Option<CapturedHotkeyEvent> {
        self.inner.try_recv()
    }
}

mod win32_ll {
    #![allow(unsafe_code)]

    use std::cell::RefCell;
    use std::mem::size_of;
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, Receiver, SyncSender};
    use std::thread::{self, JoinHandle};

    use clipboardx_model::{HotkeyEventKind, PlatformError};
    use clipboardx_platform_shared::HotkeyModifiers;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW,
        PostThreadMessageW, RegisterClassW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
        WINDOW_EX_STYLE, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
        WS_POPUP,
    };
    use windows::core::PCWSTR;

    use super::{
        CaptureDecisionEngine, CapturedHotkeyEvent, HookBinding, HookDecisionEngine, RawKeyInput,
        is_power_resume_event,
    };
    use crate::input::is_vk_down;

    /// Tag placed in `KEYBDINPUT::dwExtraInfo` so our hook callback ignores our own mask keyup.
    const CLIPBOARDX_MASK_EXTRA_INFO: usize = 0x4342_584D;
    /// Microsoft-reserved unassigned virtual key used to suppress the Start menu after `Win+*`.
    const VK_WIN_MASK: u16 = 0xE8;
    const POWER_WATCHER_CLASS_UTF16: &[u16] = &[
        b'C' as u16,
        b'l' as u16,
        b'i' as u16,
        b'p' as u16,
        b'b' as u16,
        b'o' as u16,
        b'a' as u16,
        b'r' as u16,
        b'd' as u16,
        b'X' as u16,
        b'H' as u16,
        b'o' as u16,
        b'o' as u16,
        b'k' as u16,
        b'P' as u16,
        b'w' as u16,
        b'r' as u16,
        0,
    ];

    struct RuntimeThreadState {
        engine: HookDecisionEngine,
        tx: SyncSender<HotkeyEventKind>,
        hhook: Option<HHOOK>,
    }

    struct CaptureThreadState {
        engine: CaptureDecisionEngine,
        tx: SyncSender<CapturedHotkeyEvent>,
    }

    thread_local! {
        static RUNTIME_STATE: RefCell<Option<RuntimeThreadState>> = const { RefCell::new(None) };
        static CAPTURE_STATE: RefCell<Option<CaptureThreadState>> = const { RefCell::new(None) };
    }

    pub(super) struct HookWorker<T> {
        thread_id: u32,
        rx: Receiver<T>,
        join_handle: Option<JoinHandle<()>>,
    }

    impl<T> HookWorker<T> {
        pub(super) fn try_recv(&self) -> Option<T> {
            self.rx.try_recv().ok()
        }
    }

    impl<T> Drop for HookWorker<T> {
        fn drop(&mut self) {
            // SAFETY: `self.thread_id` was captured from the live hook worker thread after its
            // message queue was created via `PeekMessageW`. Posting `WM_QUIT` wakes `GetMessageW`
            // so the thread unhooks and exits cleanly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(handle) = self.join_handle.take() {
                let _ = handle.join();
            }
        }
    }

    pub(super) fn start_runtime_hook(
        bindings: Vec<HookBinding>,
    ) -> Result<HookWorker<HotkeyEventKind>, PlatformError> {
        let (event_tx, event_rx) = mpsc::sync_channel::<HotkeyEventKind>(32);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

        let handle = thread::Builder::new()
            .name("clipboardx-hotkey-hook".to_owned())
            .spawn(move || {
                ensure_message_queue();
                RUNTIME_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(RuntimeThreadState {
                        engine: HookDecisionEngine::new(bindings),
                        tx: event_tx,
                        hhook: None,
                    });
                });

                let hook_res = install_keyboard_hook(runtime_hook_proc);
                match hook_res {
                    Ok(h) => {
                        RUNTIME_STATE.with(|cell| {
                            if let Some(state) = cell.borrow_mut().as_mut() {
                                state.hhook = Some(h);
                            }
                        });
                        // Create a hidden top-level (`WS_POPUP`, NOT `HWND_MESSAGE`) window on
                        // this thread so Windows delivers `WM_POWERBROADCAST` resume notifications.
                        let power_hwnd = create_power_watcher_window();
                        // SAFETY: `GetCurrentThreadId` has no preconditions.
                        let tid = unsafe { GetCurrentThreadId() };
                        let _ = ready_tx.send(Ok(tid));

                        run_message_loop();

                        if let Some(hwnd) = power_hwnd {
                            // SAFETY: `hwnd` was created on this thread by `create_power_watcher_window`.
                            unsafe {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                        let active_hook = RUNTIME_STATE.with(|cell| {
                            cell.borrow_mut()
                                .take()
                                .and_then(|mut state| state.hhook.take())
                        });
                        if let Some(hhook) = active_hook {
                            uninstall_keyboard_hook(hhook);
                        }
                    }
                    Err(err) => {
                        RUNTIME_STATE.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        let _ = ready_tx.send(Err(err));
                    }
                }
            })
            .map_err(|err| {
                PlatformError::Hotkey(format!("spawn hotkey hook thread failed: {err}"))
            })?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| PlatformError::Hotkey("hotkey hook thread exited before init".to_owned()))?
            .map_err(PlatformError::Hotkey)?;

        Ok(HookWorker {
            thread_id,
            rx: event_rx,
            join_handle: Some(handle),
        })
    }

    pub(super) fn start_capture_hook() -> Result<HookWorker<CapturedHotkeyEvent>, PlatformError> {
        let (event_tx, event_rx) = mpsc::sync_channel::<CapturedHotkeyEvent>(8);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

        let handle = thread::Builder::new()
            .name("clipboardx-hotkey-capture".to_owned())
            .spawn(move || {
                ensure_message_queue();
                CAPTURE_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(CaptureThreadState {
                        engine: CaptureDecisionEngine::new(),
                        tx: event_tx,
                    });
                });

                let hook_res = install_keyboard_hook(capture_hook_proc);
                let hhook = match hook_res {
                    Ok(h) => {
                        // SAFETY: `GetCurrentThreadId` has no preconditions.
                        let tid = unsafe { GetCurrentThreadId() };
                        let _ = ready_tx.send(Ok(tid));
                        h
                    }
                    Err(err) => {
                        CAPTURE_STATE.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                run_message_loop();
                uninstall_keyboard_hook(hhook);
                CAPTURE_STATE.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            })
            .map_err(|err| {
                PlatformError::Hotkey(format!("spawn hotkey capture thread failed: {err}"))
            })?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| {
                PlatformError::Hotkey("hotkey capture thread exited before init".to_owned())
            })?
            .map_err(PlatformError::Hotkey)?;

        Ok(HookWorker {
            thread_id,
            rx: event_rx,
            join_handle: Some(handle),
        })
    }

    fn ensure_message_queue() {
        let mut msg = MSG::default();
        // SAFETY: `PeekMessageW` with `PM_NOREMOVE` forces Windows to materialize a thread message
        // queue before `ready_tx` publishes the thread ID for `PostThreadMessageW(WM_QUIT)`.
        unsafe {
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        }
    }

    fn install_keyboard_hook(
        proc: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
    ) -> Result<HHOOK, String> {
        // SAFETY: `proc` is a valid `WH_KEYBOARD_LL` callback running on this thread's message loop.
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), None, 0) }
            .map_err(|err| format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"))
    }

    fn uninstall_keyboard_hook(hhook: HHOOK) {
        // SAFETY: `hhook` was returned by `SetWindowsHookExW` on this thread and is unhooked once.
        unsafe {
            let _ = UnhookWindowsHookEx(hhook);
        }
    }

    fn create_power_watcher_window() -> Option<HWND> {
        // SAFETY: Registers a process-wide hidden window class once (idempotent if already
        // registered) and creates an invisible 0x0 top-level `WS_POPUP` window on the hook thread
        // so `WM_POWERBROADCAST` wake broadcasts reach `power_watcher_wndproc`.
        unsafe {
            let hmodule = GetModuleHandleW(None).ok()?;
            let hinstance = HINSTANCE(hmodule.0);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(power_watcher_wndproc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(POWER_WATCHER_CLASS_UTF16.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(POWER_WATCHER_CLASS_UTF16.as_ptr()),
                PCWSTR(POWER_WATCHER_CLASS_UTF16.as_ptr()),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()
        }
    }

    fn reinstall_runtime_hook_on_power_resume() {
        RUNTIME_STATE.with(|cell| {
            let Ok(mut borrow) = cell.try_borrow_mut() else {
                return;
            };
            let Some(state) = borrow.as_mut() else {
                return;
            };
            state.engine.reset_latched_state();
            if let Some(old_hook) = state.hhook.take() {
                uninstall_keyboard_hook(old_hook);
            }
            match install_keyboard_hook(runtime_hook_proc) {
                Ok(new_hook) => {
                    state.hhook = Some(new_hook);
                    tracing::debug!("reinstalled Windows WH_KEYBOARD_LL hook after power resume");
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "failed to reinstall Windows WH_KEYBOARD_LL hook after power resume"
                    );
                }
            }
        });
    }

    unsafe extern "system" fn power_watcher_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if is_power_resume_event(msg, wparam.0) {
            reinstall_runtime_hook_on_power_resume();
        }
        // SAFETY: Delegates default message handling to `DefWindowProcW`.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn run_message_loop() {
        let mut msg = MSG::default();
        loop {
            // SAFETY: `GetMessageW` blocks until a message or `WM_QUIT` arrives for this thread.
            // Returns > 0 for normal messages, 0 on `WM_QUIT`, and -1 on error.
            let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if res.0 <= 0 {
                break;
            }
            // SAFETY: Dispatches window messages (including `WM_POWERBROADCAST`) to our hidden
            // power-watcher `WndProc` on this thread.
            unsafe {
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    fn parse_hook_input(wparam: WPARAM, lparam: LPARAM) -> Option<RawKeyInput> {
        let msg = wparam.0 as u32;
        let is_key_down = match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return None,
        };
        if lparam.0 == 0 {
            return None;
        }
        // SAFETY: For `WH_KEYBOARD_LL` with `nCode == HC_ACTION`, Windows guarantees `lparam`
        // points to a valid `KBDLLHOOKSTRUCT` for the duration of the hook callback.
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let is_injected_self = kb.dwExtraInfo == CLIPBOARDX_MASK_EXTRA_INFO;
        let physical_mods = query_physical_modifiers();
        Some(RawKeyInput {
            vk: kb.vkCode,
            is_key_down,
            is_injected_self,
            physical_mods,
        })
    }

    fn query_physical_modifiers() -> HotkeyModifiers {
        HotkeyModifiers {
            ctrl: is_vk_down(i32::from(VK_CONTROL.0)),
            alt: is_vk_down(i32::from(VK_MENU.0)),
            shift: is_vk_down(i32::from(VK_SHIFT.0)),
            meta: is_vk_down(i32::from(VK_LWIN.0)) || is_vk_down(i32::from(VK_RWIN.0)),
        }
    }

    fn schedule_win_menu_mask() {
        static MASK_TX: OnceLock<SyncSender<()>> = OnceLock::new();
        let tx = MASK_TX.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<()>(8);
            let _ = thread::Builder::new()
                .name("clipboardx-win-mask".to_owned())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        send_win_menu_mask();
                    }
                });
            tx
        });
        // Non-blocking handoff keeps `WH_KEYBOARD_LL` callback sub-millisecond so Windows
        // `LowLevelHooksTimeout` can never silently unhook our keyboard listener under load.
        let _ = tx.try_send(());
    }

    fn send_win_menu_mask() {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(VK_WIN_MASK),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: CLIPBOARDX_MASK_EXTRA_INFO,
                },
            },
        };
        // SAFETY: `input` is a fully initialized single `INPUT_KEYBOARD` record with exact struct
        // size; `dwExtraInfo` tags the event so our hook passes it straight through.
        unsafe {
            let _ = SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    unsafe extern "system" fn runtime_hook_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code == HC_ACTION as i32
            && let Some(input) = parse_hook_input(wparam, lparam)
            && !input.is_injected_self
        {
            let decision = RUNTIME_STATE.with(|cell| {
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    return None;
                };
                let state = borrow.as_mut()?;
                let dec = state.engine.process(input);
                if let Some(ev) = dec.emit {
                    let _ = state.tx.try_send(ev);
                }
                Some(dec)
            });

            if let Some(dec) = decision {
                if dec.send_win_mask {
                    schedule_win_menu_mask();
                }
                if dec.suppress {
                    return LRESULT(1);
                }
            }
        }
        // SAFETY: Forwarding unhandled hook events to `CallNextHookEx` is required by Win32.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn capture_hook_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code == HC_ACTION as i32
            && let Some(input) = parse_hook_input(wparam, lparam)
            && !input.is_injected_self
        {
            let decision = CAPTURE_STATE.with(|cell| {
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    return None;
                };
                let state = borrow.as_mut()?;
                let dec = state.engine.process(input);
                if let Some(ev) = dec.event.clone() {
                    let _ = state.tx.try_send(ev);
                }
                Some(dec)
            });

            if let Some(dec) = decision {
                if dec.send_win_mask {
                    schedule_win_menu_mask();
                }
                if dec.suppress {
                    return LRESULT(1);
                }
            }
        }
        // SAFETY: Forwarding unhandled hook events to `CallNextHookEx` is required by Win32.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN_ONLY: HotkeyModifiers = HotkeyModifiers {
        ctrl: false,
        alt: false,
        shift: false,
        meta: true,
    };

    const CTRL_ALT: HotkeyModifiers = HotkeyModifiers {
        ctrl: true,
        alt: true,
        shift: false,
        meta: false,
    };

    const NO_MODS: HotkeyModifiers = HotkeyModifiers {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
    };

    #[test]
    fn runtime_hook_engine_emits_once_suppresses_repeat_and_evicts_stale_latch() {
        let mut engine = HookDecisionEngine::new(vec![HookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: WIN_ONLY,
            vk: 0x56,
        }]);
        let t0 = Instant::now();

        let first = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0,
        );
        assert!(first.suppress);
        assert!(first.send_win_mask);
        assert_eq!(first.emit, Some(HotkeyEventKind::TogglePanelPressed));

        // OS auto-repeat stays suppressed without re-emitting.
        let repeat = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0 + Duration::from_millis(120),
        );
        assert!(repeat.suppress);
        assert!(!repeat.send_win_mask);
        assert_eq!(repeat.emit, None);

        // If KEYUP is dropped across UAC, TTL eviction restores normal trigger after 3s.
        let recovered = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0 + Duration::from_secs(4),
        );
        assert!(recovered.suppress);
        assert_eq!(recovered.emit, Some(HotkeyEventKind::TogglePanelPressed));

        // Paired KEYUP is swallowed cleanly.
        let up = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: false,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0 + Duration::from_secs(4) + Duration::from_millis(20),
        );
        assert!(up.suppress);
        assert_eq!(up.emit, None);
    }

    #[test]
    fn runtime_and_capture_engines_never_swallow_reserved_security_keys() {
        let mut runtime = HookDecisionEngine::new(vec![HookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: WIN_ONLY,
            vk: VK_L,
        }]);
        let win_l = runtime.process(RawKeyInput {
            vk: VK_L,
            is_key_down: true,
            is_injected_self: false,
            physical_mods: WIN_ONLY,
        });
        assert!(!win_l.suppress);
        assert_eq!(win_l.emit, None);

        let mut capture = CaptureDecisionEngine::new();
        let cad = capture.process(RawKeyInput {
            vk: VK_DELETE,
            is_key_down: true,
            is_injected_self: false,
            physical_mods: CTRL_ALT,
        });
        assert!(!cad.suppress);
        assert_eq!(
            cad.event,
            Some(CapturedHotkeyEvent::ReservedBlocked(
                "Ctrl+Alt+Delete".to_owned()
            ))
        );
    }

    #[test]
    fn capture_engine_handles_cancel_missing_modifier_fn_key_and_win_combo() {
        let mut capture = CaptureDecisionEngine::new();
        let t0 = Instant::now();

        let esc = capture.process_at(
            RawKeyInput {
                vk: VK_ESCAPE,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: NO_MODS,
            },
            t0,
        );
        assert!(esc.suppress);
        assert_eq!(esc.event, Some(CapturedHotkeyEvent::Cancelled));

        let bare_v = capture.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: NO_MODS,
            },
            t0 + Duration::from_millis(10),
        );
        assert!(bare_v.suppress);
        assert_eq!(bare_v.event, Some(CapturedHotkeyEvent::MissingModifier));

        let bare_f8 = capture.process_at(
            RawKeyInput {
                vk: 0x77,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: NO_MODS,
            },
            t0 + Duration::from_millis(20),
        );
        assert!(bare_f8.suppress);
        assert_eq!(
            bare_f8.event,
            Some(CapturedHotkeyEvent::Captured("F8".to_owned()))
        );

        let win_e = capture.process_at(
            RawKeyInput {
                vk: 0x45,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0 + Duration::from_millis(30),
        );
        assert!(win_e.suppress);
        assert!(win_e.send_win_mask);
        assert_eq!(
            win_e.event,
            Some(CapturedHotkeyEvent::Captured("Win+E".to_owned()))
        );
    }

    #[test]
    fn power_resume_event_classifier_and_latch_reset_prevent_stuck_hotkeys() {
        assert!(is_power_resume_event(
            WM_POWERBROADCAST_MSG,
            PBT_APMRESUMEAUTOMATIC_PARAM
        ));
        assert!(is_power_resume_event(
            WM_POWERBROADCAST_MSG,
            PBT_APMRESUMESUSPEND_PARAM
        ));
        // Suspend or unrelated messages must not trigger a hook reinstall.
        assert!(!is_power_resume_event(WM_POWERBROADCAST_MSG, 0x0004));
        assert!(!is_power_resume_event(0x0001, PBT_APMRESUMEAUTOMATIC_PARAM));

        let mut engine = HookDecisionEngine::new(vec![HookBinding {
            event: HotkeyEventKind::TogglePanelPressed,
            modifiers: WIN_ONLY,
            vk: 0x56,
        }]);
        let t0 = Instant::now();

        // Latch Win+V without delivering KEYUP (simulates sleep while key is held).
        let first = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0,
        );
        assert_eq!(first.emit, Some(HotkeyEventKind::TogglePanelPressed));

        // Before reset, a rapid second press is suppressed as auto-repeat.
        let blocked = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0 + Duration::from_millis(50),
        );
        assert_eq!(blocked.emit, None);

        // After power-resume latch reset, Win+V immediately fires again without waiting 3s TTL.
        engine.reset_latched_state();
        let after_resume = engine.process_at(
            RawKeyInput {
                vk: 0x56,
                is_key_down: true,
                is_injected_self: false,
                physical_mods: WIN_ONLY,
            },
            t0 + Duration::from_millis(60),
        );
        assert!(after_resume.suppress);
        assert_eq!(after_resume.emit, Some(HotkeyEventKind::TogglePanelPressed));
    }
}
