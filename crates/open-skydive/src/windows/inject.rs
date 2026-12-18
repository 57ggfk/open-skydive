//! SendInput injection guarded by the core security Gate.
//!
//! Every entry point validates a signed lease over the canonical operation and
//! resolved coordinates before touching the input queue. Each individual event
//! revalidates the lease epoch, so a takeover mid-sequence aborts the remainder.
//! Nothing typed is ever logged.
use super::uia::UiaTree;
use crate::platform::{ActionOperation, InjectResult, InputInjector, SignedAction};
use crate::security::{Gate, SignedLease};
use crate::types::{Coord, CoordSpace, ErrorCode, InputOrigin, Result, SkydiveError};
use ::windows::Win32::Foundation::GetLastError;
use ::windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use ::windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

/// Injected events are tagged so the low-level watcher can tell them from hardware.
pub(crate) const INJECT_TAG: usize = 0x534B_5944;
/// Bound on a single typed string, so one action can never monopolize the input queue.
const MAX_TEXT_UNITS: usize = 4_096;
/// Bound on a single key chord list.
const MAX_KEYS: usize = 16;

const VK_RETURN: u16 = 0x0D;
const VK_TAB: u16 = 0x09;
const VK_BACK: u16 = 0x08;
const VK_ESCAPE: u16 = 0x1B;
const VK_CONTROL: u16 = 0x11;
const VK_SHIFT: u16 = 0x10;
const VK_ALT: u16 = 0x12;
const VK_DELETE: u16 = 0x2E;
const VK_SPACE: u16 = 0x20;
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_LWIN: u16 = 0x5B;
const VK_F4: u16 = 0x73;

/// Keys the injector is currently holding. Fixed-capacity and lock-free so the hook
/// path can release them synchronously without taking the injector mutex.
const MAX_HELD: usize = 8;
static HELD_KEYS: [AtomicU16; MAX_HELD] = [
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
];
static HELD_COUNT: AtomicUsize = AtomicUsize::new(0);
static HELD_UNICODE: [AtomicU16; MAX_HELD] = [
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
    AtomicU16::new(0),
];

/// Native input injector. The gate is the only authority for driving.
pub struct WindowsInjector {
    gate: Gate,
    tree: UiaTree,
    /// Serializes injection sequences; never held across the event loop's wait points
    /// beyond the sequence itself, and never read by a hook callback.
    state: Mutex<InjectState>,
}

#[derive(Default)]
struct InjectState {
    last_origin: Option<InputOrigin>,
}

impl WindowsInjector {
    pub fn new(gate: Gate) -> Self {
        Self {
            gate,
            tree: UiaTree::new(),
            state: Mutex::new(InjectState::default()),
        }
    }

    /// The gate this injector validates against, for the consent/takeover wiring.
    pub fn gate(&self) -> &Gate {
        &self.gate
    }

    /// Validate a lease and report the canonical bytes it must match.
    pub fn validate(&self, action: &SignedAction, now_mono_ms: u64) -> Result<Vec<u8>> {
        let lease: SignedLease = serde_json::from_str(&action.token).map_err(|_| {
            SkydiveError::new(
                ErrorCode::Unauthorized,
                "action token is not a signed lease",
            )
        })?;
        // The lease covers the operation and the resolved coordinates together, so a
        // coordinate swapped after signing fails validation.
        let canonical = crate::platform::signed_action_bytes(&action.operation, &action.resolved)?;
        self.gate.validate(&lease, &canonical, now_mono_ms)?;
        if !self.gate.drive_enabled() {
            return Err(SkydiveError::new(
                ErrorCode::DryRun,
                "driving is not authorized in this session",
            ));
        }
        Ok(canonical)
    }

    /// Re-check that the lease epoch is still the live one before each event.
    fn revalidate(&self, action: &SignedAction, canonical: &[u8]) -> Result<()> {
        let lease: SignedLease = serde_json::from_str(&action.token).map_err(|_| {
            SkydiveError::new(
                ErrorCode::Unauthorized,
                "action token is not a signed lease",
            )
        })?;
        let now = super::mono_ms();
        self.gate.validate(&lease, canonical, now)?;
        if !self.gate.drive_enabled() {
            return Err(SkydiveError::new(
                ErrorCode::TakenOver,
                "driving was revoked during the sequence",
            ));
        }
        Ok(())
    }

    /// Inject a validated operation, returning a structured result instead of an error.
    pub fn inject_checked(&self, action: &SignedAction, now_mono_ms: u64) -> InjectResult {
        match self.inject(action, now_mono_ms) {
            Ok(result) => result,
            Err(e) => InjectResult {
                delivered: false,
                resolved: None,
                error: Some(e),
            },
        }
    }
}

impl InputInjector for WindowsInjector {
    fn inject(&self, action: &SignedAction, now_mono_ms: u64) -> Result<InjectResult> {
        let canonical = self.validate(action, now_mono_ms)?;
        let mut state = self.state.lock().expect("injector mutex poisoned");
        state.last_origin = Some(InputOrigin::Injected);

        // Any failure below must not leave keys held; the guard releases them.
        let outcome = self.run_operation(action, &canonical);
        let cleanup = self.release_held();
        match outcome {
            Ok(resolved) => {
                cleanup?;
                Ok(InjectResult {
                    delivered: true,
                    resolved,
                    error: None,
                })
            }
            Err(e) => {
                let _ = cleanup;
                Err(e)
            }
        }
    }

    fn release_all(&self) -> Result<()> {
        {
            let mut state = self.state.lock().expect("injector mutex poisoned");
            state.last_origin = Some(InputOrigin::Injected);
        }
        self.release_held()?;
        // Release every modifier the OS may consider down so a takeover never leaves
        // stuck input.
        for vk in [VK_CONTROL, VK_SHIFT, VK_ALT, VK_LWIN] {
            let _ = send_key_vk(vk, KEYEVENTF_KEYUP.0);
        }
        Ok(())
    }

    fn pointer_position(&self) -> Result<Coord> {
        let mut point = ::windows::Win32::Foundation::POINT::default();
        // SAFETY: `point` is a valid output buffer.
        unsafe { GetCursorPos(&mut point) }.map_err(|e| {
            SkydiveError::new(
                ErrorCode::PathUnavailable,
                format!("cursor position is unavailable: {e}"),
            )
        })?;
        let entry = super::display::entry_at_physical(point.x, point.y)?;
        // Physical pixels are an internal detail; the upper layer sees logical points.
        Ok(Coord {
            space: CoordSpace::LogicalPt,
            x: point.x as f64 / entry.dpi_scale,
            y: point.y as f64 / entry.dpi_scale,
            display_id: entry.id(),
            dpi_scale: entry.dpi_scale,
        })
    }
}

impl WindowsInjector {
    fn run_operation(&self, action: &SignedAction, canonical: &[u8]) -> Result<Option<Coord>> {
        match &action.operation {
            ActionOperation::Click { target } => {
                let coord = self.resolve_click(action.resolved.as_ref(), target)?;
                self.revalidate(action, canonical)?;
                click_at(coord.x as i32, coord.y as i32)?;
                // Report the logical point the upper layer works in.
                Ok(Some(Coord {
                    space: CoordSpace::LogicalPt,
                    x: coord.x / coord.dpi_scale,
                    y: coord.y / coord.dpi_scale,
                    display_id: coord.display_id.clone(),
                    dpi_scale: coord.dpi_scale,
                }))
            }
            ActionOperation::Type { text } => {
                let units: Vec<u16> = text.encode_utf16().collect();
                if units.is_empty() {
                    return Err(SkydiveError::new(
                        ErrorCode::InvalidRequest,
                        "type action has no text",
                    ));
                }
                if units.len() > MAX_TEXT_UNITS {
                    return Err(SkydiveError::new(
                        ErrorCode::BudgetExceeded,
                        format!("typed text exceeds the {MAX_TEXT_UNITS} unit bound"),
                    ));
                }
                for unit in units {
                    // Re-check the live epoch before every event: a human takeover
                    // mid-string aborts the remainder immediately.
                    self.revalidate(action, canonical)?;
                    send_key_unicode(unit, false)?;
                    self.revalidate(action, canonical)?;
                    send_key_unicode(unit, true)?;
                }
                Ok(None)
            }
            ActionOperation::Key { keys } => {
                if keys.is_empty() {
                    return Err(SkydiveError::new(
                        ErrorCode::InvalidRequest,
                        "key action has no keys",
                    ));
                }
                if keys.len() > MAX_KEYS {
                    return Err(SkydiveError::new(
                        ErrorCode::BudgetExceeded,
                        format!("key chord exceeds the {MAX_KEYS} key bound"),
                    ));
                }
                let mut pressed: Vec<u16> = Vec::with_capacity(keys.len());
                for key in keys {
                    let vk = virtual_key(key).ok_or_else(|| {
                        SkydiveError::new(
                            ErrorCode::InvalidRequest,
                            "key name is not in the supported set",
                        )
                    })?;
                    self.revalidate(action, canonical)?;
                    send_key_vk(vk, 0)?;
                    note_held(vk);
                    pressed.push(vk);
                }
                for vk in pressed.into_iter().rev() {
                    self.revalidate(action, canonical)?;
                    send_key_vk(vk, KEYEVENTF_KEYUP.0)?;
                    forget_held(vk);
                }
                Ok(None)
            }
            ActionOperation::Invoke { element_ref } => {
                self.revalidate(action, canonical)?;
                self.tree.invoke_resolved(element_ref)?;
                Ok(None)
            }
            ActionOperation::SetValue { element_ref, value } => {
                self.revalidate(action, canonical)?;
                self.tree.set_value_resolved(element_ref, value)?;
                Ok(None)
            }
        }
    }

    /// Release every key this injector still holds.
    fn release_held(&self) -> Result<()> {
        let mut first_error: Option<SkydiveError> = None;
        for slot in HELD_KEYS.iter() {
            // Every slot is cleared, so a released key is never released twice.
            let vk = slot.swap(0, Ordering::SeqCst);
            if vk != 0
                && let Err(e) = send_key_vk(vk, KEYEVENTF_KEYUP.0)
            {
                first_error.get_or_insert(e);
            }
        }
        HELD_COUNT.store(0, Ordering::SeqCst);
        for slot in HELD_UNICODE.iter() {
            let unit = slot.swap(0, Ordering::SeqCst);
            if unit != 0
                && let Err(e) = send_key_unicode(unit, true)
            {
                first_error.get_or_insert(e);
            }
        }
        super::watcher::InputWatcher::note_key_held(false);
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Resolve a click target to physical screen pixels.
    ///
    /// Only the signed coordinate drives the click; the FrameTarget is checked for
    /// consistency but is never the source of the position.
    fn resolve_click(
        &self,
        resolved: Option<&Coord>,
        target: &crate::types::FrameTarget,
    ) -> Result<Coord> {
        let coord = resolved.ok_or_else(|| {
            SkydiveError::new(
                ErrorCode::Unauthorized,
                "click action carries no signed resolved coordinate",
            )
        })?;
        if !coord.x.is_finite()
            || !coord.y.is_finite()
            || !coord.dpi_scale.is_finite()
            || coord.dpi_scale <= 0.0
        {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "resolved coordinate is not finite",
            ));
        }
        if coord.space != CoordSpace::LogicalPt && coord.space != CoordSpace::PhysicalPx {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "resolved coordinate space must be logical_pt or physical_px",
            ));
        }
        // Frame-service output is logical; convert to the physical pixel SendInput needs.
        let scale = if coord.space == CoordSpace::LogicalPt {
            coord.dpi_scale
        } else {
            1.0
        };
        let x = (coord.x * scale).round() as i32;
        let y = (coord.y * scale).round() as i32;
        let entry = super::display::entry_at_physical(x, y)?;
        if entry.id() != coord.display_id {
            return Err(SkydiveError::new(
                ErrorCode::TargetNotFound,
                "resolved coordinate is not on the named display",
            ));
        }
        if target.display_id != coord.display_id {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "click target and resolved coordinate disagree",
            ));
        }
        Ok(Coord {
            space: CoordSpace::PhysicalPx,
            x: x as f64,
            y: y as f64,
            display_id: entry.id(),
            dpi_scale: entry.dpi_scale,
        })
    }
}

fn note_held(vk: u16) {
    for slot in HELD_KEYS.iter() {
        if slot.load(Ordering::SeqCst) == 0 {
            slot.store(vk, Ordering::SeqCst);
            HELD_COUNT.fetch_add(1, Ordering::SeqCst);
            super::watcher::InputWatcher::note_key_held(true);
            return;
        }
    }
}

fn forget_held(vk: u16) {
    for slot in HELD_KEYS.iter() {
        if slot.load(Ordering::SeqCst) == vk {
            slot.store(0, Ordering::SeqCst);
            HELD_COUNT.fetch_sub(1, Ordering::SeqCst);
            return;
        }
    }
}

fn note_unicode(unit: u16) {
    for slot in HELD_UNICODE.iter() {
        if slot
            .compare_exchange(0, unit, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            super::watcher::InputWatcher::note_key_held(true);
            return;
        }
    }
}
fn forget_unicode(unit: u16) {
    for slot in HELD_UNICODE.iter() {
        if slot.load(Ordering::SeqCst) == unit {
            slot.store(0, Ordering::SeqCst);
            return;
        }
    }
}

pub(crate) fn click_at(x: i32, y: i32) -> Result<()> {
    // SAFETY: reading virtual-screen metrics has no side effects.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if vw <= 0 || vh <= 0 {
        return Err(SkydiveError::new(
            ErrorCode::PathUnavailable,
            "virtual screen metrics are unavailable",
        ));
    }
    let abs_x = (((x - vx) as i64 * 65_535) / (vw as i64 - 1).max(1)) as i32;
    let abs_y = (((y - vy) as i64 * 65_535) / (vh as i64 - 1).max(1)) as i32;
    let move_flags = MOUSEEVENTF_MOVE.0 | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0;
    let events = [
        mouse_input(abs_x, abs_y, move_flags),
        mouse_input(abs_x, abs_y, move_flags | MOUSEEVENTF_LEFTDOWN.0),
        mouse_input(abs_x, abs_y, move_flags | MOUSEEVENTF_LEFTUP.0),
    ];
    let accepted = send_all(&events)?;
    let last_error = unsafe { GetLastError() }.0;

    // SendInput reports how many events it accepted, and the system accepts them even
    // when it then discards them. An accepted event is therefore not proof of delivery,
    // so the pointer itself is the evidence. Input events are dispatched from a queue,
    // so the pointer is polled until it arrives or the budget runs out; a single
    // immediate read would judge a move that simply had not been dispatched yet.
    match wait_for_pointer(x, y, DELIVERY_POLLS, DELIVERY_POLL_MS, || {
        let mut point = ::windows::Win32::Foundation::POINT::default();
        // SAFETY: `point` is a valid output buffer.
        if unsafe { GetCursorPos(&mut point) }.is_err() {
            return PollStep::Unreadable;
        }
        PollStep::At(point.x, point.y)
    }) {
        DeliveryOutcome::Delivered { .. } => Ok(()),
        DeliveryOutcome::NeverArrived { pointer, .. } => {
            Err(blocked_message(accepted, last_error, pointer.0, pointer.1))
        }
        DeliveryOutcome::Unreadable => Err(unreadable_pointer_message()),
    }
}

/// How many times the pointer is polled before a click counts as undelivered.
pub const DELIVERY_POLLS: u32 = 20;
/// Milliseconds between two polls: 20 polls over roughly 200 ms.
pub const DELIVERY_POLL_MS: u64 = 10;
/// Per-axis tolerance, in pixels, for a delivered pointer position.
///
/// `click_at` maps a pixel to the 0..65535 absolute range with integer division, which
/// floors, so the position the system picks can be off by up to one pixel per axis. The
/// tolerance must be strictly wider than that error, otherwise a correctly delivered
/// move is judged undelivered; three pixels leaves headroom beyond the rounding bound.
pub const DELIVERY_TOLERANCE_PX: i32 = 3;

/// One observation of the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollStep {
    At(i32, i32),
    Unreadable,
}

/// What the wait concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Delivered { polls: u32 },
    NeverArrived { polls: u32, pointer: (i32, i32) },
    Unreadable,
}

/// Whether the pointer really ended up at the point the click was aimed at.
///
/// The move event is absolute over the virtual desktop, so a delivered move leaves the
/// pointer within [`DELIVERY_TOLERANCE_PX`] of the target. A dropped move leaves it where
/// it was.
pub fn click_delivered(vx: i32, vy: i32, x: i32, y: i32, pointer_x: i32, pointer_y: i32) -> bool {
    let _ = (vx, vy);
    (pointer_x - x).abs() <= DELIVERY_TOLERANCE_PX && (pointer_y - y).abs() <= DELIVERY_TOLERANCE_PX
}

/// Poll the pointer until it reaches the target or the budget runs out.
///
/// The poll source is a parameter, so every outcome is testable without a desktop. The
/// sleep between polls is the only thing the caller has to supply through real time.
pub fn wait_for_pointer<F>(x: i32, y: i32, polls: u32, poll_ms: u64, mut read: F) -> DeliveryOutcome
where
    F: FnMut() -> PollStep,
{
    let mut last = (0, 0);
    for poll in 1..=polls.max(1) {
        match read() {
            PollStep::Unreadable => return DeliveryOutcome::Unreadable,
            PollStep::At(px, py) => {
                last = (px, py);
                if click_delivered(0, 0, x, y, px, py) {
                    return DeliveryOutcome::Delivered { polls: poll };
                }
            }
        }
        if poll < polls {
            std::thread::sleep(std::time::Duration::from_millis(poll_ms));
        }
    }
    DeliveryOutcome::NeverArrived {
        polls: polls.max(1),
        pointer: last,
    }
}

/// The pointer could not be read at all: a capability problem, not a blocked injection.
pub fn unreadable_pointer_message() -> SkydiveError {
    SkydiveError::new(
        ErrorCode::PathUnavailable,
        "the pointer position could not be read, so click delivery cannot be verified",
    )
}

/// The refusal for a click that never reached the desktop.
///
/// It names the likely causes, because the caller cannot tell them apart from here: the
/// target may belong to a process with a higher integrity level, the input may be blocked
/// by the system, or the foreground window may be protected.
pub fn blocked_message(
    accepted: u32,
    last_error: u32,
    pointer_x: i32,
    pointer_y: i32,
) -> SkydiveError {
    let _ = last_error;
    SkydiveError::new(
        ErrorCode::InjectBlocked,
        format!(
            "SendInput accepted {accepted} events but the pointer is at ({pointer_x}, {pointer_y}) instead of the requested point: the system dropped the input. Usual causes are a target window owned by a process with a higher integrity level (privilege), a protected foreground window, or an input policy that blocks synthetic input."
        ),
    )
}

fn mouse_input(x: i32, y: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: 0,
                dwFlags: ::windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: INJECT_TAG,
            },
        },
    }
}

/// Unicode text input: the code unit travels in `wScan` and `wVk` must be zero.
fn send_key_unicode(unit: u16, up: bool) -> Result<()> {
    if up {
        forget_unicode(unit);
    } else {
        note_unicode(unit);
    }
    let flags = if up {
        KEYEVENTF_UNICODE.0 | KEYEVENTF_KEYUP.0
    } else {
        KEYEVENTF_UNICODE.0
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: ::windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: INJECT_TAG,
            },
        },
    };
    send_all(&[input]).map(|_| ())
}

/// Virtual-key input: the key code travels in `wVk`, scan code is unused.
fn send_key_vk(vk: u16, flags: u32) -> Result<()> {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: ::windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: INJECT_TAG,
            },
        },
    };
    send_all(&[input]).map(|_| ())
}

fn send_all(inputs: &[INPUT]) -> Result<u32> {
    // SAFETY: the slice is a valid, correctly sized array of INPUT structures.
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        let last_error = unsafe { GetLastError() }.0;
        return Err(SkydiveError::new(
            ErrorCode::InjectFailed,
            format!(
                "only {sent} of {} input events were accepted (GetLastError={last_error})",
                inputs.len()
            ),
        ));
    }
    Ok(sent)
}

/// Map a key name to a virtual key code. Unknown names fail closed.
fn virtual_key(name: &str) -> Option<u16> {
    let lower = name.trim().to_ascii_lowercase();
    Some(match lower.as_str() {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "backspace" | "back" => VK_BACK,
        "escape" | "esc" => VK_ESCAPE,
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_ALT,
        "delete" | "del" => VK_DELETE,
        "space" => VK_SPACE,
        "end" => VK_END,
        "home" => VK_HOME,
        "left" => VK_LEFT,
        "up" => VK_UP,
        "right" => VK_RIGHT,
        "down" => VK_DOWN,
        "win" | "super" => VK_LWIN,
        "f4" => VK_F4,
        _ => {
            // Single printable keys use the uppercase ASCII virtual key code.
            if lower.len() == 1 {
                let ch = lower.chars().next()?;
                if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
                    return Some(ch.to_ascii_uppercase() as u16);
                }
            }
            return None;
        }
    })
}

/// True when the low-level watcher should classify an event as injected.
pub(crate) fn is_injected_tag(extra_info: usize) -> bool {
    extra_info == INJECT_TAG
}

#[allow(dead_code)]
fn _async_state_probe() -> bool {
    // SAFETY: GetAsyncKeyState has no side effects beyond reading key state.
    unsafe { GetAsyncKeyState(0) != 0 }
}

/// Release all known held keys directly from the hook callback without acquiring the
/// injector mutex. SendInput tags make the synthetic key-up events distinguishable.
pub(crate) fn release_held_from_hook() {
    for slot in HELD_KEYS.iter() {
        let vk = slot.swap(0, Ordering::SeqCst);
        if vk != 0 {
            let _ = send_key_vk(vk, KEYEVENTF_KEYUP.0);
        }
    }
    HELD_COUNT.store(0, Ordering::SeqCst);
    for slot in HELD_UNICODE.iter() {
        let unit = slot.swap(0, Ordering::SeqCst);
        if unit != 0 {
            let _ = send_key_unicode(unit, true);
        }
    }
    super::watcher::InputWatcher::note_key_held(false);
}
