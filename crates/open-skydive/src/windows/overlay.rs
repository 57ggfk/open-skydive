//! Native layered consent overlay and tray icon.
//!
//! The overlay window is excluded from screen capture (WDA_EXCLUDEFROMCAPTURE) so a
//! captured frame never contains the consent card. All window work happens on a
//! dedicated UI thread that owns the window and pumps its own messages, so the
//! adapter never claims `Send`/`Sync` for a raw HWND.
//!
//! Consent is granted only by a physical press-and-release inside the armed card
//! rectangle while that card generation is live. A caller cannot forge it.
use super::watcher::{CardBounds, InputWatcher};
use crate::platform::{OverlayCard, OverlaySurface};
use crate::security::Gate;
use crate::types::{ErrorCode, InputOrigin, Result, SkydiveError};
use ::windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use ::windows::Win32::Graphics::Gdi::{
    BITMAPINFO, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, GetDC, ReleaseDC, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
use ::windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use ::windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GetClassNameW,
    GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, GetWindowTextW, HMENU, HWND_TOPMOST,
    IsWindowVisible, LoadIconW, PostMessageW, RegisterClassExW, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WindowFromPoint,
};
use ::windows::core::PCWSTR;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};

const CLASS_NAME: &str = "OpenSkydiveConsentOverlay";
const TRAY_ID: u32 = 1;
const TRAY_MESSAGE: u32 = 0x0400 + 1;
const CARD_WIDTH: i32 = 420;
const CARD_HEIGHT: i32 = 96;
const CARD_MARGIN: i32 = 32;

/// Request sent to the UI thread.
enum UiCommand {
    /// Report what the desktop shows for the live card, without touching input.
    Probe,
    Show {
        summary: Vec<u16>,
        risk: Vec<u16>,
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
/// The inner value is private to this module and can only be minted from a watcher signal.
#[derive(Debug)]
pub struct ConsentReceipt {
    generation: u64,
}

impl ConsentReceipt {
    /// The card generation this approval belongs to.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Layered overlay with a tray icon, driven by a dedicated UI thread.
pub struct WindowsOverlay {
    commands: Sender<UiCommand>,
    replies: Mutex<Receiver<UiReply>>,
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
            .recv()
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

    /// Ask the UI thread what the desktop currently shows for the card window.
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
            .recv()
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
    /// The watcher is armed *after* the card is painted, so no earlier desktop click
    /// can count. Returns `Ok(true)` only when a physical press and release both
    /// landed inside the card bounds before the deadline.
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
        let bounds = self.card_bounds();
        self.send(UiCommand::Show {
            summary: super::display::wide(&card.summary),
            risk: super::display::wide(&card.risk),
            origin_x: bounds.left,
            origin_y: bounds.top,
        })?;

        // The card is painted but still excluded from every capture path, so a frame can
        // never prove it is on screen. Ask the desktop directly and keep the answer: it is
        // the only evidence a caller gets about whether a human could actually see the card.
        let evidence = match self.probe() {
            Ok(evidence) => evidence,
            Err(error) => {
                // Never leave a card on screen that no evidence describes.
                let _ = self.send(UiCommand::Hide);
                return Err(error);
            }
        };
        *self
            .last_evidence
            .lock()
            .expect("consent evidence mutex poisoned") = Some(evidence);

        // Arm only now: any prior physical click is discarded by arm_consent.
        let generation = watcher.arm_consent(bounds, card.expires_at_mono_ms);
        let approval = loop {
            if let Some(signal) = watcher.take_consent(generation) {
                break Some(signal);
            }
            if super::mono_ms() >= card.expires_at_mono_ms {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        watcher.disarm_consent();
        let _ = self.send(UiCommand::Hide);

        match approval {
            Some(signal) => {
                let receipt = ConsentReceipt {
                    generation: signal.generation(),
                };
                self.approve_with_receipt(&receipt)
            }
            None => Err(SkydiveError::new(
                ErrorCode::ConfirmRequired,
                "no physical approval inside the card was observed; automation stays paused",
            )),
        }
    }

    /// Physical card bounds in screen pixels, matching where the card is painted.
    fn card_bounds(&self) -> CardBounds {
        CardBounds {
            left: CARD_MARGIN,
            top: CARD_MARGIN,
            right: CARD_MARGIN + CARD_WIDTH,
            bottom: CARD_MARGIN + CARD_HEIGHT,
        }
    }

    /// Approve driving using a receipt. A caller-forged value cannot reach here:
    /// `ConsentReceipt` has no public constructor.
    fn approve_with_receipt(&self, receipt: &ConsentReceipt) -> Result<bool> {
        if receipt.generation() == 0 {
            return Err(SkydiveError::new(
                ErrorCode::ConfirmDenied,
                "consent must come from physical input",
            ));
        }
        self.gate
            .approve_drive_from_overlay(InputOrigin::Human, true)?;
        Ok(true)
    }
}

impl OverlaySurface for WindowsOverlay {
    /// Showing a confirmation requires a physical decision, so this fails closed
    /// rather than returning a forgeable boolean.
    fn show_confirmation(&self, card: &OverlayCard) -> Result<bool> {
        let bounds = self.card_bounds();
        self.send(UiCommand::Show {
            summary: super::display::wide(&card.summary),
            risk: super::display::wide(&card.risk),
            origin_x: bounds.left,
            origin_y: bounds.top,
        })?;
        Err(SkydiveError::new(
            ErrorCode::ConfirmRequired,
            "confirmation must be resolved through the physical-consent path",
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
        // Commands are drained without blocking the message pump for long.
        match commands.recv() {
            Ok(UiCommand::Show {
                summary,
                risk,
                origin_x,
                origin_y,
            }) => {
                let outcome = paint(created, &summary, &risk, origin_x, origin_y);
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
                let _ = unsafe {
                    ShowWindow(created, ::windows::Win32::UI::WindowsAndMessaging::SW_HIDE)
                };
                let _ = replies.send(UiReply {
                    ok: true,
                    detail: String::new(),
                });
            }
            Ok(UiCommand::Shutdown) | Err(_) => break,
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
    let center = ::windows::Win32::Foundation::POINT {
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
    let tip = super::display::wide("Open Skydive: drive paused");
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

fn paint(
    hwnd: HWND,
    summary: &[u16],
    risk: &[u16],
    origin_x: i32,
    origin_y: i32,
) -> std::result::Result<(), String> {
    // SAFETY: painting the layered window this thread owns through a CPU-backed DIB.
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
        // Draw the summary and risk lines so the human can read what they approve.
        let mut summary_text = summary.to_vec();
        let mut risk_text = risk.to_vec();
        SetBkMode(memory, TRANSPARENT);
        SetTextColor(memory, COLORREF(0x00F0_F0F0));
        let mut summary_rect = RECT {
            left: 16,
            top: 14,
            right: CARD_WIDTH - 16,
            bottom: 50,
        };
        DrawTextW(
            memory,
            &mut summary_text,
            &mut summary_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        SetTextColor(memory, COLORREF(0x0066_C8FF));
        let mut risk_rect = RECT {
            left: 16,
            top: 52,
            right: CARD_WIDTH - 16,
            bottom: 84,
        };
        DrawTextW(
            memory,
            &mut risk_text,
            &mut risk_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        let blend = ::windows::Win32::Graphics::Gdi::BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: 235,
            AlphaFormat: 1,
        };
        let dst = ::windows::Win32::Foundation::POINT {
            x: origin_x,
            y: origin_y,
        };
        let size = ::windows::Win32::Foundation::SIZE {
            cx: CARD_WIDTH,
            cy: CARD_HEIGHT,
        };
        let src = ::windows::Win32::Foundation::POINT { x: 0, y: 0 };
        let result = UpdateLayeredWindow(
            hwnd,
            screen,
            Some(&dst),
            Some(&size),
            memory,
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
        .map_err(|e| format!("layered update failed: {e}"));
        SelectObject(memory, previous);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(memory);
        let _ = ReleaseDC(HWND::default(), screen);
        result?;
    }
    // SAFETY: showing the window this thread owns without activation.
    let _ = unsafe {
        ShowWindow(
            hwnd,
            ::windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
        )
    };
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

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // The overlay never takes focus; every message falls through to the default handler.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[allow(dead_code)]
fn _post_message_probe(hwnd: HWND) {
    // SAFETY: posting a message to a window owned by the calling thread.
    let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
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
}
