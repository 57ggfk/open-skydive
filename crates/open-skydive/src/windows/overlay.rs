//! Native layered consent overlay and tray icon.
//!
//! The consent-card path is deprecated: an agent session is drive-capable as soon as
//! it is opened, so no card, countdown or physical approval is reachable from MCP. The
//! code below is retained only for the local tray Stop panel and its regression tests;
//! the unused parts carry an explicit `#[allow(dead_code)]` instead of being deleted.
//!
//! The overlay window is excluded from screen capture (WDA_EXCLUDEFROMCAPTURE) so a
//! captured frame never contains the consent card or the stopped-session hint. All
//! window work happens on a dedicated UI thread that owns the window and pumps its own
//! messages, so the adapter never claims `Send`/`Sync` for a raw HWND.
//!
//! Legacy path, kept for regression tests only: within this module a `ConsentReceipt`
//! is minted only by a physical press-and-release inside the Approve button of the live
//! card generation. An agent session never reaches this code — it is drive-capable from
//! `session_open`, and a pause is resumed with `Gate::resume`.
use super::watcher::{
    CARD_HEIGHT, CARD_MARGIN, CARD_WIDTH, CardBounds, ConsentSignal, InputWatcher, arm_tray_menu,
    button_rects, card_bounds, disarm_tray_menu,
};
use crate::platform::{OverlayCard, OverlaySurface};
use crate::security::Gate;
use crate::types::{ErrorCode, InputOrigin, Result, SkydiveError};
use ::windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use ::windows::Win32::Graphics::Gdi::{
    BITMAPINFO, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject,
    DrawTextW, GetDC, HBITMAP, HDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
use ::windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use ::windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GetClassNameW,
    GetCursorPos, GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, GetWindowTextW, HMENU,
    HWND_TOPMOST, IsWindowVisible, LoadIconW, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW,
    SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WindowFromPoint,
};
use ::windows::core::PCWSTR;
use serde_json::{Value, json};

use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};

const CLASS_NAME: &str = "OpenSkydiveConsentOverlay";
const TRAY_ID: u32 = 1;
const TRAY_MESSAGE: u32 = 0x0400 + 1;

/// How long a UI command may wait for the UI thread before the caller fails closed.
const UI_REPLY_TIMEOUT_MS: u64 = 2_000;
#[allow(dead_code)]
const STOP_STATUS: &str =
    "STOPPED - this session is terminated. Nothing is being driven and nothing can resume it.";

/// Request sent to the UI thread.
#[allow(dead_code)]
enum UiCommand {
    /// Report what the desktop shows for the live card, without touching input.
    Probe,
    Show {
        summary: Vec<u16>,
        risk: Vec<u16>,
        reasons: Vec<u16>,
        countdown: Vec<u16>,
        origin_x: i32,
        origin_y: i32,
    },
    /// A capture-excluded hint that replaces the card after a local stop.
    Status {
        text: Vec<u16>,
        origin_x: i32,
        origin_y: i32,
    },
    Hide,
    Shutdown,
}

/// Reply from the UI thread.
struct UiReply {
    ok: bool,
    detail: String,
}

/// Receipt proving a human physically approved on the local overlay.
///
/// The inner value is private to this module and can only be minted from a watcher
/// signal, which in turn can only come from a low-level input hook.
#[derive(Debug)]
#[allow(dead_code)]
pub struct ConsentReceipt {
    generation: u64,
    epoch: u64,
}

#[allow(dead_code)]
impl ConsentReceipt {
    /// The only way to mint a receipt: a physical signal from the input watcher.
    fn from_signal(signal: ConsentSignal) -> Self {
        Self {
            generation: signal.generation(),
            epoch: signal.epoch(),
        }
    }

    /// The card generation this approval belongs to.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// What the decision loop concluded.
#[derive(Clone)]
#[allow(dead_code)]
enum Decision {
    Approved(ConsentSignal),
    Cancelled,
    Expired,
}

#[allow(dead_code)]
fn evaluate_consent(
    cancelled: bool,
    terminated: bool,
    signal: Option<ConsentSignal>,
    now_mono_ms: u64,
    deadline_mono_ms: u64,
) -> Option<Decision> {
    if cancelled || terminated {
        Some(Decision::Cancelled)
    } else if let Some(signal) = signal {
        Some(Decision::Approved(signal))
    } else if now_mono_ms >= deadline_mono_ms {
        Some(Decision::Expired)
    } else {
        None
    }
}

#[allow(dead_code)]
fn decision_signal(decision: Decision) -> Result<ConsentSignal> {
    match decision {
        Decision::Approved(signal) => Ok(signal),
        Decision::Cancelled => Err(SkydiveError::new(
            ErrorCode::ConfirmDenied,
            "the local consent card was cancelled or the session was terminated; automation stays paused",
        )),
        Decision::Expired => Err(SkydiveError::new(
            ErrorCode::ConfirmRequired,
            "consent countdown expired without physical approval; automation stays paused",
        )),
    }
}

/// Layered overlay with a tray icon, driven by a dedicated UI thread.
pub struct WindowsOverlay {
    commands: Sender<UiCommand>,
    replies: Mutex<Receiver<UiReply>>,
    #[allow(dead_code)]
    gate: Gate,
    /// Guards the UI thread handle; joined on drop.
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// What the desktop showed for the most recent card; taken by the daemon.
    last_evidence: Mutex<Option<Value>>,
}

impl WindowsOverlay {
    /// Create the layered window and tray icon on a dedicated UI thread.
    /// The window starts hidden and capture exclusion is verified before it is used.
    pub fn create(gate: Gate) -> Result<Self> {
        super::display::set_per_monitor_v2()?;
        let (command_tx, command_rx) = mpsc::channel::<UiCommand>();
        let (reply_tx, reply_rx) = mpsc::channel::<UiReply>();
        let ready_tx = reply_tx.clone();

        let thread = std::thread::Builder::new()
            .name("skydive-overlay-ui".into())
            .spawn(move || ui_thread(command_rx, reply_tx, ready_tx))
            .map_err(|e| {
                SkydiveError::new(
                    ErrorCode::PathUnavailable,
                    format!("overlay UI thread could not start: {e}"),
                )
            })?;

        // The UI thread answers exactly once on creation: created or failed.
        let reply = reply_rx.recv().map_err(|_| {
            SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                "overlay UI thread exited during creation",
            )
        })?;
        if !reply.ok {
            let _ = thread.join();
            return Err(SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                reply.detail,
            ));
        }

        Ok(Self {
            commands: command_tx,
            replies: Mutex::new(reply_rx),
            gate,
            thread: Mutex::new(Some(thread)),
            last_evidence: Mutex::new(None),
        })
    }

    fn send(&self, command: UiCommand) -> Result<()> {
        self.commands.send(command).map_err(|_| {
            SkydiveError::new(
                ErrorCode::Internal,
                "overlay UI thread is no longer running",
            )
        })?;
        let reply = self
            .replies
            .lock()
            .expect("overlay reply mutex poisoned")
            .recv_timeout(std::time::Duration::from_millis(UI_REPLY_TIMEOUT_MS))
            .map_err(|_| {
                SkydiveError::new(ErrorCode::Internal, "overlay UI thread did not reply")
            })?;
        if reply.ok {
            Ok(())
        } else {
            Err(SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                reply.detail,
            ))
        }
    }

    /// Best-effort command: used on the deny path, where a stuck UI thread must never
    /// turn a refusal into a hang.
    fn send_best_effort(&self, command: UiCommand) {
        let _ = self.commands.send(command);
        let _ = self
            .replies
            .lock()
            .expect("overlay reply mutex poisoned")
            .recv_timeout(std::time::Duration::from_millis(UI_REPLY_TIMEOUT_MS));
    }

    /// Ask the UI thread what the desktop currently shows for the card window.
    #[allow(dead_code)]
    fn probe(&self) -> Result<Value> {
        self.commands.send(UiCommand::Probe).map_err(|_| {
            SkydiveError::new(
                ErrorCode::Internal,
                "overlay UI thread is no longer running",
            )
        })?;
        let reply = self
            .replies
            .lock()
            .expect("overlay reply mutex poisoned")
            .recv_timeout(std::time::Duration::from_millis(UI_REPLY_TIMEOUT_MS))
            .map_err(|_| {
                SkydiveError::new(ErrorCode::Internal, "overlay UI thread did not reply")
            })?;
        if !reply.ok {
            return Err(SkydiveError::new(ErrorCode::Internal, reply.detail));
        }
        serde_json::from_str(&reply.detail).map_err(|_| {
            SkydiveError::new(ErrorCode::Internal, "consent evidence is not valid JSON")
        })
    }

    /// Evidence for the most recent card, clearing it so it cannot be reused.
    pub(crate) fn take_evidence(&self) -> Option<Value> {
        self.last_evidence
            .lock()
            .expect("consent evidence mutex poisoned")
            .take()
    }

    /// Show a consent card and take a physical decision for exactly that card.
    ///
    /// The watcher is armed *after* the card is painted and proven capture-excluded, so
    /// no earlier desktop click can count and no invisible card can be approved.
    /// Returns `Ok(true)` only when a physical press and release both landed in the
    /// Approve button before the deadline.
    #[allow(dead_code)]
    pub(crate) fn request_consent(
        &self,
        card: &OverlayCard,
        watcher: &InputWatcher,
        now_mono_ms: u64,
    ) -> Result<bool> {
        if now_mono_ms > card.expires_at_mono_ms {
            return Err(SkydiveError::new(
                ErrorCode::Timeout,
                "consent card expired before it was shown",
            ));
        }
        let bounds = card_bounds();

        // Nothing is armed yet, so a paint failure cannot leave an invisible button
        // that a stray click would approve.
        if let Err(error) = self.show_card(card, bounds, now_mono_ms) {
            watcher.disarm_consent();
            self.send_best_effort(UiCommand::Hide);
            return Err(error);
        }

        // The card is painted but still excluded from every capture path, so a frame can
        // never prove it is on screen. Ask the desktop directly and keep the answer: it is
        // the only evidence a caller gets about whether a human could actually see the card.
        let evidence = match self.probe() {
            Ok(evidence) => evidence,
            Err(error) => {
                watcher.disarm_consent();
                self.send_best_effort(UiCommand::Hide);
                return Err(error);
            }
        };
        if evidence["captureExcluded"] != json!(true) || evidence["windowVisible"] != json!(true) {
            watcher.disarm_consent();
            self.send_best_effort(UiCommand::Hide);
            return Err(SkydiveError::new(
                ErrorCode::PlatformUnsupported,
                "the consent card could not be shown capture-excluded; nothing was armed",
            ));
        }
        *self
            .last_evidence
            .lock()
            .expect("consent evidence mutex poisoned") = Some(evidence);

        // Arm only now: any prior physical click is discarded by arm_consent.
        let generation = watcher.arm_consent(bounds, card.expires_at_mono_ms);
        let mut last_countdown = u64::MAX;
        let decision = loop {
            let now = super::mono_ms();
            let cancelled = watcher.take_cancelled(generation);
            let terminated = self.gate.status().state == "TERMINATED";
            let signal = watcher.take_consent(generation);
            if let Some(decision) =
                evaluate_consent(cancelled, terminated, signal, now, card.expires_at_mono_ms)
            {
                break decision;
            }
            // The countdown only repaints; it never moves the deadline and never
            // approves anything.
            let remaining = card
                .expires_at_mono_ms
                .saturating_sub(now)
                .min(card.countdown_ms)
                .div_ceil(1_000);
            if remaining != last_countdown {
                last_countdown = remaining;
                let _ = self.show_card(card, bounds, now);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };

        // Always disarm, whatever happened above and whatever happens below.
        watcher.disarm_consent();

        let terminated = self.gate.status().state == "TERMINATED";
        if terminated {
            // The card goes away; the capture-excluded stopped hint takes its place.
            self.send_best_effort(UiCommand::Status {
                text: super::display::wide(STOP_STATUS),
                origin_x: bounds.left,
                origin_y: bounds.top,
            });
        } else {
            self.send_best_effort(UiCommand::Hide);
        }

        let signal = decision_signal(decision)?;
        // Re-check the actual physical release signal; no timer, button or
        // protocol response can mint a ConsentReceipt.
        let receipt = ConsentReceipt::from_signal(signal);
        self.approve_with_receipt(&receipt, card.expires_at_mono_ms)
    }

    fn show_card(&self, card: &OverlayCard, bounds: CardBounds, now_mono_ms: u64) -> Result<()> {
        self.send(UiCommand::Show {
            summary: super::display::wide(&card.summary),
            risk: super::display::wide(&risk_line(card)),
            reasons: super::display::wide(&reasons_text(card)),
            countdown: super::display::wide(&countdown_text(card, now_mono_ms)),
            origin_x: bounds.left,
            origin_y: bounds.top,
        })
    }

    /// Approve driving using a receipt. A caller-forged value cannot reach here:
    /// `ConsentReceipt` has no public constructor and no protocol path creates one.
    #[allow(dead_code)]
    fn approve_with_receipt(
        &self,
        receipt: &ConsentReceipt,
        deadline_mono_ms: u64,
    ) -> Result<bool> {
        if receipt.generation() == 0 {
            return Err(SkydiveError::new(
                ErrorCode::ConfirmDenied,
                "consent must come from physical input",
            ));
        }
        if super::mono_ms() > deadline_mono_ms {
            return Err(SkydiveError::new(
                ErrorCode::ConfirmRequired,
                "the consent card expired before the approval was applied; automation stays paused",
            ));
        }
        if self.gate.status().state == "TERMINATED" {
            return Err(SkydiveError::new(
                ErrorCode::ConfirmDenied,
                "a terminated session cannot be resumed; open a new session",
            ));
        }
        self.gate
            .approve_drive_from_overlay_at(InputOrigin::Human, true, Some(receipt.epoch))?;
        Ok(true)
    }
}

impl OverlaySurface for WindowsOverlay {
    /// Legacy path, kept for the deprecated consent-card surface only.
    ///
    /// An agent session never calls this: it is drive-capable from `session_open`, so there
    /// is no card to show. This still fails closed rather than returning a forgeable
    /// boolean, and no card is left behind.
    fn show_confirmation(&self, card: &OverlayCard) -> Result<bool> {
        let bounds = card_bounds();
        let _ = self.show_card(card, bounds, super::mono_ms());
        self.send_best_effort(UiCommand::Hide);
        Err(SkydiveError::new(
            ErrorCode::ConfirmRequired,
            "legacy consent-card path only: an agent session needs no interface confirmation",
        ))
    }

    fn clear_all(&self) -> Result<()> {
        self.send(UiCommand::Hide)
    }
}

impl Drop for WindowsOverlay {
    fn drop(&mut self) {
        let _ = self.commands.send(UiCommand::Shutdown);
        if let Some(handle) = self
            .thread
            .lock()
            .expect("overlay thread mutex poisoned")
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// Risk level line. It names the level and the action class; it never carries typed text.
fn risk_line(card: &OverlayCard) -> String {
    let risk = card.risk.trim();
    if risk.is_empty() {
        "Risk: unclassified".to_string()
    } else {
        format!("Risk: {risk}")
    }
}

/// Every local policy reason, one per line, wrapped by the painter.
fn reasons_text(card: &OverlayCard) -> String {
    if card.risk_reasons.is_empty() {
        return "This action can change application state.".to_string();
    }
    card.risk_reasons
        .iter()
        .map(|reason| reason.trim())
        .filter(|reason| !reason.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The countdown has its own region so no ellipsis can swallow it.
fn countdown_text(card: &OverlayCard, now_mono_ms: u64) -> String {
    let remaining = card
        .expires_at_mono_ms
        .saturating_sub(now_mono_ms)
        .min(card.countdown_ms)
        .div_ceil(1_000);
    format!("Legacy consent card: auto-deny in {remaining}s - an agent session never sees this")
}

/// The UI thread owns the window for its whole life.
fn ui_thread(commands: Receiver<UiCommand>, replies: Sender<UiReply>, ready: Sender<UiReply>) {
    let created = match create_window() {
        Ok(hwnd) => {
            if let Err(detail) = add_tray_icon(hwnd) {
                // SAFETY: destroying the window this thread just created.
                let _ = unsafe { DestroyWindow(hwnd) };
                ready.send(UiReply { ok: false, detail }).ok();
                return;
            }
            hwnd
        }
        Err(detail) => {
            ready.send(UiReply { ok: false, detail }).ok();
            return;
        }
    };

    if ready
        .send(UiReply {
            ok: true,
            detail: String::new(),
        })
        .is_err()
    {
        // SAFETY: destroying the window this thread created.
        let _ = unsafe { DestroyWindow(created) };
        return;
    }

    loop {
        // Pump first, then wait briefly: a modal tray menu needs the message loop to
        // stay responsive, so the command channel is never waited on indefinitely.
        pump_ui_messages();
        match commands.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(UiCommand::Show {
                summary,
                risk,
                reasons,
                countdown,
                origin_x,
                origin_y,
            }) => {
                let outcome = paint_card(
                    created, &summary, &risk, &reasons, &countdown, origin_x, origin_y,
                );
                let _ = replies.send(match outcome {
                    Ok(()) => UiReply {
                        ok: true,
                        detail: String::new(),
                    },
                    Err(detail) => UiReply { ok: false, detail },
                });
            }
            Ok(UiCommand::Status {
                text,
                origin_x,
                origin_y,
            }) => {
                let outcome = paint_status(created, &text, origin_x, origin_y);
                let _ = replies.send(match outcome {
                    Ok(()) => UiReply {
                        ok: true,
                        detail: String::new(),
                    },
                    Err(detail) => UiReply { ok: false, detail },
                });
            }
            Ok(UiCommand::Probe) => {
                let _ = replies.send(UiReply {
                    ok: true,
                    detail: probe_window(created).to_string(),
                });
            }
            Ok(UiCommand::Hide) => {
                // SAFETY: hiding the window this thread owns.
                let _ = unsafe { ShowWindow(created, SW_HIDE) };
                let _ = replies.send(UiReply {
                    ok: true,
                    detail: String::new(),
                });
            }
            Ok(UiCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }

    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: created,
        uID: TRAY_ID,
        ..Default::default()
    };
    // SAFETY: deleting the tray entry this thread added.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
    // SAFETY: destroying the window this thread owns.
    let _ = unsafe { DestroyWindow(created) };
}

fn pump_ui_messages() {
    let mut message = MSG::default();
    loop {
        // SAFETY: `message` is a valid output buffer owned by this thread.
        let has = unsafe { PeekMessageW(&mut message, HWND::default(), 0, 0, PM_REMOVE) }.as_bool();
        if !has {
            break;
        }
        // SAFETY: dispatching a message this thread just peeked.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// What the desktop shows for the card window, read without any input injection.
///
/// `captureExcluded` must stay true: the evidence exists precisely because a captured
/// frame can never contain the card. `hitTestable` is the observable proof that the card
/// is the topmost window under its own centre, and `blockedBy` names whatever is on top
/// of it when it is not.
fn probe_window(hwnd: HWND) -> Value {
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let mut rect = RECT::default();
    let have_rect = unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok();
    let center = POINT {
        x: (rect.left + rect.right) / 2,
        y: (rect.top + rect.bottom) / 2,
    };
    let on_monitor = have_rect && super::display::entry_at_physical(center.x, center.y).is_ok();
    let hit = if have_rect {
        unsafe { WindowFromPoint(center) }
    } else {
        HWND::default()
    };
    let hit_testable = have_rect && hit == hwnd;
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    let topmost = ex_style & WS_EX_TOPMOST.0 != 0;
    // The affinity is a raw DWORD out-parameter; compare it against the exclusion constant.
    let mut affinity: u32 = 0;
    let capture_excluded = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok()
        && affinity == WDA_EXCLUDEFROMCAPTURE.0;
    let mut evidence = json!({
        "windowVisible": visible,
        "onScreen": on_monitor,
        "hitTestable": hit_testable,
        "topmost": topmost,
        "captureExcluded": capture_excluded,
        "rect": [rect.left, rect.top, rect.right, rect.bottom],
    });
    if have_rect && !hit_testable && !hit.0.is_null() {
        let mut class = [0u16; 128];
        let mut title = [0u16; 256];
        let class_len = unsafe { GetClassNameW(hit, &mut class) } as usize;
        let title_len = unsafe { GetWindowTextW(hit, &mut title) } as usize;
        evidence["blockedBy"] = json!({
            "class": String::from_utf16_lossy(&class[..class_len.min(class.len())]),
            "title": String::from_utf16_lossy(&title[..title_len.min(title.len())]),
        });
    }
    evidence
}

fn create_window() -> std::result::Result<HWND, String> {
    let class_name = super::display::wide(CLASS_NAME);
    // SAFETY: module handle for this process.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| format!("module handle: {e}"))?;
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: the class descriptor is fully initialized and outlives the call.
    let _ = unsafe { RegisterClassExW(&class) };
    let title = super::display::wide("Open Skydive");
    // SAFETY: creating a layered, non-activating popup owned by this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            CARD_MARGIN,
            CARD_MARGIN,
            CARD_WIDTH,
            CARD_HEIGHT,
            HWND::default(),
            HMENU::default(),
            instance,
            None,
        )
    }
    .map_err(|e| format!("overlay window creation failed: {e}"))?;

    // Exclude the consent card from every capture path, including WGC. Without this the
    // card could appear in a captured frame, so refuse to use the overlay at all.
    // SAFETY: applying display affinity to the window this thread owns.
    if let Err(e) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
        // SAFETY: destroying the window this thread created.
        let _ = unsafe { DestroyWindow(hwnd) };
        return Err(format!(
            "capture exclusion is unavailable, refusing to show a capturable overlay: {e}"
        ));
    }
    Ok(hwnd)
}

fn add_tray_icon(hwnd: HWND) -> std::result::Result<(), String> {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: TRAY_MESSAGE,
        ..Default::default()
    };
    // SAFETY: loading the shared system icon for our own tray entry.
    if let Ok(icon) = unsafe {
        LoadIconW(
            None,
            ::windows::Win32::UI::WindowsAndMessaging::IDI_APPLICATION,
        )
    } {
        data.hIcon = icon;
    }
    let tip = super::display::wide("Open Skydive: drive paused - right-click for Stop");
    for (slot, value) in data.szTip.iter_mut().zip(tip.iter()) {
        *slot = *value;
    }
    // SAFETY: `data` is fully initialized with a valid window handle.
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
        Ok(())
    } else {
        Err("tray icon could not be created".to_string())
    }
}

/// A CPU-backed surface the size of the card.
struct Surface {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: ::windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
}

impl Surface {
    fn new() -> std::result::Result<Self, String> {
        // SAFETY: creating a compatible DC and a DIB for the window this thread owns.
        unsafe {
            let screen = GetDC(HWND::default());
            let memory = CreateCompatibleDC(screen);
            let info = card_bitmap_info();
            let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
            let bitmap = CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| format!("overlay bitmap failed: {e}"))?;
            let previous = SelectObject(memory, bitmap);
            if !bits.is_null() {
                let pixels = std::slice::from_raw_parts_mut(
                    bits as *mut u8,
                    (CARD_WIDTH * CARD_HEIGHT * 4) as usize,
                );
                for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let y = i / CARD_WIDTH as usize;
                    let (b, g, r) = if y < 4 {
                        (120u8, 96u8, 84u8)
                    } else {
                        (30u8, 24u8, 20u8)
                    };
                    px[0] = b;
                    px[1] = g;
                    px[2] = r;
                    px[3] = 255;
                }
            }
            SetBkMode(memory, TRANSPARENT);
            Ok(Self {
                screen,
                memory,
                bitmap,
                previous,
                bits: bits as *mut u8,
            })
        }
    }

    /// Fill a card-local rectangle with an opaque colour.
    fn fill(&mut self, rect: RECT, bgr: (u8, u8, u8)) {
        let left = rect.left.clamp(0, CARD_WIDTH);
        let right = rect.right.clamp(0, CARD_WIDTH);
        let top = rect.top.clamp(0, CARD_HEIGHT);
        let bottom = rect.bottom.clamp(0, CARD_HEIGHT);
        if self.bits.is_null() {
            return;
        }
        // SAFETY: the DIB bits stay valid until `present` releases them.
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(self.bits, (CARD_WIDTH * CARD_HEIGHT * 4) as usize)
        };
        for y in top..bottom {
            for x in left..right {
                let index = ((y * CARD_WIDTH + x) * 4) as usize;
                pixels[index] = bgr.0;
                pixels[index + 1] = bgr.1;
                pixels[index + 2] = bgr.2;
                pixels[index + 3] = 255;
            }
        }
    }

    fn text(&self, text: &[u16], rect: RECT, colour: COLORREF, flags: DRAW_TEXT_FORMAT) {
        let mut buffer = text.to_vec();
        let mut area = rect;
        // SAFETY: drawing into the memory DC this surface owns.
        unsafe {
            SetTextColor(self.memory, colour);
            DrawTextW(self.memory, &mut buffer, &mut area, flags);
        }
    }

    /// Present the surface on the layered window and raise it without taking focus.
    fn present(self, hwnd: HWND, origin_x: i32, origin_y: i32) -> std::result::Result<(), String> {
        let blend = ::windows::Win32::Graphics::Gdi::BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: 235,
            AlphaFormat: 1,
        };
        let dst = POINT {
            x: origin_x,
            y: origin_y,
        };
        let size = ::windows::Win32::Foundation::SIZE {
            cx: CARD_WIDTH,
            cy: CARD_HEIGHT,
        };
        let src = POINT { x: 0, y: 0 };
        // SAFETY: presenting the DIB this surface owns onto the window this thread owns.
        let result = unsafe {
            UpdateLayeredWindow(
                hwnd,
                self.screen,
                Some(&dst),
                Some(&size),
                self.memory,
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .map_err(|e| format!("layered update failed: {e}"))
        };
        // SAFETY: releasing the GDI objects this surface created.
        unsafe {
            SelectObject(self.memory, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.memory);
            let _ = ReleaseDC(HWND::default(), self.screen);
        }
        result?;
        // SAFETY: showing the window this thread owns without activation.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        // SAFETY: raising the window this thread owns into the topmost band, still without focus.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                origin_x,
                origin_y,
                CARD_WIDTH,
                CARD_HEIGHT,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
        Ok(())
    }
}

/// Paint the consent card: action summary, risk level, wrapped reasons, an always
/// visible countdown and the three button rectangles the hooks hit-test.
fn paint_card(
    hwnd: HWND,
    summary: &[u16],
    risk: &[u16],
    reasons: &[u16],
    countdown: &[u16],
    origin_x: i32,
    origin_y: i32,
) -> std::result::Result<(), String> {
    disarm_tray_menu();
    let mut surface = Surface::new()?;
    let inner_right = CARD_WIDTH - 16;

    surface.text(
        summary,
        RECT {
            left: 16,
            top: 12,
            right: inner_right,
            bottom: 40,
        },
        COLORREF(0x00F0_F0F0),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    surface.text(
        risk,
        RECT {
            left: 16,
            top: 44,
            right: inner_right,
            bottom: 68,
        },
        COLORREF(0x0066_C8FF),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    // Reasons wrap instead of being truncated: a human must be able to read all of them.
    surface.text(
        reasons,
        RECT {
            left: 16,
            top: 72,
            right: inner_right,
            bottom: 150,
        },
        COLORREF(0x00E0_E0E0),
        DT_LEFT | DT_WORDBREAK,
    );
    // The countdown has its own region and is never ellipsised away.
    surface.text(
        countdown,
        RECT {
            left: 16,
            top: 152,
            right: inner_right,
            bottom: 178,
        },
        COLORREF(0x0080_FFFF),
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );

    let local = button_rects(card_bounds());
    let labels = ["Approve", "Cancel", "Stop"];
    let colours = [(60u8, 140u8, 60u8), (90u8, 90u8, 90u8), (50u8, 50u8, 190u8)];
    for (rect, (label, colour)) in local.iter().zip(labels.iter().zip(colours.iter())) {
        let area = RECT {
            left: rect.left - CARD_MARGIN,
            top: rect.top - CARD_MARGIN,
            right: rect.right - CARD_MARGIN,
            bottom: rect.bottom - CARD_MARGIN,
        };
        surface.fill(area, *colour);
        surface.text(
            &super::display::wide(label),
            area,
            COLORREF(0x00FF_FFFF),
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }

    surface.present(hwnd, origin_x, origin_y)
}

/// Paint the stopped hint on the same capture-excluded window.
fn paint_status(
    hwnd: HWND,
    text: &[u16],
    origin_x: i32,
    origin_y: i32,
) -> std::result::Result<(), String> {
    disarm_tray_menu();
    let surface = Surface::new()?;
    surface.text(
        text,
        RECT {
            left: 16,
            top: 16,
            right: CARD_WIDTH - 16,
            bottom: CARD_HEIGHT - 16,
        },
        COLORREF(0x0080_FFFF),
        DT_LEFT | DT_VCENTER | DT_WORDBREAK,
    );
    surface.present(hwnd, origin_x, origin_y)
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        TRAY_MESSAGE => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                show_tray_stop_panel(hwnd);
            }
            LRESULT(0)
        }
        // The overlay never takes focus and never approves from a window message.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn show_tray_stop_panel(hwnd: HWND) {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid output buffer.
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return;
    }
    let bounds = CardBounds {
        left: point.x,
        top: point.y,
        right: point.x.saturating_add(CARD_WIDTH),
        bottom: point.y.saturating_add(CARD_HEIGHT),
    };
    if paint_tray_stop_panel(hwnd, bounds.left, bounds.top).is_ok() {
        arm_tray_menu(bounds);
    }
}

fn paint_tray_stop_panel(
    hwnd: HWND,
    origin_x: i32,
    origin_y: i32,
) -> std::result::Result<(), String> {
    disarm_tray_menu();
    let mut surface = Surface::new()?;
    surface.fill(
        RECT {
            left: 0,
            top: 0,
            right: CARD_WIDTH,
            bottom: CARD_HEIGHT,
        },
        (30, 24, 20),
    );
    surface.text(
        &super::display::wide("STOP SESSION"),
        RECT {
            left: 16,
            top: 45,
            right: CARD_WIDTH - 16,
            bottom: 105,
        },
        COLORREF(0x0080_FFFF),
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    surface.text(
        &super::display::wide("Physically click anywhere in this panel to terminate this session."),
        RECT {
            left: 24,
            top: 115,
            right: CARD_WIDTH - 24,
            bottom: 190,
        },
        COLORREF(0x00F0_F0F0),
        DT_CENTER | DT_VCENTER | DT_WORDBREAK,
    );
    surface.present(hwnd, origin_x, origin_y)
}

/// A fully initialised BITMAPINFO for the consent card.
///
/// `CreateDIBSection` rejects a header whose `biSize` is not
/// `sizeof(BITMAPINFOHEADER)`, so the header is built here rather than from
/// `Default`, which zeroes every field.
fn card_bitmap_info() -> BITMAPINFO {
    let mut info = BITMAPINFO::default();
    info.bmiHeader.biSize =
        std::mem::size_of::<::windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = CARD_WIDTH;
    info.bmiHeader.biHeight = -CARD_HEIGHT; // top-down
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = 0;
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> OverlayCard {
        OverlayCard {
            summary: "Approve click: point click at 12,34".into(),
            risk: "R2 - single action abc123".into(),
            risk_reasons: vec![
                "This action can change application state.".into(),
                "The target window may lose focus.".into(),
            ],
            countdown_ms: 25_000,
            expires_at_mono_ms: 25_000,
        }
    }

    fn assert_denial_never_reaches_injector(decision: Decision, expected: ErrorCode) {
        use crate::action::{ActionContext, ActionQueue, ActionRequest};
        use crate::frame::FrameService;
        use crate::platform::{ActionOperation, InjectResult, InputInjector, SignedAction};
        use crate::types::{Coord, Result as CoreResult, SkydiveError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingInjector(AtomicUsize);
        impl InputInjector for CountingInjector {
            fn inject(&self, _: &SignedAction, _: u64) -> CoreResult<InjectResult> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(InjectResult {
                    delivered: true,
                    resolved: None,
                    error: None,
                })
            }
            fn release_all(&self) -> CoreResult<()> {
                Ok(())
            }
            fn pointer_position(&self) -> CoreResult<Coord> {
                Err(SkydiveError::new(ErrorCode::NotImplemented, "not needed"))
            }
        }
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        let queue = ActionQueue::new(gate);
        let injector = CountingInjector(AtomicUsize::new(0));
        let decision_result = decision_signal(decision);
        match decision_result {
            Err(error) => assert_eq!(error.code, expected),
            Ok(_signal) => {
                let request = ActionRequest {
                    id: "unexpected-approval".into(),
                    idempotency_key: "unexpected-approval-key".into(),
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
                        now_mono_ms: 0,
                        human_confirmed: true,
                        input_origin: InputOrigin::Injected,
                    },
                    Some(&injector),
                );
            }
        }
        assert_eq!(
            injector.0.load(Ordering::SeqCst),
            0,
            "a denied consent outcome must never reach input injection"
        );
    }

    #[test]
    fn countdown_expiry_denies_and_never_injects() {
        let decision =
            evaluate_consent(false, false, None, 500, 500).expect("deadline is inclusive");
        assert_denial_never_reaches_injector(decision.clone(), ErrorCode::ConfirmRequired);
        assert!(
            matches!(decision, Decision::Expired),
            "expiry is denial, never approval"
        );
    }

    #[test]
    fn cancel_denies_and_requires_fresh_confirmation() {
        let decision = evaluate_consent(true, false, None, 100, 500)
            .expect("cancel ends the wait immediately");
        assert_denial_never_reaches_injector(decision.clone(), ErrorCode::ConfirmDenied);
        assert!(
            matches!(decision, Decision::Cancelled),
            "cancel is denial, never approval"
        );
        assert!(
            evaluate_consent(false, false, None, 100, 500).is_none(),
            "a later request without a new physical signal remains pending, not approved"
        );
    }

    #[test]
    fn countdown_is_rendered_on_its_own_and_names_the_remaining_time() {
        let text = countdown_text(&card(), 4_001);
        assert!(text.contains("21s"), "got {text}");
        assert!(text.contains("Legacy consent card"), "got {text}");
        assert!(
            text.contains("an agent session never sees this"),
            "got {text}"
        );
    }

    #[test]
    fn countdown_never_grows_past_the_card_budget() {
        let text = countdown_text(&card(), 0);
        assert!(text.contains("25s"), "got {text}");
    }

    #[test]
    fn every_reason_is_kept_so_nothing_is_truncated_away() {
        let text = reasons_text(&card());
        assert!(text.contains("This action can change application state."));
        assert!(text.contains("The target window may lose focus."));
        assert!(text.contains('\n'), "reasons must be separable lines");
    }

    #[test]
    fn risk_line_shows_the_level() {
        assert!(risk_line(&card()).contains("R2"));
    }

    #[test]
    fn a_receipt_can_only_come_from_a_watcher_signal() {
        let signal = ConsentSignal::from_generation_for_test(9);
        let receipt = ConsentReceipt::from_signal(signal);
        assert_eq!(receipt.generation(), 9);
    }

    /// Regression: a zeroed `BITMAPINFO` leaves `biSize` at 0, so `CreateDIBSection`
    /// rejects the header and the consent card can never be painted. That fails
    /// closed, but it means no human can approve either, so the whole drive path is
    /// unreachable. The header must describe itself before any field is filled in.
    #[test]
    fn card_bitmap_header_declares_its_own_size() {
        let info = card_bitmap_info();
        assert_eq!(
            info.bmiHeader.biSize,
            std::mem::size_of::<::windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>() as u32,
            "biSize must equal sizeof(BITMAPINFOHEADER) or CreateDIBSection fails"
        );
    }

    #[test]
    fn card_bitmap_header_is_top_down_32bpp() {
        let info = card_bitmap_info();
        assert!(info.bmiHeader.biHeight < 0, "a negative height is top-down");
        assert_eq!(info.bmiHeader.biPlanes, 1);
        assert_eq!(info.bmiHeader.biBitCount, 32);
    }

    #[test]
    fn the_card_is_large_enough_for_wrapped_reasons_and_a_button_row() {
        // A 420x96 card truncates the countdown and cannot wrap reasons.
        let (width, height) = (CARD_WIDTH, CARD_HEIGHT);
        assert!(width >= 600);
        assert!(height >= 240);
    }
}
