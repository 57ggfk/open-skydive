//! Low-level mouse and keyboard watcher.
//!
//! Hooks run on a dedicated thread with its own message loop. Human hardware input
//! trips the security gate (takeover). A consent receipt is minted only for a
//! physical press-and-release inside the armed overlay card rectangle while that
//! card generation is live; any other desktop click is ignored.
//!
//! Hook callbacks must never block: every path below is lock-free (atomics plus a
//! never-freed gate slot), because a hook that waits on a mutex stalls the system
//! input queue for every process.
use crate::platform::GlobalInputWatcher;
use crate::security::Gate;
use crate::types::{ErrorCode, InputOrigin, Result, SkydiveError};
use ::windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
use ::windows::Win32::System::Threading::GetCurrentThreadId;
use ::windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_QUIT,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};

const WM_LBUTTONDOWN_MSG: u32 = 0x0201;
const WM_LBUTTONUP_MSG: u32 = 0x0202;
const MSLLHF_INJECTED: u32 = 1;
const LLKHF_INJECTED: u32 = 16;

/// Replaceable gate slot: a leaked `Box<Gate>` that is never freed, so a hook
/// callback that reads it can never observe freed memory.
static GATE_SLOT: AtomicPtr<Gate> = AtomicPtr::new(std::ptr::null_mut());
static STARTED: AtomicBool = AtomicBool::new(false);
static HUMAN_PENDING: AtomicBool = AtomicBool::new(false);
static INJECTED_PENDING: AtomicBool = AtomicBool::new(false);
/// Set by the injector while a key is held, so a hook can release it synchronously.
static HELD_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Consent arming state. Written only by the adapter on the owner thread; read by the
/// mouse hook. `ARMED_GEN` is 0 when no card is live.
static ARMED_GEN: AtomicU64 = AtomicU64::new(0);
static ARMED_LEFT: AtomicI32 = AtomicI32::new(0);
static ARMED_TOP: AtomicI32 = AtomicI32::new(0);
static ARMED_RIGHT: AtomicI32 = AtomicI32::new(0);
static ARMED_BOTTOM: AtomicI32 = AtomicI32::new(0);
static ARMED_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
static PRESS_GEN: AtomicU64 = AtomicU64::new(0);
static RELEASE_GEN: AtomicU64 = AtomicU64::new(0);

/// Physical consent signal minted from a press-and-release inside the armed card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsentSignal {
    generation: u64,
}

impl ConsentSignal {
    /// The card generation this approval belongs to.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Rectangular card bounds in physical screen pixels.
#[derive(Clone, Copy, Debug)]
pub struct CardBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Low-level watcher. The hooks are asynchronous; `poll` drains pending origins.
pub struct InputWatcher {
    gate: Gate,
    thread_id: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    next_generation: AtomicU64,
}

impl InputWatcher {
    /// Register the gate that human input trips. Must happen before the hooks start.
    pub fn register_gate(gate: &Gate) {
        let slot = Box::into_raw(Box::new(gate.clone()));
        GATE_SLOT.store(slot, Ordering::SeqCst);
    }

    /// Start the hook thread. Fails closed when a hook cannot be installed.
    pub fn start(gate: Gate) -> Result<Self> {
        Self::register_gate(&gate);
        Self::reset_flags();

        let thread_id = Arc::new(AtomicU32::new(0));
        let running = Arc::new(AtomicBool::new(true));
        let ready = Arc::new(AtomicBool::new(false));
        let failure: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));

        let (id_thread, running_thread, ready_thread, failure_thread) = (
            thread_id.clone(),
            running.clone(),
            ready.clone(),
            failure.clone(),
        );

        std::thread::Builder::new()
            .name("skydive-input-hooks".into())
            .spawn(move || {
                // Not a hook callback: runs on the hook thread and may block freely.
                let fail = |message: String| {
                    *failure_thread.lock().expect("failure mutex poisoned") = Some(message);
                    ready_thread.store(true, Ordering::SeqCst);
                };
                // SAFETY: process module handle; low-level hooks are thread-global by design.
                let module = match unsafe { GetModuleHandleW(None) } {
                    Ok(m) => m,
                    Err(e) => return fail(format!("module handle: {e}")),
                };
                // SAFETY: installing a low-level hook owned by this thread.
                let mouse: HHOOK =
                    match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0) } {
                        Ok(h) => h,
                        Err(e) => return fail(format!("mouse hook: {e}")),
                    };
                // SAFETY: as above.
                let keyboard = match unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0)
                } {
                    Ok(h) => h,
                    Err(e) => {
                        // SAFETY: unhooking the handle this thread just installed.
                        let _ = unsafe { UnhookWindowsHookEx(mouse) };
                        return fail(format!("keyboard hook: {e}"));
                    }
                };

                STARTED.store(true, Ordering::SeqCst);
                // SAFETY: reading the id of the calling thread.
                id_thread.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
                ready_thread.store(true, Ordering::SeqCst);

                let mut message = MSG::default();
                // SAFETY: `message` is a valid output buffer; the loop ends on WM_QUIT.
                while running_thread.load(Ordering::SeqCst) {
                    let got = unsafe { GetMessageW(&mut message, HWND::default(), 0, 0) };
                    if got.0 <= 0 || message.message == WM_QUIT {
                        break;
                    }
                }
                // SAFETY: unhooking both handles this thread installed.
                let _ = unsafe { UnhookWindowsHookEx(mouse) };
                let _ = unsafe { UnhookWindowsHookEx(keyboard) };
                STARTED.store(false, Ordering::SeqCst);
            })
            .map_err(|e| {
                SkydiveError::new(
                    ErrorCode::PathUnavailable,
                    format!("hook thread could not start: {e}"),
                )
            })?;

        while !ready.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        if let Some(message) = failure.lock().expect("failure mutex poisoned").take() {
            running.store(false, Ordering::SeqCst);
            return Err(SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                format!("low-level input hooks unavailable: {message}"),
            ));
        }

        Ok(Self {
            gate,
            thread_id,
            running,
            next_generation: AtomicU64::new(0),
        })
    }

    /// Ask the hook thread to stop and uninstall both hooks.
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        let id = self.thread_id.load(Ordering::SeqCst);
        if id != 0 {
            // SAFETY: posting a quit message to the hook thread this watcher owns.
            let _ = unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }

    /// Disarm any prior approval and arm a new consent window.
    ///
    /// Returns the generation the caller must present to `take_consent`. Any press
    /// recorded before this call is discarded, so a stale click can never approve.
    pub(crate) fn arm_consent(&self, bounds: CardBounds, deadline_mono_ms: u64) -> u64 {
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        // Discard anything a previous card may have left behind.
        PRESS_GEN.store(0, Ordering::SeqCst);
        RELEASE_GEN.store(0, Ordering::SeqCst);
        ARMED_LEFT.store(bounds.left, Ordering::SeqCst);
        ARMED_TOP.store(bounds.top, Ordering::SeqCst);
        ARMED_RIGHT.store(bounds.right, Ordering::SeqCst);
        ARMED_BOTTOM.store(bounds.bottom, Ordering::SeqCst);
        ARMED_DEADLINE_MS.store(deadline_mono_ms, Ordering::SeqCst);
        ARMED_GEN.store(generation, Ordering::SeqCst);
        generation
    }

    /// Disarm the consent window without consuming an approval.
    pub(crate) fn disarm_consent(&self) {
        ARMED_GEN.store(0, Ordering::SeqCst);
        PRESS_GEN.store(0, Ordering::SeqCst);
        RELEASE_GEN.store(0, Ordering::SeqCst);
    }

    /// Take an approval for exactly `generation`, clearing it.
    ///
    /// Returns `None` unless a physical press and a physical release both landed
    /// inside the armed card bounds, for this generation, before its deadline.
    pub(crate) fn take_consent(&self, generation: u64) -> Option<ConsentSignal> {
        let released = RELEASE_GEN.load(Ordering::SeqCst);
        if generation == 0 || released != generation {
            return None;
        }
        RELEASE_GEN.store(0, Ordering::SeqCst);
        PRESS_GEN.store(0, Ordering::SeqCst);
        if super::mono_ms() > ARMED_DEADLINE_MS.load(Ordering::SeqCst) {
            return None;
        }
        Some(ConsentSignal { generation })
    }

    /// Mark that the injector is holding a key, so a hook can release it.
    pub(crate) fn note_key_held(active: bool) {
        HELD_ACTIVE.store(active, Ordering::SeqCst);
    }

    /// True once both hooks are installed.
    pub fn is_running() -> bool {
        STARTED.load(Ordering::SeqCst)
    }

    /// Clear stale flags left by a previous session.
    pub fn reset_flags() {
        HUMAN_PENDING.store(false, Ordering::SeqCst);
        INJECTED_PENDING.store(false, Ordering::SeqCst);
        HELD_ACTIVE.store(false, Ordering::SeqCst);
        ARMED_GEN.store(0, Ordering::SeqCst);
        PRESS_GEN.store(0, Ordering::SeqCst);
        RELEASE_GEN.store(0, Ordering::SeqCst);
    }

    /// The gate this watcher trips on human input.
    pub fn gate(&self) -> &Gate {
        &self.gate
    }
}

impl Drop for InputWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

impl GlobalInputWatcher for InputWatcher {
    fn poll(&self) -> Result<Option<InputOrigin>> {
        // Human input wins over injected when both are pending: the fail-safe outcome.
        if HUMAN_PENDING.swap(false, Ordering::SeqCst) {
            INJECTED_PENDING.store(false, Ordering::SeqCst);
            return Ok(Some(InputOrigin::Human));
        }
        if INJECTED_PENDING.swap(false, Ordering::SeqCst) {
            return Ok(Some(InputOrigin::Injected));
        }
        Ok(None)
    }

    fn can_distinguish_injected(&self) -> bool {
        Self::is_running()
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION the mouse hook supplies a valid MSLLHOOKSTRUCT.
        let info = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };
        let injected =
            info.flags & MSLLHF_INJECTED != 0 || super::inject::is_injected_tag(info.dwExtraInfo);
        let message = wparam.0 as u32;
        record(
            injected,
            message == WM_LBUTTONDOWN_MSG,
            message == WM_LBUTTONUP_MSG,
            info.pt.x,
            info.pt.y,
        );
    }
    // SAFETY: chaining to the next hook in the chain.
    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION the keyboard hook supplies a valid KBDLLHOOKSTRUCT.
        let info = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let injected =
            info.flags.0 & LLKHF_INJECTED != 0 || super::inject::is_injected_tag(info.dwExtraInfo);
        record(injected, false, false, 0, 0);
    }
    // SAFETY: chaining to the next hook in the chain.
    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

/// Record an observed event. Lock-free by construction.
fn record(injected: bool, press: bool, release: bool, x: i32, y: i32) {
    if injected {
        INJECTED_PENDING.store(true, Ordering::SeqCst);
        return;
    }
    HUMAN_PENDING.store(true, Ordering::SeqCst);
    if HELD_ACTIVE.load(Ordering::Acquire) {
        super::inject::release_held_from_hook();
    }
    if press || release {
        let generation = ARMED_GEN.load(Ordering::SeqCst);
        if generation != 0 && super::mono_ms() <= ARMED_DEADLINE_MS.load(Ordering::SeqCst) {
            let inside = x >= ARMED_LEFT.load(Ordering::SeqCst)
                && x < ARMED_RIGHT.load(Ordering::SeqCst)
                && y >= ARMED_TOP.load(Ordering::SeqCst)
                && y < ARMED_BOTTOM.load(Ordering::SeqCst);
            if inside {
                if press {
                    PRESS_GEN.store(generation, Ordering::SeqCst);
                } else if release && PRESS_GEN.load(Ordering::SeqCst) == generation {
                    RELEASE_GEN.store(generation, Ordering::SeqCst);
                }
            } else {
                // A press outside the card cancels a half-finished approval.
                PRESS_GEN.store(0, Ordering::SeqCst);
            }
        }
    }
    let slot = GATE_SLOT.load(Ordering::Acquire);
    if !slot.is_null() {
        // SAFETY: the slot is a leaked Box<Gate> that is never freed. Core's internal
        // state lock is the only lock taken; the watcher holds no queue mutex.
        unsafe { (*slot).on_input(InputOrigin::Human) };
    }
}
