//! Low-level mouse and keyboard watcher.
//!
//! Hooks run on a dedicated thread with its own message loop. Human hardware input
//! pauses the security gate inside the hook callback itself, so no IPC call, MCP call
//! or queue is involved in a takeover.
//!
//! A consent receipt is minted only for a physical press *and* a physical release that
//! both landed in the Approve button of the armed card, for the live card generation
//! and before its deadline. Cancel and Stop are separate buttons, and a gesture that
//! ends anywhere else approves nothing. Any other event revokes a half-finished
//! gesture, so only a complete press-and-release in one button counts.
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

const WM_MOUSEMOVE_MSG: u32 = 0x0200;
const WM_LBUTTONDOWN_MSG: u32 = 0x0201;
const WM_LBUTTONUP_MSG: u32 = 0x0202;
const WM_KEYDOWN_MSG: u32 = 0x0100;
const WM_KEYUP_MSG: u32 = 0x0101;
const WM_SYSKEYDOWN_MSG: u32 = 0x0104;
const WM_SYSKEYUP_MSG: u32 = 0x0105;
const VK_ESCAPE: u32 = 0x1B;
const DOUBLE_ESCAPE_WINDOW_MS: u64 = 800;
const MSLLHF_INJECTED: u32 = 1;
const LLKHF_INJECTED: u32 = 16;

/// Card geometry. The overlay paints exactly these rectangles and the hooks hit-test
/// exactly these rectangles, so a human sees a button where the hook believes it is.
pub(crate) const CARD_MARGIN: i32 = 32;
pub(crate) const CARD_WIDTH: i32 = 600;
pub(crate) const CARD_HEIGHT: i32 = 240;
const BUTTON_SIDE: i32 = 16;
const BUTTON_GAP: i32 = 12;
const BUTTON_HEIGHT: i32 = 40;

/// Replaceable gate slot: a leaked `Box<Gate>` that is never freed, so a hook
/// callback that reads it can never observe freed memory.
static GATE_SLOT: AtomicPtr<Gate> = AtomicPtr::new(std::ptr::null_mut());
static STARTED: AtomicBool = AtomicBool::new(false);
static HUMAN_PENDING: AtomicBool = AtomicBool::new(false);
static INJECTED_PENDING: AtomicBool = AtomicBool::new(false);
/// Set by the injector while a key is held, so a hook can release it synchronously.
static HELD_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Rectangle of the self-drawn local Stop panel, armed by the overlay when the tray
/// icon is clicked. Only a physical press *and* release inside it terminates the
/// session, and only while it has not expired.
static TRAY_PANEL_LEFT: AtomicI32 = AtomicI32::new(0);
static TRAY_PANEL_TOP: AtomicI32 = AtomicI32::new(0);
static TRAY_PANEL_RIGHT: AtomicI32 = AtomicI32::new(0);
static TRAY_PANEL_BOTTOM: AtomicI32 = AtomicI32::new(0);
/// The low-level hook's verdict on one left-button event, shared with the island.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LeftEvent {
    pub(crate) injected: bool,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) at_mono_ms: u64,
}

static LAST_LEFT: AtomicPtr<LeftEvent> = AtomicPtr::new(std::ptr::null_mut());

/// Record the hook's verdict on the left-button event it just saw.
///
/// The island window cannot see this flag: for an untagged injected event
/// `GetMessageExtraInfo` reports zero, so the island reads the hook's own verdict
/// instead. One event is therefore classified the same way by both paths.
pub(crate) fn note_left_event(injected: bool, x: i32, y: i32, now_mono_ms: u64) {
    let event = Box::into_raw(Box::new(LeftEvent {
        injected,
        x,
        y,
        at_mono_ms: now_mono_ms,
    }));
    let previous = LAST_LEFT.swap(event, Ordering::AcqRel);
    if !previous.is_null() {
        // SAFETY: the slot only ever holds a pointer produced by Box::into_raw here.
        drop(unsafe { Box::from_raw(previous) });
    }
}

/// The hook's verdict on the most recent left-button event, if there was one.
pub(crate) fn last_left_event() -> Option<LeftEvent> {
    let event = LAST_LEFT.load(Ordering::Acquire);
    if event.is_null() {
        return None;
    }
    // SAFETY: the pointer is either null or a live Box produced by note_left_event.
    Some(unsafe { *event })
}

/// Monotonic deadline of the armed panel; 0 means "no panel armed".
static TRAY_PANEL_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
/// Whether a physical press already landed inside the armed panel.
static TRAY_PANEL_PRESS: AtomicBool = AtomicBool::new(false);
/// How long an armed panel stays valid. A stale panel never stops.
const TRAY_PANEL_TTL_MS: u64 = 30_000;

/// Consent arming state. Written only by the adapter on the owner thread; read by the
/// mouse hook. `ARMED_GEN` is 0 when no card is live.
static ARMED_GEN: AtomicU64 = AtomicU64::new(0);
static ARMED_LEFT: AtomicI32 = AtomicI32::new(0);
static ARMED_TOP: AtomicI32 = AtomicI32::new(0);
static ARMED_RIGHT: AtomicI32 = AtomicI32::new(0);
static ARMED_BOTTOM: AtomicI32 = AtomicI32::new(0);
static ARMED_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
/// Progress of the current gesture, written by the hook thread only.
static PRESS_GEN: AtomicU64 = AtomicU64::new(0);
static PRESS_ZONE: AtomicU32 = AtomicU32::new(0);
static RELEASE_GEN: AtomicU64 = AtomicU64::new(0);
/// Gate epoch observed by the hook at the instant the physical Approve release
/// landed. Approval is refused if the epoch moved since, so a human pause that
/// arrives after the click is never overwritten by the approval.
static APPROVE_EPOCH: AtomicU64 = AtomicU64::new(u64::MAX);
static CANCEL_GEN: AtomicU64 = AtomicU64::new(0);
/// Physical Escape progress. A key-up must separate two presses, so autorepeat never
/// looks like a second press.
static ESCAPE_HELD: AtomicBool = AtomicBool::new(false);
static LAST_ESCAPE_DOWN_MS: AtomicU64 = AtomicU64::new(0);

/// Physical consent signal minted from a press-and-release inside the armed card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsentSignal {
    generation: u64,
    epoch: u64,
}

impl ConsentSignal {
    /// The card generation this approval belongs to.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The gate epoch the hook saw when the physical release landed.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Test-only constructor. It exists so the receipt test can prove that a receipt
    /// is built from a watcher signal and from nothing else; no runtime path calls it.
    #[cfg(test)]
    pub(crate) fn from_generation_for_test(generation: u64) -> Self {
        Self {
            generation,
            epoch: 0,
        }
    }
}

/// Rectangular card bounds in physical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl CardBounds {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Where the armed card is painted.
pub(crate) fn card_bounds() -> CardBounds {
    CardBounds {
        left: CARD_MARGIN,
        top: CARD_MARGIN,
        right: CARD_MARGIN + CARD_WIDTH,
        bottom: CARD_MARGIN + CARD_HEIGHT,
    }
}

/// The three card buttons as screen rectangles: `[approve, cancel, stop]`.
///
/// They are disjoint by construction, so a press in one and a release in another can
/// never be read as the same gesture.
pub(crate) fn button_rects(bounds: CardBounds) -> [CardBounds; 3] {
    let top = bounds.bottom - BUTTON_SIDE - BUTTON_HEIGHT;
    let bottom = top + BUTTON_HEIGHT;
    let inner = (bounds.right - bounds.left) - 2 * BUTTON_SIDE;
    let width = ((inner - 2 * BUTTON_GAP) / 3).max(1);
    let mut left = bounds.left + BUTTON_SIDE;
    let mut rects = [bounds; 3];
    for rect in rects.iter_mut() {
        *rect = CardBounds {
            left,
            top,
            right: left + width,
            bottom,
        };
        left += width + BUTTON_GAP;
    }
    // Keep the last button inside the card even when the division leaves a remainder.
    rects[2].right = rects[2].right.min(bounds.right - BUTTON_SIDE);
    rects
}

/// The three buttons a physical gesture can land in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Zone {
    /// Anywhere on the card that is not a button, or off the card entirely.
    #[default]
    Outside,
    Approve,
    Cancel,
    Stop,
}

impl Zone {
    fn as_u32(self) -> u32 {
        match self {
            Zone::Outside => 0,
            Zone::Approve => 1,
            Zone::Cancel => 2,
            Zone::Stop => 3,
        }
    }

    fn from_u32(value: u32) -> Zone {
        match value {
            1 => Zone::Approve,
            2 => Zone::Cancel,
            3 => Zone::Stop,
            _ => Zone::Outside,
        }
    }
}

/// Which button a physical point belongs to.
pub(crate) fn zone_at(bounds: CardBounds, x: i32, y: i32) -> Zone {
    let [approve, cancel, stop] = button_rects(bounds);
    for (zone, rect) in [
        (Zone::Approve, approve),
        (Zone::Cancel, cancel),
        (Zone::Stop, stop),
    ] {
        if rect.contains(x, y) {
            return zone;
        }
    }
    Zone::Outside
}

/// The live card as the hook sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Arming {
    pub(crate) generation: u64,
    pub(crate) bounds: CardBounds,
    pub(crate) deadline_mono_ms: u64,
}

/// One observed input event, already reduced to what a gesture cares about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GestureEvent {
    Press {
        x: i32,
        y: i32,
    },
    Release {
        x: i32,
        y: i32,
    },
    Move {
        x: i32,
        y: i32,
    },
    /// Any key, any other mouse button, anything that is not a left-button gesture.
    Other,
}

/// What an event did to the gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GestureOutcome {
    /// Nothing changed.
    Ignored,
    /// A half-finished gesture was thrown away; nothing can be approved from it.
    Revoked,
    Approve(u64),
    Cancel(u64),
    Stop(u64),
}

/// Progress of one physical gesture. Plain data, so it can be unit-tested without
/// touching the process-global hook state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GestureState {
    press_generation: u64,
    press_zone: Zone,
}

impl GestureState {
    fn pending(&self) -> bool {
        self.press_generation != 0
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Apply one event to the gesture.
///
/// Pure and total: no clock, no globals, no hooks. The hook thread and the unit tests
/// share exactly this function, so what the tests prove is what the hook does.
pub(crate) fn observe(
    state: &mut GestureState,
    arming: &Arming,
    injected: bool,
    event: GestureEvent,
    now_mono_ms: u64,
) -> GestureOutcome {
    let was_pending = state.pending();

    // An injected event can never approve, cancel or stop. It still revokes a
    // half-finished human gesture: the only safe direction is "deny".
    if injected {
        state.clear();
        return if was_pending {
            GestureOutcome::Revoked
        } else {
            GestureOutcome::Ignored
        };
    }

    // No live card, or the card already expired: nothing can be approved.
    if arming.generation == 0 || now_mono_ms > arming.deadline_mono_ms {
        state.clear();
        return if was_pending {
            GestureOutcome::Revoked
        } else {
            GestureOutcome::Ignored
        };
    }

    match event {
        GestureEvent::Press { x, y } => {
            let zone = zone_at(arming.bounds, x, y);
            // A new press replaces whatever was half-finished before it.
            state.clear();
            if zone == Zone::Outside {
                return if was_pending {
                    GestureOutcome::Revoked
                } else {
                    GestureOutcome::Ignored
                };
            }
            state.press_generation = arming.generation;
            state.press_zone = zone;
            GestureOutcome::Ignored
        }
        GestureEvent::Release { x, y } => {
            let pressed_generation = state.press_generation;
            let pressed_zone = state.press_zone;
            state.clear();
            if pressed_generation != arming.generation {
                // The press belongs to an earlier card: a stale gesture approves nothing.
                return GestureOutcome::Revoked;
            }
            let zone = zone_at(arming.bounds, x, y);
            if zone == Zone::Outside || zone != pressed_zone {
                // Pressed one button, released anywhere else: denied.
                return GestureOutcome::Revoked;
            }
            match zone {
                Zone::Approve => GestureOutcome::Approve(arming.generation),
                Zone::Cancel => GestureOutcome::Cancel(arming.generation),
                Zone::Stop => GestureOutcome::Stop(arming.generation),
                Zone::Outside => GestureOutcome::Revoked,
            }
        }
        GestureEvent::Move { x, y } => {
            if was_pending && !arming.bounds.contains(x, y) {
                state.clear();
                GestureOutcome::Revoked
            } else {
                GestureOutcome::Ignored
            }
        }
        GestureEvent::Other => {
            state.clear();
            if was_pending {
                GestureOutcome::Revoked
            } else {
                GestureOutcome::Ignored
            }
        }
    }
}

/// Physical Escape progress: two presses inside the window, with a key-up between them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EscapeTracker {
    held: bool,
    last_down_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EscapeOutcome {
    Ignored,
    /// First press of a possible pair.
    Armed,
    DoubleEscape,
}

impl EscapeTracker {
    /// A key-down. Autorepeat (no key-up since the previous press) is ignored.
    pub(crate) fn key_down(&mut self, now_mono_ms: u64) -> EscapeOutcome {
        if self.held {
            return EscapeOutcome::Ignored;
        }
        self.held = true;
        let previous = self.last_down_ms;
        self.last_down_ms = now_mono_ms;
        if previous != 0 && now_mono_ms.saturating_sub(previous) <= DOUBLE_ESCAPE_WINDOW_MS {
            self.last_down_ms = 0;
            return EscapeOutcome::DoubleEscape;
        }
        EscapeOutcome::Armed
    }

    pub(crate) fn key_up(&mut self) {
        self.held = false;
    }
}

/// Low-level watcher. The hooks are asynchronous; `poll` drains pending origins.
pub struct InputWatcher {
    gate: Gate,
    thread_id: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    #[allow(dead_code)]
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
    #[allow(dead_code)]
    pub(crate) fn arm_consent(&self, bounds: CardBounds, deadline_mono_ms: u64) -> u64 {
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        // Discard anything a previous card may have left behind.
        PRESS_GEN.store(0, Ordering::SeqCst);
        PRESS_ZONE.store(0, Ordering::SeqCst);
        RELEASE_GEN.store(0, Ordering::SeqCst);
        CANCEL_GEN.store(0, Ordering::SeqCst);
        ARMED_LEFT.store(bounds.left, Ordering::SeqCst);
        ARMED_TOP.store(bounds.top, Ordering::SeqCst);
        ARMED_RIGHT.store(bounds.right, Ordering::SeqCst);
        ARMED_BOTTOM.store(bounds.bottom, Ordering::SeqCst);
        ARMED_DEADLINE_MS.store(deadline_mono_ms, Ordering::SeqCst);
        ARMED_GEN.store(generation, Ordering::SeqCst);
        generation
    }

    /// Disarm the consent window without consuming an approval.
    #[allow(dead_code)]
    pub(crate) fn disarm_consent(&self) {
        ARMED_GEN.store(0, Ordering::SeqCst);
        PRESS_GEN.store(0, Ordering::SeqCst);
        PRESS_ZONE.store(0, Ordering::SeqCst);
        RELEASE_GEN.store(0, Ordering::SeqCst);
        CANCEL_GEN.store(0, Ordering::SeqCst);
    }

    /// True when the live card recorded a physical Cancel for exactly `generation`.
    #[allow(dead_code)]
    pub(crate) fn take_cancelled(&self, generation: u64) -> bool {
        if generation != 0 && CANCEL_GEN.load(Ordering::SeqCst) == generation {
            CANCEL_GEN.store(0, Ordering::SeqCst);
            PRESS_GEN.store(0, Ordering::SeqCst);
            PRESS_ZONE.store(0, Ordering::SeqCst);
            RELEASE_GEN.store(0, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Take an approval for exactly `generation`, clearing it.
    ///
    /// Returns `None` unless a physical press and a physical release both landed in
    /// the Approve button, for this generation, before its deadline.
    #[allow(dead_code)]
    pub(crate) fn take_consent(&self, generation: u64) -> Option<ConsentSignal> {
        if generation == 0 || CANCEL_GEN.load(Ordering::SeqCst) == generation {
            return None;
        }
        let released = RELEASE_GEN.load(Ordering::SeqCst);
        if released != generation {
            return None;
        }
        RELEASE_GEN.store(0, Ordering::SeqCst);
        PRESS_GEN.store(0, Ordering::SeqCst);
        PRESS_ZONE.store(0, Ordering::SeqCst);
        if super::mono_ms() > ARMED_DEADLINE_MS.load(Ordering::SeqCst) {
            return None;
        }
        Some(ConsentSignal {
            generation,
            epoch: APPROVE_EPOCH.load(Ordering::SeqCst),
        })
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
        ESCAPE_HELD.store(false, Ordering::SeqCst);
        LAST_ESCAPE_DOWN_MS.store(0, Ordering::SeqCst);
        ARMED_GEN.store(0, Ordering::SeqCst);
        PRESS_GEN.store(0, Ordering::SeqCst);
        PRESS_ZONE.store(0, Ordering::SeqCst);
        RELEASE_GEN.store(0, Ordering::SeqCst);
        CANCEL_GEN.store(0, Ordering::SeqCst);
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

/// Arm the self-drawn tray Stop panel. Only a complete physical gesture inside its
/// visible rectangle can terminate the session; injected events and stale panels fail closed.
pub(crate) fn arm_tray_menu(bounds: CardBounds) {
    TRAY_PANEL_LEFT.store(bounds.left, Ordering::SeqCst);
    TRAY_PANEL_TOP.store(bounds.top, Ordering::SeqCst);
    TRAY_PANEL_RIGHT.store(bounds.right, Ordering::SeqCst);
    TRAY_PANEL_BOTTOM.store(bounds.bottom, Ordering::SeqCst);
    TRAY_PANEL_PRESS.store(false, Ordering::SeqCst);
    TRAY_PANEL_DEADLINE_MS.store(
        super::mono_ms().saturating_add(TRAY_PANEL_TTL_MS),
        Ordering::SeqCst,
    );
}

/// Disarm the panel and revoke a partial gesture.
pub(crate) fn disarm_tray_menu() {
    TRAY_PANEL_DEADLINE_MS.store(0, Ordering::SeqCst);
    TRAY_PANEL_PRESS.store(false, Ordering::SeqCst);
}

/// Pure local gesture transition shared by the low-level hook and unit tests.
fn observe_tray_panel_gesture(
    pressed: &mut bool,
    injected: bool,
    is_press: bool,
    is_release: bool,
    inside: bool,
    active: bool,
) -> bool {
    if injected || !active {
        *pressed = false;
        return false;
    }
    if is_press {
        *pressed = inside;
        return false;
    }
    if is_release {
        let stop = *pressed && inside;
        *pressed = false;
        return stop;
    }
    false
}

/// Observe tray panel input on the hook thread. Returns the terminal reason only
/// after a physical press and release both land inside the live panel rectangle.
fn observe_tray_menu(injected: bool, is_press: bool, is_release: bool, x: i32, y: i32) -> bool {
    let deadline = TRAY_PANEL_DEADLINE_MS.load(Ordering::SeqCst);
    let active = deadline != 0 && super::mono_ms() <= deadline;
    let inside = x >= TRAY_PANEL_LEFT.load(Ordering::SeqCst)
        && x < TRAY_PANEL_RIGHT.load(Ordering::SeqCst)
        && y >= TRAY_PANEL_TOP.load(Ordering::SeqCst)
        && y < TRAY_PANEL_BOTTOM.load(Ordering::SeqCst);
    let mut pressed = TRAY_PANEL_PRESS.load(Ordering::SeqCst);
    let stop =
        observe_tray_panel_gesture(&mut pressed, injected, is_press, is_release, inside, active);
    TRAY_PANEL_PRESS.store(pressed, Ordering::SeqCst);
    stop
}

/// Terminate a specific gate. Kept separate so the effect is testable without hooks.
#[cfg(test)]
pub(crate) fn terminate_with(gate: &Gate, reason: &str) {
    gate.terminate_at(reason, super::mono_ms());
}

fn load_arming() -> Arming {
    Arming {
        generation: ARMED_GEN.load(Ordering::SeqCst),
        bounds: CardBounds {
            left: ARMED_LEFT.load(Ordering::SeqCst),
            top: ARMED_TOP.load(Ordering::SeqCst),
            right: ARMED_RIGHT.load(Ordering::SeqCst),
            bottom: ARMED_BOTTOM.load(Ordering::SeqCst),
        },
        deadline_mono_ms: ARMED_DEADLINE_MS.load(Ordering::SeqCst),
    }
}

fn load_gesture() -> GestureState {
    GestureState {
        press_generation: PRESS_GEN.load(Ordering::SeqCst),
        press_zone: Zone::from_u32(PRESS_ZONE.load(Ordering::SeqCst)),
    }
}

fn store_gesture(state: GestureState) {
    PRESS_GEN.store(state.press_generation, Ordering::SeqCst);
    PRESS_ZONE.store(state.press_zone.as_u32(), Ordering::SeqCst);
}

fn load_escape() -> EscapeTracker {
    EscapeTracker {
        held: ESCAPE_HELD.load(Ordering::SeqCst),
        last_down_ms: LAST_ESCAPE_DOWN_MS.load(Ordering::SeqCst),
    }
}

fn store_escape(tracker: EscapeTracker) {
    ESCAPE_HELD.store(tracker.held, Ordering::SeqCst);
    LAST_ESCAPE_DOWN_MS.store(tracker.last_down_ms, Ordering::SeqCst);
}

/// One effect of an observed event, in the order it must be applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Pause driving, inside this same callback.
    Pause,
    /// Make the session terminal, inside this same callback.
    Terminate(&'static str),
    /// Release whatever the injector still holds.
    ReleaseHeld,
}

/// The ordered effects of one event.
///
/// The gate is always made safe before any key is released, so nothing can still be
/// injected while the release is being written. An injected event has no effect at
/// all: it neither pauses, nor terminates, nor releases.
pub(crate) fn plan(
    injected: bool,
    terminal: Option<&'static str>,
    outcome: GestureOutcome,
) -> Vec<Step> {
    if injected {
        return Vec::new();
    }
    let mut steps = vec![Step::Pause];
    let reason = terminal.or(match outcome {
        GestureOutcome::Stop(_) => Some("card_stop"),
        _ => None,
    });
    if let Some(reason) = reason {
        steps.push(Step::Terminate(reason));
    }
    steps.push(Step::ReleaseHeld);
    steps
}

/// Apply pause/termination steps against the supplied gate. Shared by the hook path and
/// deterministic unit tests; returns whether the held-input release step was reached.
fn apply_gate_steps(gate: Option<&Gate>, steps: &[Step], now_mono_ms: u64) -> bool {
    let mut release_held = false;
    for step in steps {
        match step {
            Step::Pause => {
                if let Some(gate) = gate {
                    gate.on_input_at(InputOrigin::Human, "human_input", now_mono_ms);
                }
            }
            Step::Terminate(reason) => {
                if let Some(gate) = gate {
                    gate.terminate_at(reason, now_mono_ms);
                }
            }
            Step::ReleaseHeld => release_held = true,
        }
    }
    release_held
}
/// Handle one observed event. Lock-free by construction.
///
/// The effects run in the order plan returns: pause, then terminate, then release.
fn handle(injected: bool, event: GestureEvent, terminal: Option<&'static str>) {
    let now = super::mono_ms();
    let arming = load_arming();
    let mut gesture = load_gesture();
    let outcome = observe(&mut gesture, &arming, injected, event, now);
    store_gesture(gesture);

    if injected {
        INJECTED_PENDING.store(true, Ordering::SeqCst);
        // Fail closed only: an injected event can revoke a half-finished human
        // gesture, but it never pauses, terminates or releases anything.
        return;
    }

    HUMAN_PENDING.store(true, Ordering::SeqCst);

    let slot = GATE_SLOT.load(Ordering::Acquire);
    // SAFETY: a non-null gate slot is a leaked Box<Gate> and is never freed.
    let gate = (!slot.is_null()).then(|| unsafe { &*slot });
    let steps = plan(injected, terminal, outcome);
    let should_release = apply_gate_steps(gate, &steps, now);
    if should_release && HELD_ACTIVE.load(Ordering::Acquire) {
        super::inject::release_held_from_hook();
    }

    match outcome {
        GestureOutcome::Approve(generation) => {
            // Record the epoch the hook sees *after* this gesture paused the gate.
            let slot = GATE_SLOT.load(Ordering::Acquire);
            let epoch = if slot.is_null() {
                0
            } else {
                // SAFETY: the slot is a leaked Box<Gate> that is never freed.
                unsafe { (*slot).epoch() }
            };
            APPROVE_EPOCH.store(epoch, Ordering::SeqCst);
            RELEASE_GEN.store(generation, Ordering::SeqCst);
        }
        GestureOutcome::Cancel(generation) => CANCEL_GEN.store(generation, Ordering::SeqCst),
        _ => {}
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION the mouse hook supplies a valid MSLLHOOKSTRUCT.
        let info = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };
        let injected =
            info.flags & MSLLHF_INJECTED != 0 || super::inject::is_injected_tag(info.dwExtraInfo);
        let event = match wparam.0 as u32 {
            WM_LBUTTONDOWN_MSG => GestureEvent::Press {
                x: info.pt.x,
                y: info.pt.y,
            },
            WM_LBUTTONUP_MSG => GestureEvent::Release {
                x: info.pt.x,
                y: info.pt.y,
            },
            WM_MOUSEMOVE_MSG => GestureEvent::Move {
                x: info.pt.x,
                y: info.pt.y,
            },
            // Any other button is not a consent gesture and revokes a half-finished one.
            _ => GestureEvent::Other,
        };
        let stop = observe_tray_menu(
            injected,
            wparam.0 as u32 == WM_LBUTTONDOWN_MSG,
            wparam.0 as u32 == WM_LBUTTONUP_MSG,
            info.pt.x,
            info.pt.y,
        );
        if matches!(
            event,
            GestureEvent::Press { .. } | GestureEvent::Release { .. }
        ) {
            note_left_event(injected, info.pt.x, info.pt.y, super::mono_ms());
        }
        handle(injected, event, stop.then_some("tray_stop"));
    }
    // SAFETY: chaining to the next hook in the chain.
    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

fn escape_stop_reason(
    tracker: &mut EscapeTracker,
    injected: bool,
    down: bool,
    up: bool,
    now: u64,
) -> Option<&'static str> {
    if injected {
        return None;
    }
    let outcome = if up {
        tracker.key_up();
        EscapeOutcome::Ignored
    } else if down {
        tracker.key_down(now)
    } else {
        EscapeOutcome::Ignored
    };
    (outcome == EscapeOutcome::DoubleEscape).then_some("double_escape")
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION the keyboard hook supplies a valid KBDLLHOOKSTRUCT.
        let info = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let injected =
            info.flags.0 & LLKHF_INJECTED != 0 || super::inject::is_injected_tag(info.dwExtraInfo);
        let message = wparam.0 as u32;
        let down = message == WM_KEYDOWN_MSG || message == WM_SYSKEYDOWN_MSG;
        let up = message == WM_KEYUP_MSG || message == WM_SYSKEYUP_MSG;

        // A physical double-Escape is a terminal, local-only stop. It is decided
        // before the event is handled so the gate is already terminal when held
        // keys are released.
        let mut terminal: Option<&'static str> = None;
        if info.vkCode == VK_ESCAPE {
            let mut tracker = load_escape();
            terminal = escape_stop_reason(&mut tracker, injected, down, up, super::mono_ms());
            store_escape(tracker);
        }

        // Every key event revokes a half-finished consent gesture.
        handle(injected, GestureEvent::Other, terminal);
    }
    // SAFETY: chaining to the next hook in the chain.
    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arming(generation: u64, deadline_mono_ms: u64) -> Arming {
        Arming {
            generation,
            bounds: card_bounds(),
            deadline_mono_ms,
        }
    }

    fn centre(rect: CardBounds) -> (i32, i32) {
        ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
    }

    #[test]
    fn the_three_buttons_are_disjoint_and_inside_the_card() {
        let bounds = card_bounds();
        let [approve, cancel, stop] = button_rects(bounds);
        for rect in [approve, cancel, stop] {
            assert!(rect.left >= bounds.left && rect.right <= bounds.right);
            assert!(rect.top >= bounds.top && rect.bottom <= bounds.bottom);
            assert!(rect.left < rect.right && rect.top < rect.bottom);
        }
        assert!(
            approve.right < cancel.left,
            "approve and cancel must not touch"
        );
        assert!(cancel.right < stop.left, "cancel and stop must not touch");
        assert_eq!(
            zone_at(bounds, centre(approve).0, centre(approve).1),
            Zone::Approve
        );
        assert_eq!(
            zone_at(bounds, centre(cancel).0, centre(cancel).1),
            Zone::Cancel
        );
        assert_eq!(zone_at(bounds, centre(stop).0, centre(stop).1), Zone::Stop);
        // The text area above the buttons is not a button.
        assert_eq!(
            zone_at(bounds, bounds.left + 20, bounds.top + 20),
            Zone::Outside
        );
    }

    #[test]
    fn press_and_release_inside_approve_approves_the_live_generation() {
        let arming = arming(7, 10_000);
        let [approve, ..] = button_rects(arming.bounds);
        let (x, y) = centre(approve);
        let mut state = GestureState::default();
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Press { x, y },
                1_000
            ),
            GestureOutcome::Ignored
        );
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Release { x, y },
                1_100
            ),
            GestureOutcome::Approve(7)
        );
    }

    #[test]
    fn injected_events_neither_approve_nor_cancel() {
        let arming = arming(3, 10_000);
        let [approve, cancel, stop] = button_rects(arming.bounds);
        for rect in [approve, cancel, stop] {
            let (x, y) = centre(rect);
            let mut state = GestureState::default();
            assert_eq!(
                observe(&mut state, &arming, true, GestureEvent::Press { x, y }, 10),
                GestureOutcome::Ignored
            );
            assert_eq!(
                observe(
                    &mut state,
                    &arming,
                    true,
                    GestureEvent::Release { x, y },
                    20
                ),
                GestureOutcome::Ignored
            );
        }
    }

    #[test]
    fn injected_press_after_a_human_press_revokes_and_never_approves() {
        let arming = arming(3, 10_000);
        let [approve, ..] = button_rects(arming.bounds);
        let (x, y) = centre(approve);
        let mut state = GestureState::default();
        observe(&mut state, &arming, false, GestureEvent::Press { x, y }, 10);
        assert_eq!(
            observe(&mut state, &arming, true, GestureEvent::Other, 20),
            GestureOutcome::Revoked
        );
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Release { x, y },
                30
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn press_in_approve_and_release_in_cancel_is_denied() {
        let arming = arming(4, 10_000);
        let [approve, cancel, ..] = button_rects(arming.bounds);
        let (ax, ay) = centre(approve);
        let (cx, cy) = centre(cancel);
        let mut state = GestureState::default();
        observe(
            &mut state,
            &arming,
            false,
            GestureEvent::Press { x: ax, y: ay },
            10,
        );
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Release { x: cx, y: cy },
                20
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn press_in_approve_and_release_outside_the_card_is_denied() {
        let arming = arming(4, 10_000);
        let [approve, ..] = button_rects(arming.bounds);
        let (ax, ay) = centre(approve);
        let mut state = GestureState::default();
        observe(
            &mut state,
            &arming,
            false,
            GestureEvent::Press { x: ax, y: ay },
            10,
        );
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Release { x: 0, y: 0 },
                20
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn a_release_without_a_press_never_approves() {
        let arming = arming(5, 10_000);
        let [approve, ..] = button_rects(arming.bounds);
        let (x, y) = centre(approve);
        let mut state = GestureState::default();
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Release { x, y },
                10
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn a_stale_generation_gesture_is_denied() {
        let old = arming(1, 10_000);
        let fresh = arming(2, 10_000);
        let [approve, ..] = button_rects(fresh.bounds);
        let (x, y) = centre(approve);
        let mut state = GestureState::default();
        observe(&mut state, &old, false, GestureEvent::Press { x, y }, 10);
        assert_eq!(
            observe(
                &mut state,
                &fresh,
                false,
                GestureEvent::Release { x, y },
                20
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn an_expired_card_denies_a_complete_gesture() {
        let arming = arming(6, 1_000);
        let [approve, ..] = button_rects(arming.bounds);
        let (x, y) = centre(approve);
        let mut state = GestureState::default();
        observe(
            &mut state,
            &arming,
            false,
            GestureEvent::Press { x, y },
            900,
        );
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Release { x, y },
                1_001
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn any_outside_event_revokes_a_half_finished_gesture() {
        let arming = arming(8, 10_000);
        let [approve, ..] = button_rects(arming.bounds);
        let (x, y) = centre(approve);

        // A key press.
        let mut state = GestureState::default();
        observe(&mut state, &arming, false, GestureEvent::Press { x, y }, 10);
        assert_eq!(
            observe(&mut state, &arming, false, GestureEvent::Other, 20),
            GestureOutcome::Revoked
        );

        // A press somewhere that is not a button.
        let mut state = GestureState::default();
        observe(&mut state, &arming, false, GestureEvent::Press { x, y }, 10);
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Press { x: 0, y: 0 },
                20
            ),
            GestureOutcome::Revoked
        );

        // Dragging the pointer off the card.
        let mut state = GestureState::default();
        observe(&mut state, &arming, false, GestureEvent::Press { x, y }, 10);
        assert_eq!(
            observe(
                &mut state,
                &arming,
                false,
                GestureEvent::Move { x: 0, y: 0 },
                20
            ),
            GestureOutcome::Revoked
        );
    }

    #[test]
    fn an_unarmed_card_never_approves() {
        let arming = arming(0, 10_000);
        let [approve, ..] = button_rects(card_bounds());
        let (x, y) = centre(approve);
        let mut state = GestureState::default();
        // With no live card nothing is even recorded as pending, so a complete
        // press-and-release on the Approve rectangle can only be ignored.
        let pressed = observe(&mut state, &arming, false, GestureEvent::Press { x, y }, 10);
        let released = observe(
            &mut state,
            &arming,
            false,
            GestureEvent::Release { x, y },
            20,
        );
        for outcome in [pressed, released] {
            assert!(
                !matches!(
                    outcome,
                    GestureOutcome::Approve(_)
                        | GestureOutcome::Cancel(_)
                        | GestureOutcome::Stop(_)
                ),
                "an unarmed card must never produce a decision, got {outcome:?}"
            );
        }
    }

    #[test]
    fn tray_stop_requires_physical_press_and_release_inside_live_panel() {
        let mut pressed = false;
        assert!(!observe_tray_panel_gesture(
            &mut pressed,
            true,
            true,
            false,
            true,
            true
        ));
        assert!(!pressed, "injected presses must not arm a stop gesture");
        assert!(!observe_tray_panel_gesture(
            &mut pressed,
            false,
            false,
            true,
            true,
            true
        ));
        assert!(!observe_tray_panel_gesture(
            &mut pressed,
            false,
            true,
            false,
            true,
            true
        ));
        assert!(pressed);
        assert!(!observe_tray_panel_gesture(
            &mut pressed,
            false,
            false,
            true,
            false,
            true
        ));
        assert!(!pressed, "release outside must revoke the gesture");
        assert!(
            !observe_tray_panel_gesture(&mut pressed, false, false, true, true, true),
            "a release without a physical in-panel press must not stop"
        );
        assert!(!observe_tray_panel_gesture(
            &mut pressed,
            false,
            true,
            false,
            true,
            false
        ));
        assert!(
            !observe_tray_panel_gesture(&mut pressed, false, false, true, true, false),
            "an expired panel must not stop"
        );
        assert!(!pressed);
    }

    #[test]
    fn autorepeat_is_not_a_second_escape_press() {
        let mut tracker = EscapeTracker::default();
        assert_eq!(tracker.key_down(1_000), EscapeOutcome::Armed);
        // Autorepeat: repeated key-downs with no key-up in between.
        for now in [1_030, 1_060, 1_090] {
            assert_eq!(tracker.key_down(now), EscapeOutcome::Ignored);
        }
    }

    #[test]
    fn two_separate_escape_presses_inside_the_window_stop() {
        let mut tracker = EscapeTracker::default();
        assert_eq!(tracker.key_down(1_000), EscapeOutcome::Armed);
        tracker.key_up();
        assert_eq!(tracker.key_down(1_200), EscapeOutcome::DoubleEscape);
    }

    #[test]
    fn two_escape_presses_outside_the_window_do_not_stop() {
        let mut tracker = EscapeTracker::default();
        assert_eq!(tracker.key_down(1_000), EscapeOutcome::Armed);
        tracker.key_up();
        assert_eq!(
            tracker.key_down(1_000 + DOUBLE_ESCAPE_WINDOW_MS + 1),
            EscapeOutcome::Armed
        );
    }

    #[test]
    fn a_stop_gesture_terminates_the_gate_at_once() {
        let gate = Gate::new();
        let arming = arming(9, 10_000);
        let [.., stop] = button_rects(arming.bounds);
        let (x, y) = centre(stop);
        let mut state = GestureState::default();
        observe(&mut state, &arming, false, GestureEvent::Press { x, y }, 10);
        let outcome = observe(
            &mut state,
            &arming,
            false,
            GestureEvent::Release { x, y },
            20,
        );
        assert_eq!(outcome, GestureOutcome::Stop(9));

        terminate_with(&gate, "card_stop");
        assert_eq!(gate.status().state, "TERMINATED");
        assert!(gate.taken_over());
        assert!(!gate.drive_enabled());
        // A terminated session can never be approved afterwards.
        assert_eq!(
            gate.approve_drive_from_overlay(InputOrigin::Human, true)
                .unwrap_err()
                .code,
            ErrorCode::ConfirmDenied
        );
    }

    #[test]
    fn the_gate_is_made_safe_before_any_key_is_released() {
        for (terminal, outcome) in [
            (None, GestureOutcome::Ignored),
            (Some("double_escape"), GestureOutcome::Ignored),
            (None, GestureOutcome::Stop(9)),
        ] {
            let steps = plan(false, terminal, outcome);
            let pause = steps.iter().position(|s| *s == Step::Pause);
            let release = steps.iter().position(|s| *s == Step::ReleaseHeld);
            assert_eq!(pause, Some(0), "the gate must pause first");
            assert!(
                release.is_some(),
                "the same event must still release held keys"
            );
            assert!(pause < release, "no release may run before the pause");
            if let Some(reason) = terminal {
                let terminate = steps.iter().position(|s| *s == Step::Terminate(reason));
                assert!(terminate.is_some(), "a terminal stop must be applied");
                assert!(
                    terminate < release,
                    "a terminal stop must land before the release"
                );
            }
        }
    }

    #[test]
    fn a_double_escape_terminates_and_still_releases_in_the_same_event() {
        assert_eq!(
            plan(false, Some("double_escape"), GestureOutcome::Ignored),
            vec![
                Step::Pause,
                Step::Terminate("double_escape"),
                Step::ReleaseHeld
            ]
        );
    }

    #[test]
    fn a_card_stop_gesture_terminates_before_the_release() {
        assert_eq!(
            plan(false, None, GestureOutcome::Stop(4)),
            vec![Step::Pause, Step::Terminate("card_stop"), Step::ReleaseHeld]
        );
    }

    #[test]
    fn double_escape_stops_within_one_input_callback() {
        let gate = Gate::new();
        let mut tracker = EscapeTracker::default();
        assert_eq!(
            escape_stop_reason(&mut tracker, false, true, false, 1_000),
            None
        );
        assert_eq!(
            escape_stop_reason(&mut tracker, false, false, true, 1_050),
            None
        );
        let terminal = escape_stop_reason(&mut tracker, false, true, false, 1_100);
        assert_eq!(terminal, Some("double_escape"));
        let steps = plan(false, terminal, GestureOutcome::Ignored);
        assert!(apply_gate_steps(Some(&gate), &steps, 1_100));
        assert_eq!(gate.status().state, "TERMINATED");
        assert_eq!(gate.status().stop_reason.as_deref(), Some("double_escape"));
    }

    #[test]
    fn injected_stop_is_ignored() {
        let gate = Gate::new();
        let mut tracker = EscapeTracker::default();
        let first = escape_stop_reason(&mut tracker, true, true, false, 1_000);
        let release = escape_stop_reason(&mut tracker, true, false, true, 1_050);
        let second = escape_stop_reason(&mut tracker, true, true, false, 1_100);
        assert_eq!(first, None);
        assert_eq!(release, None);
        assert_eq!(second, None);
        let steps = plan(true, Some("double_escape"), GestureOutcome::Ignored);
        assert!(
            steps.is_empty(),
            "an injected event must yield no local control effects"
        );
        assert!(!apply_gate_steps(Some(&gate), &steps, 1_100));
        assert_eq!(gate.status().state, "DRY_RUN");
        assert_eq!(gate.status().stop_reason, None);
        use crate::action::{ActionContext, ActionQueue, ActionRequest};
        use crate::frame::FrameService;
        use crate::platform::{ActionOperation, InjectResult, InputInjector, SignedAction};
        use crate::types::{Coord, Result, SkydiveError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingInjector(AtomicUsize);
        impl InputInjector for CountingInjector {
            fn inject(&self, _: &SignedAction, _: u64) -> Result<InjectResult> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(InjectResult {
                    delivered: true,
                    resolved: None,
                    error: None,
                })
            }
            fn release_all(&self) -> Result<()> {
                Ok(())
            }
            fn pointer_position(&self) -> Result<Coord> {
                Err(SkydiveError::new(ErrorCode::NotImplemented, "not needed"))
            }
        }
        let injector = CountingInjector(AtomicUsize::new(0));
        let queue = ActionQueue::new(gate);
        let request = ActionRequest {
            id: "injected-stop-followup".into(),
            idempotency_key: "injected-stop-followup-key".into(),
            operation: ActionOperation::Key {
                keys: vec!["Enter".into()],
            },
            base_seq: None,
            snapshot_epoch: None,
            semantic_role: None,
            semantic_name: None,
            requires_confirm: true,
        };
        let record = queue
            .execute(
                request,
                &FrameService::default(),
                ActionContext {
                    current_seq: 1,
                    current_snapshot_epoch: 1,
                    screen_changed_ratio: 0.0,
                    now_mono_ms: 1_101,
                    human_confirmed: false,
                    input_origin: InputOrigin::Injected,
                },
                Some(&injector),
            )
            .unwrap();
        assert_eq!(record.error_code.as_deref(), Some("E_DRY_RUN"));
        assert_eq!(
            injector.0.load(Ordering::SeqCst),
            0,
            "an injected stop gesture must never result in input injection"
        );
    }

    #[test]
    fn injected_click_is_neither_approval_nor_cancel() {
        use crate::action::{ActionContext, ActionQueue, ActionRequest};
        use crate::frame::FrameService;
        use crate::platform::{ActionOperation, InjectResult, InputInjector, SignedAction};
        use crate::types::{Coord, Result, SkydiveError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingInjector(AtomicUsize);
        impl InputInjector for CountingInjector {
            fn inject(&self, _: &SignedAction, _: u64) -> Result<InjectResult> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(InjectResult {
                    delivered: true,
                    resolved: None,
                    error: None,
                })
            }
            fn release_all(&self) -> Result<()> {
                Ok(())
            }
            fn pointer_position(&self) -> Result<Coord> {
                Err(SkydiveError::new(ErrorCode::NotImplemented, "not needed"))
            }
        }
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        let queue = ActionQueue::new(gate);
        let injector = CountingInjector(AtomicUsize::new(0));
        let arming = arming(42, 10_000);
        let [approve, cancel, ..] = button_rects(arming.bounds);
        for (rect, forbidden) in [(approve, Zone::Approve), (cancel, Zone::Cancel)] {
            let (x, y) = centre(rect);
            let mut state = GestureState::default();
            observe(&mut state, &arming, true, GestureEvent::Press { x, y }, 10);
            let outcome = observe(
                &mut state,
                &arming,
                true,
                GestureEvent::Release { x, y },
                20,
            );
            if matches!(outcome, GestureOutcome::Approve(_)) {
                let request = ActionRequest {
                    id: "injected-consent".into(),
                    idempotency_key: "injected-consent-key".into(),
                    operation: ActionOperation::Key {
                        keys: vec!["Enter".into()],
                    },
                    base_seq: None,
                    snapshot_epoch: None,
                    semantic_role: None,
                    semantic_name: None,
                    requires_confirm: true,
                };
                let _ = queue.execute(
                    request,
                    &FrameService::default(),
                    ActionContext {
                        current_seq: 1,
                        current_snapshot_epoch: 1,
                        screen_changed_ratio: 0.0,
                        now_mono_ms: 20,
                        human_confirmed: true,
                        input_origin: InputOrigin::Injected,
                    },
                    Some(&injector),
                );
            }
            assert_eq!(
                injector.0.load(Ordering::SeqCst),
                0,
                "injected clicks must never dispatch input"
            );
            assert!(
                !matches!(
                    outcome,
                    GestureOutcome::Approve(_) | GestureOutcome::Cancel(_)
                ),
                "injected {forbidden:?} click produced {outcome:?}"
            );
        }
        assert_eq!(
            injector.0.load(Ordering::SeqCst),
            0,
            "injected consent clicks never reach the injector"
        );
    }

    #[test]
    fn an_injected_event_never_pauses_terminates_or_releases() {
        assert!(plan(true, Some("double_escape"), GestureOutcome::Stop(4)).is_empty());
        assert!(plan(true, None, GestureOutcome::Approve(4)).is_empty());
    }
}
