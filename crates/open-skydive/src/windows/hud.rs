//! Runtime HUD. All HWNDs and GDI resources belong to one UI thread.
//!
//! The aurora band is drawn into Win32 layered windows on the CPU: one pre-rendered
//! colour ring per display is shifted along the screen perimeter for the flow, the
//! outer glow is a pre-blurred profile, and only the pixels that changed are
//! recomputed. Border, shadow and AI pointer windows are click-through; only the
//! island accepts input, and only inside the painted pill.
use crate::{
    render::{Canvas, blurred_pill_mask},
    security::Gate,
    types::{ErrorCode, Result, SkydiveError},
    visual::{
        ACCENT_HI, BORDER_DEPTH, BUTTON_DARK, BUTTON_INK, CYAN, Circle, HudState, INK,
        ISLAND_ALPHA, ISLAND_BOTTOM, ISLAND_EDGE, ISLAND_MARGIN, ISLAND_TOP, LUT_LEN, Layout, Mode,
        Motion, Rect, Rgb, STOP_TEXT, TEXT, Transform, border_interval_ms, border_lut, control_at,
        flow_offset, island_interval_ms, mix, motion_between, pill_contains, pointer_interval_ms,
        state_color, state_word, strip_profile, transition_ms, word_color,
    },
};
use ::windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::PCWSTR,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

/// What the window procedure needs to hit-test a click: the layout, the pose the
/// renderer used for the current frame, and the island window origin.
struct HitTarget {
    layout: Layout,
    transform: Transform,
    origin: (i32, i32),
}

thread_local! {
    static UI_GATE: RefCell<Option<Gate>> = const { RefCell::new(None) };
    static UI_HIT: RefCell<Option<HitTarget>> = const { RefCell::new(None) };
}

const CLASS: &str = "OpenSkydiveRuntimeHud";
/// AI pointer layer edge, in physical pixels.
const POINTER_SIZE: usize = 180;
/// Where the arrow tip sits inside the pointer layer.
const POINTER_TIP: (f32, f32) = (90.0, 90.0);
/// Font face for the island; it carries the CJK glyphs the state words need.
const FONT_FACE: &str = "Microsoft YaHei UI";
/// Tick of the UI loop; every layer decides for itself whether it is due.
const TICK_MS: u64 = 16;

enum Request {
    Update(Value),
    Capture(bool),
    /// Show the effect on this display only, moving it off every other display.
    Target(String),
    /// The agent's takeover state, which decides whether the effect is on screen.
    Takeover(crate::takeover::TakeoverState),
    Probe,
    Shutdown,
}
struct Command {
    request: Request,
    reply: Sender<Result<Value>>,
}
pub struct RuntimeHud {
    tx: Sender<Command>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
impl RuntimeHud {
    pub fn create(gate: Gate) -> Result<Self> {
        Self::create_with_takeover(gate, crate::takeover::TakeoverState::Idle, None)
    }

    /// Create the HUD with the agent's takeover state and target already known.
    ///
    /// A HUD that starts without the takeover state draws the session's own state,
    /// which would revive an effect the agent already ended. The state therefore has
    /// to be known before the first frame is drawn, not pushed afterwards.
    ///
    /// The target display is known for the same reason: a HUD that starts on the
    /// wrong display paints its band on every display until it is told otherwise.
    pub fn create_with_takeover(
        gate: Gate,
        takeover: crate::takeover::TakeoverState,
        target: Option<&str>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let target = target.map(str::to_owned);
        let thread = std::thread::Builder::new()
            .name("skydive-runtime-hud".into())
            .spawn(move || run(gate, rx, ready_tx, takeover, target.as_deref()))
            .map_err(|e| unavailable(e.to_string()))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                tx,
                thread: Mutex::new(Some(thread)),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(unavailable("HUD initialization timed out")),
        }
    }
    fn request(&self, request: Request) -> Result<Value> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .send(Command { request, reply })
            .map_err(|_| unavailable("HUD thread stopped"))?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| unavailable("HUD command timed out"))?
    }
    pub fn update(&self, args: &Value) -> Result<Value> {
        self.request(Request::Update(args.clone()))
    }
    pub fn include_capture(&self, include: bool) -> Result<()> {
        self.request(Request::Capture(include)).map(|_| ())
    }
    /// Move the whole effect to `display_id`. Every other display is cleared at once.
    pub fn target(&self, display_id: &str) -> Result<Value> {
        self.request(Request::Target(display_id.to_owned()))
    }
    /// Tell the HUD where the agent's takeover is in its lifecycle.
    pub fn takeover(&self, state: crate::takeover::TakeoverState) -> Result<Value> {
        self.request(Request::Takeover(state))
    }
    pub fn diagnostics(&self) -> Result<Value> {
        self.request(Request::Probe)
    }
}
impl Drop for RuntimeHud {
    fn drop(&mut self) {
        let (reply, _) = mpsc::channel();
        let _ = self.tx.send(Command {
            request: Request::Shutdown,
            reply,
        });
        if let Some(thread) = self.thread.lock().expect("HUD thread mutex").take() {
            let _ = thread.join();
        }
    }
}
fn unavailable(message: impl Into<String>) -> SkydiveError {
    SkydiveError::new(ErrorCode::PathUnavailable, message)
}

/// What one island button press does to the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlEffect {
    None,
    Pause,
    Resume,
    Terminate,
}

/// Classify a click from the extra info carried by its message.
///
/// This is the watcher's criterion applied to the island: the injected bit of the
/// message extra info, or the injector's own tag. `LLMHF_INJECTED` and the watcher's
/// `MSLLHF_INJECTED` are the same bit, so both paths read one event the same way.
fn click_is_injected(extra_info: usize) -> bool {
    extra_info & LLMHF_INJECTED as usize != 0 || super::inject::is_injected_tag(extra_info)
}

/// The screen point of a click the island received in window-local coordinates.
///
/// The low-level hook reports physical screen coordinates, so the island must compare
/// in the same space: the window origin plus the local point. Comparing a local point
/// against the hook's screen point would never match, and an untagged injected click
/// would slip through to the button.
fn island_screen_point(origin: (i32, i32), local: (i32, i32)) -> (i32, i32) {
    (origin.0 + local.0, origin.1 + local.1)
}

/// How long the hook's verdict on a click stays usable for that click.
///
/// The hook sees the event before the island window procedure does, and the island
/// pumps its queue every tick, so the verdict is consumed within a few milliseconds.
/// The window is wide enough for that and narrow enough that a later human click is
/// never judged by an older injected event.
const HOOK_VERDICT_WINDOW_MS: u64 = 250;

/// Classify one island click, using the hook's verdict on that same event.
///
/// The window procedure cannot see the hook's injected flag: for an untagged injected
/// event `GetMessageExtraInfo` reports zero. So the island takes the hook's verdict
/// for the same point at the same moment, and falls back to the message's own extra
/// info when there is none.
fn island_click_injected(
    extra_info: usize,
    point: (i32, i32),
    now_mono_ms: u64,
    hook: Option<super::watcher::LeftEvent>,
) -> bool {
    if let Some(event) = hook
        && (event.x, event.y) == point
        && now_mono_ms.saturating_sub(event.at_mono_ms) <= HOOK_VERDICT_WINDOW_MS
    {
        return event.injected;
    }
    click_is_injected(extra_info)
}

/// Decide what a click on an island button does.
///
/// An injected click never acts: the agent drives the pointer itself, so a click it
/// injects into the pause or stop button would otherwise pause or terminate its own
/// session. A human click acts exactly as before.
fn control_effect(action: Option<&str>, injected: bool, state: &str) -> ControlEffect {
    if injected {
        return ControlEffect::None;
    }
    match action {
        Some("pause") if state == "PAUSED" => ControlEffect::Resume,
        Some("pause") => ControlEffect::Pause,
        Some("terminate") => ControlEffect::Terminate,
        _ => ControlEffect::None,
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Only the island is tagged. Border, shadow and pointer windows never intercept input.
    if unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } != 1 {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    if msg == WM_NCHITTEST {
        // Outside the painted pill the island must not swallow the user's click.
        let x = (l.0 & 0xFFFF) as i16 as i32;
        let y = ((l.0 >> 16) & 0xFFFF) as i16 as i32;
        let inside = UI_HIT.with(|slot| {
            slot.borrow().as_ref().is_some_and(|hit| {
                pill_contains(
                    &hit.layout,
                    &hit.transform,
                    x - hit.origin.0,
                    y - hit.origin.1,
                )
            })
        });
        return LRESULT(if inside {
            HTCLIENT as isize
        } else {
            HTTRANSPARENT as isize
        });
    }
    if msg == WM_LBUTTONUP {
        let x = (l.0 as u16) as i16 as i32;
        let y = ((l.0 >> 16) as u16) as i16 as i32;
        let target = UI_HIT.with(|slot| {
            slot.borrow().as_ref().map(|hit| {
                (
                    control_at(&hit.layout, &hit.transform, x, y),
                    island_screen_point(hit.origin, (x, y)),
                )
            })
        });
        let Some((action, screen)) = target else {
            return LRESULT(0);
        };
        // SAFETY: reading the extra info of the message this procedure is handling.
        let extra_info = unsafe { GetMessageExtraInfo() }.0 as usize;
        let injected = island_click_injected(
            extra_info,
            screen,
            super::mono_ms(),
            super::watcher::last_left_event(),
        );
        let effect = UI_GATE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|gate| control_effect(action, injected, &gate.status().state))
        });
        if let Some(effect) = effect {
            UI_GATE.with(|slot| {
                if let Some(gate) = slot.borrow().as_ref() {
                    match effect {
                        ControlEffect::Pause => gate.pause_at("hud_pause", super::mono_ms()),
                        ControlEffect::Resume => {
                            let _ = gate.resume();
                        }
                        ControlEffect::Terminate => {
                            gate.terminate_at("hud_terminate", super::mono_ms());
                        }
                        ControlEffect::None => return,
                    }
                    super::inject::release_held_from_hook();
                }
            });
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

struct Layer {
    hwnd: HWND,
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    rect: RECT,
    shown: bool,
}
impl Layer {
    fn new(rect: RECT, interactive: bool) -> Result<Self> {
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width <= 0 || height <= 0 {
            return Err(unavailable("HUD layer has no area"));
        }
        let class = super::display::wide(CLASS);
        // SAFETY: every object is created and destroyed on this UI thread.
        unsafe {
            let instance = GetModuleHandleW(None).map_err(|e| unavailable(e.to_string()))?;
            let desc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&desc);
            let ex = WS_EX_LAYERED
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | if interactive {
                    WINDOW_EX_STYLE(0)
                } else {
                    WS_EX_TRANSPARENT
                };
            let title = super::display::wide(if interactive {
                "Open Skydive - agent status"
            } else {
                "Open Skydive - visual indicator"
            });
            let hwnd = CreateWindowExW(
                ex,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                rect.left,
                rect.top,
                width,
                height,
                HWND::default(),
                HMENU::default(),
                instance,
                None,
            )
            .map_err(|e| unavailable(e.to_string()))?;
            if interactive {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
            }
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                let _ = DestroyWindow(hwnd);
                return Err(unavailable(format!(
                    "HUD capture exclusion unavailable: {e}"
                )));
            }
            let screen = GetDC(HWND::default());
            let memory = CreateCompatibleDC(screen);
            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(v) => v,
                Err(e) => {
                    let _ = DeleteDC(memory);
                    let _ = ReleaseDC(HWND::default(), screen);
                    let _ = DestroyWindow(hwnd);
                    return Err(unavailable(e.to_string()));
                }
            };
            let previous = SelectObject(memory, bitmap);
            Ok(Self {
                hwnd,
                screen,
                memory,
                bitmap,
                previous,
                bits: bits as *mut u8,
                rect,
                shown: false,
            })
        }
    }
    fn width(&self) -> i32 {
        self.rect.right - self.rect.left
    }
    fn height(&self) -> i32 {
        self.rect.bottom - self.rect.top
    }
    fn origin(&self) -> (i32, i32) {
        (self.rect.left, self.rect.top)
    }
    /// Copy the canvas into the layered window. The window is raised only when it
    /// first appears, so the creation order keeps the island above the band and the
    /// pointer above both.
    fn present(&mut self, canvas: &Canvas) -> Result<()> {
        self.present_region(canvas, None)
    }

    /// Copy only `dirty` (x, y, w, h) of the canvas into the DIB, in window-local
    /// pixels, then submit the whole window from the DIB origin.
    ///
    /// A steady island repaints only its breathing dot, so copying the entire canvas
    /// would move the whole window for a few dozen changed pixels. The window is always
    /// submitted at its full geometry and from the DIB origin, which is what
    /// `UpdateLayeredWindow` requires to actually update anything. The region is
    /// clamped to the window, so an out-of-range region can never read past the DIB.
    fn present_region(
        &mut self,
        canvas: &Canvas,
        dirty: Option<(i32, i32, i32, i32)>,
    ) -> Result<()> {
        let full = (self.width() * self.height() * 4) as usize;
        if canvas.data.len() != full {
            return Err(unavailable("HUD layer size changed under the canvas"));
        }
        // The window keeps its full geometry and the source starts at the DIB origin;
        // see `present_geometry` for why both are required. `dirty` only limits which
        // pixels are copied into the DIB, which leaves the previous frame intact
        // everywhere else.
        let (point, size, src) = present_geometry(&self.rect, dirty);
        let (rx, ry, rw, rh) = match dirty {
            Some((x, y, w, h)) => {
                let x0 = x.clamp(0, self.width());
                let y0 = y.clamp(0, self.height());
                let x1 = (x + w).clamp(0, self.width());
                let y1 = (y + h).clamp(0, self.height());
                (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
            }
            None => (0, 0, self.width(), self.height()),
        };
        if rw <= 0 || rh <= 0 {
            return Ok(());
        }
        let _ = src;
        let stride = self.width() as usize * 4;
        let row = rw as usize * 4;
        let blend = BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1,
        };
        // SAFETY: all handles live on this thread; every row copied lies inside the DIB,
        // because the region was clamped to the window above.
        unsafe {
            for line in 0..rh as usize {
                let from = (ry as usize + line) * stride + rx as usize * 4;
                let to = from;
                std::ptr::copy_nonoverlapping(
                    canvas.data.as_ptr().add(from),
                    self.bits.add(to),
                    row,
                );
            }
            UpdateLayeredWindow(
                self.hwnd,
                self.screen,
                Some(&point),
                Some(&size),
                self.memory,
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .map_err(|e| unavailable(e.to_string()))?;
            if !self.shown {
                // Show only. Raising to the topmost band here would reorder the layers
                // every time one reappears, so the stacking is fixed once at creation.
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.shown = true;
            }
        }
        Ok(())
    }
    /// Put this layer at the top of the topmost band without moving or showing it.
    fn raise(&self) {
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
        };
    }
    /// True when this window sits above `other` in the window stack.
    fn is_above(&self, other: &Layer) -> bool {
        // SAFETY: walking the window stack of live windows; every handle comes from
        // the system and is only read.
        unsafe {
            let mut next = GetWindow(self.hwnd, GW_HWNDNEXT).unwrap_or_default();
            while !next.is_invalid() {
                if next == other.hwnd {
                    return true;
                }
                if GetWindowLongW(next, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0 {
                    // Left the topmost band without meeting the other window.
                    return false;
                }
                next = GetWindow(next, GW_HWNDNEXT).unwrap_or_default();
            }
        }
        false
    }
    fn hide(&mut self) {
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        self.shown = false;
    }
    fn affinity(&self, include: bool) -> Result<()> {
        unsafe {
            SetWindowDisplayAffinity(
                self.hwnd,
                if include {
                    WDA_NONE
                } else {
                    WDA_EXCLUDEFROMCAPTURE
                },
            )
        }
        .map_err(|e| unavailable(e.to_string()))
    }
}
impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.memory, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.memory);
            let _ = ReleaseDC(HWND::default(), self.screen);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

/// The four band strips of one display, as `[top, bottom, left, right]`.
///
/// Pure, so the multi-display tests can check the geometry of a second screen
/// without attaching one. Each strip is clamped to its own display, so a display
/// narrower or shorter than the band depth still gets a valid rectangle.
fn strip_areas(display: &RECT) -> [(Edge, RECT); 4] {
    let depth = BORDER_DEPTH;
    let side_top = display.top + depth.min((display.bottom - display.top).max(0));
    let side_bottom = display.bottom - depth.min((display.bottom - display.top).max(0));
    [
        (
            Edge::Top,
            rect(
                display.left,
                display.top,
                display.right,
                display.top + depth.min((display.bottom - display.top).max(0)),
            ),
        ),
        (
            Edge::Bottom,
            rect(
                display.left,
                display.bottom - depth.min((display.bottom - display.top).max(0)),
                display.right,
                display.bottom,
            ),
        ),
        (
            Edge::Left,
            rect(
                display.left,
                side_top,
                display.left + depth.min((display.right - display.left).max(0)),
                side_bottom,
            ),
        ),
        (
            Edge::Right,
            rect(
                display.right - depth.min((display.right - display.left).max(0)),
                side_top,
                display.right,
                side_bottom,
            ),
        ),
    ]
}

/// The four band strips of one display, when it is the takeover target.
///
/// Pure, so a target switch can be checked without a second monitor attached. Only
/// the target display is drawn: every other display gets nothing.
fn target_strips(display: &RECT) -> [(Edge, RECT); 4] {
    strip_areas(display)
}

/// True when a physical screen point lies inside this display.
///
/// The right and bottom edges are exclusive, so a point on a shared edge belongs to
/// exactly one display and a point in a gap between displays belongs to none.
fn point_on_display(display: &RECT, point: (i32, i32)) -> bool {
    point.0 >= display.left
        && point.0 < display.right
        && point.1 >= display.top
        && point.1 < display.bottom
}

/// The state an update would produce, refused before it is committed.
///
/// Every check runs against a candidate; the caller commits only when this returns
/// `Ok`. Checking after committing would leave a rejected pointer point in the live
/// state, and every later update would then be refused for a reason the caller can no
/// longer see.
fn validated_state(current: &HudState, args: &Value, target: &RECT) -> Result<HudState> {
    let mut candidate = current.clone();
    candidate.update(args)?;
    if let Some(point) = candidate.pointer
        && !point_on_display(target, point)
    {
        return Err(SkydiveError::new(
            ErrorCode::InvalidRequest,
            "the AI pointer point is not on the display this takeover drives",
        ));
    }
    Ok(candidate)
}

/// The geometry one present submits to `UpdateLayeredWindow`.
///
/// Two constraints, both measured on this machine:
///
/// 1. `pptDst` and `psize` redefine the whole window, so they must always be the full
///    window. A dirty-region size here shrinks the window to that region.
/// 2. The source rectangle is `pptSrc` plus `psize`, and the DIB is exactly the window
///    size. A source point inside the window therefore makes the source rectangle
///    overrun the DIB, and `UpdateLayeredWindow` then reports success while updating
///    nothing at all. The source must start at the DIB origin.
///
/// `dirty` only limits which rows the caller copies into the DIB; the previous frame
/// stays intact everywhere else, so a steady frame still saves the copy.
fn present_geometry(window: &RECT, _dirty: Option<(i32, i32, i32, i32)>) -> (POINT, SIZE, POINT) {
    (
        POINT {
            x: window.left,
            y: window.top,
        },
        SIZE {
            cx: window.right - window.left,
            cy: window.bottom - window.top,
        },
        POINT { x: 0, y: 0 },
    )
}

/// Where the island window sits on the display it is placed on.
///
/// Pure, so the placement can be checked for any display rectangle and any DPI
/// scale. The island is centred horizontally and sits below the band on its own
/// display, whatever that display's origin on the virtual desktop is.
fn island_rect(display: &RECT, layout: &Layout) -> RECT {
    let margin = (ISLAND_MARGIN * layout.scale).round() as i32;
    let pill_x = display.left + ((display.right - display.left) - layout.pill.w) / 2;
    let pill_y = display.top + (24.0 * layout.scale).round() as i32;
    rect(
        pill_x - margin,
        pill_y - margin,
        pill_x - margin + layout.window.w,
        pill_y - margin + layout.window.h,
    )
}

fn premultiply(color: Rgb, alpha: u8) -> [u8; 4] {
    let k = u32::from(alpha);
    let f = |v: u8| ((u32::from(v) * k + 127) / 255) as u8;
    [f(color.2), f(color.1), f(color.0), alpha]
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Quantised pose; two poses with the same key render identically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PoseKey([u16; 13]);
/// Quantise a 0..1 quantity.
fn quantize(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * 4096.0).round() as u16
}
/// Quantise a signed pixel quantity; the range must cover the whole travel, or a
/// moving part would stop repainting once it left the range.
fn quantize_px(v: f32) -> u16 {
    ((v + 256.0) * 128.0).round().clamp(0.0, 65535.0) as u16
}
fn pose_key(m: &Motion) -> PoseKey {
    PoseKey([
        quantize(m.border_alpha),
        quantize(m.border_saturation),
        quantize(m.border_brightness),
        quantize(m.border_tint),
        quantize_px(m.border_inset),
        quantize(m.glow_alpha),
        quantize(m.island_alpha),
        quantize(m.island_scale),
        quantize_px(m.island_dy),
        quantize(m.pointer_alpha),
        quantize(m.pointer_scale),
        quantize(m.paused_mix),
        quantize(m.stop_mix),
    ])
}

/// Antialiased text coverage, rendered once and cached.
/// Font size in pixels and weight; the cache key of a text mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TextStyle {
    px: i32,
    weight: i32,
}

struct TextRenderer {
    masks: HashMap<(String, usize, usize, TextStyle), Vec<u8>>,
}
impl TextRenderer {
    fn new() -> Self {
        Self {
            masks: HashMap::new(),
        }
    }
    /// Coverage of `text` inside a `w` x `h` box, one byte per pixel.
    fn mask(&mut self, text: &str, w: usize, h: usize, px: i32, weight: i32) -> &[u8] {
        let key = (text.to_owned(), w, h, TextStyle { px, weight });
        if !self.masks.contains_key(&key) {
            let mask = render_text_mask(text, w, h, px, weight);
            self.masks.insert(key.clone(), mask);
        }
        self.masks.get(&key).expect("mask was just inserted")
    }
    fn draw(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        at: Rect,
        font: TextStyle,
        color: Rgb,
        alpha: u8,
    ) {
        if alpha == 0 || at.w <= 0 || at.h <= 0 || text.is_empty() {
            return;
        }
        let (w, h) = (at.w as usize, at.h as usize);
        let mask = self.mask(text, w, h, font.px, font.weight);
        canvas.blend_mask(
            mask,
            w,
            (at.x.max(0) as usize, at.y.max(0) as usize),
            color,
            alpha,
        );
    }
}

fn render_text_mask(text: &str, w: usize, h: usize, px: i32, weight: i32) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    if w == 0 || h == 0 || text.is_empty() {
        return out;
    }
    let mut wide_text = super::display::wide(text);
    let face = super::display::wide(FONT_FACE);
    // SAFETY: a private DC and DIB, both destroyed before this function returns.
    unsafe {
        let screen = GetDC(HWND::default());
        let dc = CreateCompatibleDC(screen);
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w as i32;
        info.bmiHeader.biHeight = -(h as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let Ok(bitmap) = bitmap else {
            let _ = DeleteDC(dc);
            let _ = ReleaseDC(HWND::default(), screen);
            return out;
        };
        let previous = SelectObject(dc, bitmap);
        let font = CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(face.as_ptr()),
        );
        let previous_font = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        let mut box_ = rect(0, 0, w as i32, h as i32);
        let _ = DrawTextW(
            dc,
            &mut wide_text,
            &mut box_,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let pixels = std::slice::from_raw_parts(bits as *const u8, w * h * 4);
        for (i, slot) in out.iter_mut().enumerate() {
            // White on an untouched black DIB: the red channel is the coverage.
            *slot = pixels[i * 4 + 2];
        }
        SelectObject(dc, previous_font);
        let _ = DeleteObject(font);
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(dc);
        let _ = ReleaseDC(HWND::default(), screen);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

struct Strip {
    layer: Layer,
    canvas: Canvas,
    edge: Edge,
    display: RECT,
    corners: Vec<CornerCell>,
}

/// One pre-rendered lap of the band around a display, in premultiplied BGRA.
///
/// The flow is a phase shift along this ring, so a steady frame costs a row copy
/// instead of per-pixel shading.
struct Ring {
    display: RECT,
    perimeter: usize,
    depth: usize,
    /// `[depth][perimeter]`, perimeter in clockwise order.
    rows: Vec<u8>,
    /// `[depth][perimeter]`, perimeter in counter-clockwise order.
    rows_reversed: Vec<u8>,
    /// `[perimeter][depth]`, depth ascending from the screen edge.
    columns: Vec<u8>,
    /// `[perimeter][depth]`, depth descending, for the edge whose rows run outwards.
    columns_reversed: Vec<u8>,
    lut: Vec<Rgb>,
    profile: Vec<u8>,
    key: Option<PoseKey>,
}
impl Ring {
    fn new(display: RECT) -> Self {
        let width = display.right - display.left;
        let height = display.bottom - display.top;
        let perimeter = (2 * (width + height)).max(1) as usize;
        let depth = BORDER_DEPTH as usize;
        let bytes = perimeter * depth * 4;
        Self {
            display,
            perimeter,
            depth,
            rows: vec![0; bytes],
            rows_reversed: vec![0; bytes],
            columns: vec![0; bytes],
            columns_reversed: vec![0; bytes],
            lut: Vec::new(),
            profile: Vec::new(),
            key: None,
        }
    }
    fn ensure(&mut self, key: PoseKey, pose: &Motion) {
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.lut = border_lut(
            pose.border_saturation,
            pose.border_brightness,
            pose.border_tint,
        );
        self.profile = strip_profile(pose.border_brightness, pose.border_alpha, pose.border_inset);
        let (perimeter, depth) = (self.perimeter, self.depth);
        for pos in 0..perimeter {
            let color = self.lut[pos * LUT_LEN / perimeter];
            let column = pos * depth * 4;
            for d in 0..depth {
                let px = premultiply(color, self.profile[d]);
                let forward = (d * perimeter + pos) * 4;
                let backward = (d * perimeter + (perimeter - 1 - pos)) * 4;
                self.rows[forward..forward + 4].copy_from_slice(&px);
                self.rows_reversed[backward..backward + 4].copy_from_slice(&px);
                self.columns[column + d * 4..column + d * 4 + 4].copy_from_slice(&px);
                let flipped = column + (depth - 1 - d) * 4;
                self.columns_reversed[flipped..flipped + 4].copy_from_slice(&px);
            }
        }
    }
    fn row(&self, depth: usize, reversed: bool) -> &[u8] {
        let start = depth.min(self.depth - 1) * self.perimeter * 4;
        let source = if reversed {
            &self.rows_reversed
        } else {
            &self.rows
        };
        &source[start..start + self.perimeter * 4]
    }
    fn column(&self, pos: usize, reversed: bool) -> &[u8] {
        let start = (pos % self.perimeter) * self.depth * 4;
        let source = if reversed {
            &self.columns_reversed
        } else {
            &self.columns
        };
        &source[start..start + self.depth * 4]
    }
    fn index(&self, pos: i64) -> usize {
        (pos.rem_euclid(self.perimeter as i64) as usize * LUT_LEN) / self.perimeter
    }
    /// Colour of the band at one perimeter position, straight RGB.
    fn color_at(&self, pos: i64) -> Rgb {
        self.lut[self.index(pos)]
    }
}

/// Copy `run` pixels of one ring row into `dst`, wrapping at the perimeter.
fn copy_run(dst: &mut [u8], row: &[u8], start: usize, run: usize, perimeter: usize) {
    if run == 0 || perimeter == 0 {
        return;
    }
    let mut written = 0;
    let mut at = start % perimeter;
    while written < run {
        let take = (run - written).min(perimeter - at);
        dst[written * 4..(written + take) * 4].copy_from_slice(&row[at * 4..(at + take) * 4]);
        written += take;
        at = 0;
    }
}

/// One corner pixel, resolved once: where it lands in the strip, how deep it sits, and
/// which two perimeter positions it blends. The nearest edge wins and the two nearest
/// edges cross-fade, so the band turns the corner without a seam.
struct CornerCell {
    at: usize,
    depth: usize,
    near: i64,
    far: i64,
    weight: f32,
}

/// Pre-resolve every corner pixel of one horizontal strip.
fn corner_cells(
    display: &RECT,
    origin: (i32, i32),
    width: usize,
    height: usize,
) -> Vec<CornerCell> {
    let depth = BORDER_DEPTH as usize;
    let dw = i64::from(display.right - display.left);
    let dh = i64::from(display.bottom - display.top);
    let mut cells = Vec::with_capacity(2 * depth * depth);
    for cy in 0..depth.min(height) {
        for cx in (0..depth.min(width)).chain(width.saturating_sub(depth)..width) {
            let sx = origin.0 + cx as i32;
            let sy = origin.1 + cy as i32;
            let dl = i64::from(sx - display.left);
            let dr = i64::from(display.right - 1 - sx);
            let dt = i64::from(sy - display.top);
            let db = i64::from(display.bottom - 1 - sy);
            let d = dl.min(dr).min(dt).min(db);
            if d < 0 || d >= i64::from(BORDER_DEPTH) {
                continue;
            }
            let mut candidates = [
                (dt, dl),
                (dr, dw + dt),
                (db, dw + dh + dr),
                (dl, 2 * dw + dh + db),
            ];
            candidates.sort_by_key(|c| c.0);
            let (d0, p0) = candidates[0];
            let (d1, p1) = candidates[1];
            let u = ((d1 - d0) as f32 / 8.0).clamp(0.0, 1.0);
            cells.push(CornerCell {
                at: (cy * width + cx) * 4,
                depth: d as usize,
                near: p0,
                far: p1,
                weight: smoothstep(0.5 + 0.5 * u),
            });
        }
    }
    cells
}

/// The corner cells of one strip on `display`.
///
/// The corners are measured from the whole display, never from the strip: the
/// strip says where the pixels are, the display says what the geometry refers to.
/// Both the creation path and the target switch build them this way, so the two
/// paths cannot drift apart.
fn strip_corner_cells(
    display: &RECT,
    strip: &RECT,
    width: usize,
    height: usize,
) -> Vec<CornerCell> {
    corner_cells(display, (strip.left, strip.top), width, height)
}

fn draw_strip(strip: &mut Strip, ring: &Ring, flow: i64) {
    let depth = BORDER_DEPTH as usize;
    let display = strip.display;
    let dw = i64::from(display.right - display.left);
    let dh = i64::from(display.bottom - display.top);
    let perimeter = ring.perimeter;
    let origin = strip.layer.origin();
    let canvas = &mut strip.canvas;
    let (w, h) = (canvas.width, canvas.height);
    match strip.edge {
        Edge::Top | Edge::Bottom => {
            let top = strip.edge == Edge::Top;
            let run = w.saturating_sub(2 * depth);
            let along0 = i64::from(origin.0 - display.left);
            for r in 0..h {
                let d = if top { r } else { depth - 1 - r };
                let row = ring.row(d.min(depth - 1), !top);
                // The bottom edge walks the perimeter backwards, which is exactly the
                // counter-clockwise row read forwards.
                let first = if top {
                    along0 + depth as i64 + flow
                } else {
                    dw + dh + (dw - 1 - along0 - depth as i64) + flow
                };
                let start = first.rem_euclid(perimeter as i64) as usize;
                let start = if top {
                    start
                } else {
                    (perimeter - 1 - start) % perimeter
                };
                let row_start = r * w * 4 + depth * 4;
                let dst = &mut canvas.data[row_start..row_start + run * 4];
                copy_run(dst, row, start, run, perimeter);
            }
            for cell in &strip.corners {
                let alpha = ring.profile[cell.depth];
                let px = if alpha == 0 {
                    [0; 4]
                } else {
                    let color = mix(
                        ring.color_at(cell.far + flow),
                        ring.color_at(cell.near + flow),
                        cell.weight,
                    );
                    premultiply(color, alpha)
                };
                canvas.data[cell.at..cell.at + 4].copy_from_slice(&px);
            }
        }
        Edge::Left | Edge::Right => {
            let left = strip.edge == Edge::Left;
            let span = depth.min(w) * 4;
            for r in 0..h {
                let along = i64::from(origin.1 + r as i32 - display.top);
                let pos = if left {
                    (2 * dw + dh + (dh - 1 - along) + flow).rem_euclid(perimeter as i64) as usize
                } else {
                    (dw + along + flow).rem_euclid(perimeter as i64) as usize
                };
                let row_start = r * w * 4;
                let dst = &mut canvas.data[row_start..row_start + span];
                // The right edge measures depth from the screen edge, so it reads the
                // pre-flipped column and needs no per-row reversal.
                dst.copy_from_slice(&ring.column(pos, !left)[..span]);
            }
        }
    }
}

/// The AI arrow: a faceted dart with a cyan spine, a dark outline and an AI tag. It
/// is an arrow, never a dot, and it differs from the white system arrow in hue and
/// in silhouette.
fn dart(tip: (f32, f32), s: f32) -> [(f32, f32); 4] {
    [
        tip,
        (tip.0 + 26.0 * s, tip.1 + 12.0 * s),
        (tip.0 + 12.0 * s, tip.1 + 16.0 * s),
        (tip.0 + 6.0 * s, tip.1 + 26.0 * s),
    ]
}

struct Stats {
    started: Instant,
    ticks: u64,
    draw_ns: u128,
    pump_ns: u128,
    border_ns: u128,
    border_present_ns: u128,
    island_ns: u128,
    pointer_ns: u128,
    border: u64,
    island: u64,
    pointer: u64,
}
impl Stats {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            ticks: 0,
            draw_ns: 0,
            pump_ns: 0,
            border_ns: 0,
            border_present_ns: 0,
            island_ns: 0,
            pointer_ns: 0,
            border: 0,
            island: 0,
            pointer: 0,
        }
    }
    fn cpu_percent(&self) -> f64 {
        let elapsed = self.started.elapsed().as_nanos().max(1);
        self.draw_ns as f64 / elapsed as f64 * 100.0
    }
    fn fps(&self, frames: u64) -> f64 {
        frames as f64 / self.started.elapsed().as_secs_f64().max(0.001)
    }
}

struct View {
    strips: Vec<Strip>,
    rings: Vec<Ring>,
    shadow: Layer,
    shadow_canvas: Canvas,
    shadow_mask: Vec<u8>,
    shadow_key: Option<i32>,
    island: Layer,
    island_canvas: Canvas,
    island_base: Canvas,
    base_key: Option<(PoseKey, String, bool)>,
    pointer: Layer,
    pointer_canvas: Canvas,
    layout: Layout,
    text: TextRenderer,
    state: HudState,
    preview: bool,
    mode: Mode,
    pose: Motion,
    transform: Transform,
    transition: Option<(Motion, Mode, u64, Instant)>,
    dirty: bool,
    last_border: Option<Instant>,
    last_island: Option<Instant>,
    last_pointer: Option<Instant>,
    /// The display the effect belongs to. Nothing is drawn on any other display.
    target_display: RECT,
    /// The agent's takeover state; it decides whether the effect is on screen at all.
    takeover: crate::takeover::TakeoverState,
    pointer_pos: (f32, f32),
    pointer_prev: (f32, f32),
    pointer_from: (f32, f32),
    pointer_target: Option<(i32, i32)>,
    pointer_move: Option<(Instant, u64)>,
    trail: f32,
    click_at: Option<Instant>,
    frames: u64,
    include: bool,
    last_error: Option<String>,
    stats: Stats,
}

impl View {
    fn create(takeover: crate::takeover::TakeoverState, target: Option<&str>) -> Result<Self> {
        super::display::set_per_monitor_v2()?;
        let displays = super::display::enumerate()?;
        // The effect belongs to exactly one display. When the agent has named one,
        // that is the display the HUD starts on; otherwise the primary display is
        // the target until the agent says otherwise.
        let chosen = target
            .and_then(|id| displays.iter().find(|d| d.id() == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .unwrap_or(&displays[0]);
        Self::create_for_target(takeover, chosen.physical, chosen.dpi_scale as f32)
    }

    /// Build the view for one target display.
    ///
    /// Only the target display gets band layers, so another display has none at
    /// all and cannot show a frame of the effect.
    fn create_for_target(
        takeover: crate::takeover::TakeoverState,
        target: RECT,
        dpi_scale: f32,
    ) -> Result<Self> {
        let mut strips = Vec::new();
        let mut rings = Vec::new();
        {
            let r = target;
            rings.push(Ring::new(r));
            for (edge, area) in strip_areas(&r) {
                let (w, h) = (
                    (area.right - area.left) as usize,
                    (area.bottom - area.top) as usize,
                );
                strips.push(Strip {
                    layer: Layer::new(area, false)?,
                    canvas: Canvas::new(w, h),
                    edge,
                    display: r,
                    corners: strip_corner_cells(&r, &area, w, h),
                });
            }
        }
        let layout = Layout::new(dpi_scale);
        let island_area = island_rect(&target, &layout);
        let shadow = Layer::new(island_area, false)?;
        let island = Layer::new(island_area, true)?;
        let pointer = Layer::new(rect(0, 0, POINTER_SIZE as i32, POINTER_SIZE as i32), false)?;
        // Stack order, bottom to top: band, shadow, island, pointer. Each raise puts
        // the layer at the top of the topmost band, so calling them in this order
        // leaves the island above its shadow and the pointer above both.
        for strip in &strips {
            strip.layer.raise();
        }
        shadow.raise();
        island.raise();
        pointer.raise();
        let (cw, ch) = (layout.window.w as usize, layout.window.h as usize);
        Ok(Self {
            strips,
            rings,
            shadow,
            shadow_canvas: Canvas::new(cw, ch),
            shadow_mask: blurred_pill_mask(cw, ch, layout.pill, layout.radius, 16.0, 0.0),
            shadow_key: None,
            island,
            island_canvas: Canvas::new(cw, ch),
            island_base: Canvas::new(cw, ch),
            base_key: None,
            pointer,
            pointer_canvas: Canvas::new(POINTER_SIZE, POINTER_SIZE),
            target_display: target,
            takeover,
            layout,
            text: TextRenderer::new(),
            state: HudState::default(),
            preview: false,
            mode: Mode::Hidden,
            pose: crate::visual::steady(Mode::Hidden),
            transform: Transform::identity(),
            transition: None,
            dirty: false,
            last_border: None,
            last_island: None,
            last_pointer: None,
            pointer_pos: (0.0, 0.0),
            pointer_prev: (0.0, 0.0),
            pointer_from: (0.0, 0.0),
            pointer_target: None,
            pointer_move: None,
            trail: 0.0,
            click_at: None,
            frames: 0,
            include: false,
            last_error: None,
            stats: Stats::new(),
        })
    }

    /// Move the whole effect to another display.
    ///
    /// Every strip of the old display is hidden in this call, the island window is
    /// moved onto the new display at that display's own scale, and the pointer is
    /// dropped rather than left floating over a display the agent left. The change is
    /// immediate: after this returns, only the new display carries the effect.
    fn set_target(&mut self, display_id: &str) -> Result<Value> {
        let entry = super::display::entry_for(display_id)?;
        self.set_target_area(entry.physical, entry.dpi_scale as f32)?;
        Ok(json!({"targetDisplay": entry.id()}))
    }

    /// Move the whole effect to another display of a known rectangle and scale.
    ///
    /// The band geometry is measured from the whole display, so this path and the
    /// creation path build their corners the same way.
    fn set_target_area(&mut self, area: RECT, dpi_scale: f32) -> Result<()> {
        let layout = Layout::new(dpi_scale);

        // Old display: nothing may stay behind.
        for strip in &mut self.strips {
            strip.layer.hide();
        }

        // New display: rebuild the band for this display only.
        self.strips.clear();
        self.rings.clear();
        self.rings.push(Ring::new(area));
        for (edge, strip_area) in target_strips(&area) {
            let (w, h) = (
                (strip_area.right - strip_area.left) as usize,
                (strip_area.bottom - strip_area.top) as usize,
            );
            let layer = Layer::new(strip_area, false)?;
            layer.raise();
            self.strips.push(Strip {
                layer,
                canvas: Canvas::new(w, h),
                edge,
                display: area,
                corners: strip_corner_cells(&area, &strip_area, w, h),
            });
        }

        // The island and its shadow move with the band, at the new display's scale.
        let island_area = island_rect(&area, &layout);
        self.shadow = Layer::new(island_area, false)?;
        self.island = Layer::new(island_area, true)?;
        self.shadow.raise();
        self.island.raise();
        self.pointer.raise();
        let (cw, ch) = (layout.window.w as usize, layout.window.h as usize);
        self.layout = layout;
        self.island_canvas = Canvas::new(cw, ch);
        self.island_base = Canvas::new(cw, ch);
        self.shadow_canvas = Canvas::new(cw, ch);
        self.shadow_mask =
            blurred_pill_mask(cw, ch, self.layout.pill, self.layout.radius, 16.0, 0.0);
        self.shadow_key = None;
        self.base_key = None;
        self.target_display = area;

        // The pointer must not appear to be somewhere the agent is not operating.
        self.state.pointer = None;
        self.pointer_target = None;
        self.pointer_move = None;
        self.pointer.hide();
        self.trail = 0.0;
        self.click_at = None;
        self.last_border = None;
        self.last_island = None;
        self.last_pointer = None;
        self.dirty = true;
        Ok(())
    }

    /// Record where the agent's takeover is, and repaint at once.
    fn set_takeover(&mut self, state: crate::takeover::TakeoverState) -> Value {
        self.takeover = state;
        self.dirty = true;
        json!({"takeover": state.as_str()})
    }

    fn layers(&self) -> Vec<&Layer> {
        let mut all: Vec<&Layer> = self.strips.iter().map(|s| &s.layer).collect();
        all.push(&self.shadow);
        all.push(&self.island);
        all.push(&self.pointer);
        all
    }

    fn capture(&mut self, include: bool) -> Result<()> {
        let mut failure = None;
        for strip in &self.strips {
            if let Err(e) = strip.layer.affinity(include) {
                failure = Some(e);
                break;
            }
        }
        if failure.is_none() {
            failure = self
                .shadow
                .affinity(include)
                .err()
                .or_else(|| self.island.affinity(include).err())
                .or_else(|| self.pointer.affinity(include).err());
        }
        if let Some(e) = failure {
            // Restore every layer to the excluded default before reporting.
            for layer in self.layers() {
                let _ = layer.affinity(false);
            }
            self.include = false;
            return Err(e);
        }
        self.include = include;
        Ok(())
    }

    fn hide_all(&mut self) {
        for strip in &mut self.strips {
            strip.layer.hide();
        }
        self.shadow.hide();
        self.island.hide();
        self.pointer.hide();
    }

    fn update(&mut self, args: &Value, gate: &Gate) -> Result<Value> {
        // Validate first, commit second: a refused update must leave the live state
        // exactly as it was.
        let candidate = validated_state(&self.state, args, &self.target_display)?;
        if let Some((x, y)) = candidate.pointer {
            super::display::entry_at_physical(x, y)?;
        }
        self.state = candidate;
        self.preview = true;
        let now = Instant::now();
        if self.state.click {
            self.click_at = Some(now);
        }
        self.dirty = true;
        self.draw(gate, now, true)?;
        Ok(self.probe(gate))
    }

    fn draw(&mut self, gate: &Gate, now: Instant, force: bool) -> Result<()> {
        let started = Instant::now();
        self.stats.ticks += 1;
        self.frames += 1;
        let status = gate.status();
        let target = crate::takeover::takeover_mode(self.takeover, &status.state, self.preview);
        if target != self.mode {
            let from = self.mode;
            self.transition = Some((self.pose, target, transition_ms(from, target), now));
            self.mode = target;
            self.dirty = true;
        }
        if let Some((from, to, total, start)) = self.transition {
            let p = now.duration_since(start).as_millis() as f32 / total.max(1) as f32;
            self.pose = motion_between(&from, to, p);
            self.dirty = true;
            if p >= 1.0 {
                self.transition = None;
            }
        }
        self.transform = Transform::from_motion(&self.pose);
        UI_HIT.with(|slot| {
            *slot.borrow_mut() = Some(HitTarget {
                layout: self.layout.clone(),
                transform: self.transform,
                origin: self.island.origin(),
            });
        });
        let transitioning = self.transition.is_some();

        if self.mode == Mode::Hidden && !transitioning {
            self.hide_all();
            self.stats.draw_ns += started.elapsed().as_nanos();
            return Ok(());
        }

        let dirty = self.dirty || force;
        self.advance_pointer(now);
        let at = Instant::now();
        self.draw_borders(now, dirty, transitioning)?;
        let after_border = Instant::now();
        self.draw_island(now, dirty, transitioning)?;
        let after_island = Instant::now();
        self.draw_pointer(now, dirty, transitioning)?;
        let after_pointer = Instant::now();
        self.stats.border_ns += (after_border - at).as_nanos();
        self.stats.island_ns += (after_island - after_border).as_nanos();
        self.stats.pointer_ns += (after_pointer - after_island).as_nanos();
        self.dirty = false;
        self.stats.draw_ns += started.elapsed().as_nanos();
        Ok(())
    }

    /// Whether a layer is due, and when it should next fire.
    ///
    /// The schedule advances by exactly one interval, so a slow tick does not push the
    /// next frame a whole tick late and the achieved rate stays at the designed one.
    fn due(last: &mut Option<Instant>, now: Instant, interval_ms: u64) -> bool {
        if interval_ms == 0 {
            return false;
        }
        let interval = Duration::from_millis(interval_ms);
        match last {
            None => {
                *last = Some(now + interval);
                true
            }
            Some(next) => {
                if now < *next {
                    return false;
                }
                *next = if *next + interval > now {
                    *next + interval
                } else {
                    now + interval
                };
                true
            }
        }
    }

    fn draw_borders(&mut self, now: Instant, dirty: bool, transitioning: bool) -> Result<()> {
        let interval = border_interval_ms(self.mode, transitioning);
        if !dirty && !Self::due(&mut self.last_border, now, interval) {
            return Ok(());
        }
        if self.pose.border_alpha <= 0.004 && self.pose.glow_alpha <= 0.004 {
            for strip in &mut self.strips {
                strip.layer.hide();
            }
            return Ok(());
        }
        let key = pose_key(&self.pose);
        let now_ms = super::mono_ms();
        for ring in self.rings.iter_mut() {
            // Only the target display is ever painted. A ring that belongs to another
            // display must never reach the screen, not even for one frame: the effect
            // belongs to exactly one display.
            if ring.display != self.target_display {
                continue;
            }
            ring.ensure(key, &self.pose);
            let offset = flow_offset(now_ms, ring.perimeter as i64);
            let display = ring.display;
            for strip in self.strips.iter_mut().filter(|s| s.display == display) {
                draw_strip(strip, ring, offset);
                let at = Instant::now();
                strip.layer.present(&strip.canvas)?;
                self.stats.border_present_ns += at.elapsed().as_nanos();
            }
        }
        self.stats.border += 1;
        Ok(())
    }

    fn draw_island(&mut self, now: Instant, dirty: bool, transitioning: bool) -> Result<()> {
        let key = pose_key(&self.pose);
        let paused_icon = self.mode == Mode::Paused;
        let base_key = (key, self.state.text.clone(), paused_icon);
        let interval = island_interval_ms(self.mode, transitioning);
        let dot_due = Self::due(&mut self.last_island, now, interval);
        let rebuild = self.base_key.as_ref() != Some(&base_key);
        if !rebuild && !dirty && !dot_due {
            return Ok(());
        }
        let layout = self.layout.clone();
        let transform = self.transform;
        let pose = self.pose;
        let alpha = pose.island_alpha.clamp(0.0, 1.0);
        if rebuild {
            paint_island_base(
                &mut self.island_base,
                &mut self.text,
                &layout,
                &transform,
                &pose,
                self.mode,
                &self.state.text,
                paused_icon,
            );
            let (w, h) = (self.island_base.width, self.island_base.height);
            self.island_canvas
                .copy_rect_from(&self.island_base, 0, 0, w, h);
            self.base_key = Some(base_key);
        }
        // Dirty region: only the breathing dot is recomputed in a steady state.
        let dot = Circle {
            cx: transform.apply(&layout, layout.dot.cx, layout.dot.cy).0,
            cy: transform.apply(&layout, layout.dot.cx, layout.dot.cy).1,
            r: layout.dot.r * transform.scale,
        };
        let reach = (dot.r * 3.2).ceil() as usize + 4;
        let (dx, dy) = (dot.cx.floor() as usize, dot.cy.floor() as usize);
        let x0 = dx.saturating_sub(reach);
        let y0 = dy.saturating_sub(reach);
        self.island_canvas
            .copy_rect_from(&self.island_base, x0, y0, reach * 2, reach * 2);
        paint_dot(
            &mut self.island_canvas,
            &dot,
            &pose,
            alpha,
            super::mono_ms(),
        );
        // A rebuilt island changes everywhere, so it is submitted whole; a steady frame
        // changes only the breathing dot, so only that region is submitted.
        let dirty_region = if rebuild {
            None
        } else {
            Some((x0 as i32, y0 as i32, (reach * 2) as i32, (reach * 2) as i32))
        };
        self.island
            .present_region(&self.island_canvas, dirty_region)?;
        self.stats.island += 1;

        let shadow_key = (pose.island_dy * 2.0).round() as i32;
        if rebuild || self.shadow_key != Some(shadow_key) {
            self.shadow_canvas.clear();
            let offset = ((10.0 + pose.island_dy).round() as i32).max(0) as usize;
            let stride = self.shadow_canvas.width;
            self.shadow_canvas.blend_mask(
                &self.shadow_mask,
                stride,
                (0, offset),
                (4, 6, 14),
                (150.0 * alpha).round() as u8,
            );
            self.shadow.present(&self.shadow_canvas)?;
            self.shadow_key = Some(shadow_key);
        }
        Ok(())
    }

    fn advance_pointer(&mut self, now: Instant) {
        let Some(target) = self.state.pointer else {
            self.pointer_target = None;
            self.pointer_move = None;
            self.trail = 0.0;
            return;
        };
        if self.pointer_target != Some(target) {
            let from = match self.pointer_target {
                Some(_) => self.pointer_pos,
                None => (target.0 as f32, target.1 as f32),
            };
            let distance = (target.0 as f32 - from.0).hypot(target.1 as f32 - from.1);
            let duration = (120.0 + distance * 0.35).clamp(140.0, 420.0) as u64;
            self.pointer_from = from;
            self.pointer_target = Some(target);
            self.pointer_move = Some((now, duration));
            self.trail = if distance > 1.0 { 1.0 } else { 0.0 };
        }
        self.pointer_prev = self.pointer_pos;
        if let Some((start, duration)) = self.pointer_move {
            let p = (now.duration_since(start).as_millis() as f32 / duration.max(1) as f32)
                .clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - p) * (1.0 - p) * (1.0 - p);
            self.pointer_pos = (
                self.pointer_from.0 + (target.0 as f32 - self.pointer_from.0) * eased,
                self.pointer_from.1 + (target.1 as f32 - self.pointer_from.1) * eased,
            );
            if p >= 1.0 {
                self.pointer_move = None;
            }
        } else {
            self.pointer_pos = (target.0 as f32, target.1 as f32);
        }
        self.trail *= 0.86;
    }

    fn pointer_busy(&self, now: Instant) -> bool {
        self.pointer_move.is_some()
            || self
                .click_at
                .is_some_and(|at| now.duration_since(at) < Duration::from_millis(650))
            || self.trail > 0.02
    }

    fn draw_pointer(&mut self, now: Instant, dirty: bool, transitioning: bool) -> Result<()> {
        let interval = pointer_interval_ms(self.mode, transitioning, self.pointer_busy(now));
        if !dirty && !Self::due(&mut self.last_pointer, now, interval) {
            return Ok(());
        }
        let alpha = self.pose.pointer_alpha.clamp(0.0, 1.0);
        if self.state.pointer.is_none() || alpha <= 0.004 {
            self.pointer.hide();
            return Ok(());
        }
        paint_pointer(
            &mut self.pointer_canvas,
            &mut self.text,
            &self.layout,
            &self.pose,
            (
                self.pointer_prev.0 - self.pointer_pos.0,
                self.pointer_prev.1 - self.pointer_pos.1,
            ),
            self.trail,
            self.click_at
                .map(|at| now.duration_since(at).as_millis() as f32),
            super::mono_ms(),
        );
        let x = (self.pointer_pos.0 - POINTER_TIP.0).round() as i32;
        let y = (self.pointer_pos.1 - POINTER_TIP.1).round() as i32;
        self.pointer.rect = rect(x, y, x + POINTER_SIZE as i32, y + POINTER_SIZE as i32);
        self.pointer.present(&self.pointer_canvas)?;
        self.stats.pointer += 1;
        Ok(())
    }

    fn probe(&self, gate: &Gate) -> Value {
        let r = self.island.rect;
        let mut excluded = true;
        let mut through = true;
        for layer in self.layers() {
            let mut affinity = 0;
            excluded &= unsafe { GetWindowDisplayAffinity(layer.hwnd, &mut affinity) }.is_ok()
                && affinity == WDA_EXCLUDEFROMCAPTURE.0;
        }
        for layer in self
            .strips
            .iter()
            .map(|s| &s.layer)
            .chain([&self.shadow, &self.pointer])
        {
            through &= unsafe { GetWindowLongW(layer.hwnd, GWL_EXSTYLE) } as u32
                & WS_EX_TRANSPARENT.0
                != 0;
        }
        let (origin, transform) = (self.island.origin(), self.transform);
        let screen_point = |cx: f32, cy: f32| {
            let (x, y) = transform.apply(&self.layout, cx, cy);
            json!([origin.0 + x.round() as i32, origin.1 + y.round() as i32])
        };
        json!({
            "visible": unsafe { IsWindowVisible(self.island.hwnd) }.as_bool(),
            "islandHwnd": self.island.hwnd.0 as i64,
            "islandTitle": "Open Skydive - agent status",
            "state": gate.status().state,
            "mode": format!("{:?}", self.mode),
            "transitioning": self.transition.is_some(),
            "transitionProgress": self.transition.map(|(_, _, total, start)| {
                let p = start.elapsed().as_millis() as f32 / total.max(1) as f32;
                (p.clamp(0.0, 1.0) * 100.0).round() / 100.0
            }),
            "animationFrames": self.frames,
            "captureExcluded": excluded,
            "includeOverlay": self.include,
            "zOrder": {
                "islandAboveShadow": self.island.is_above(&self.shadow),
                "pointerAboveIsland": self.pointer.is_above(&self.island),
                "shadowAboveBand": self.strips.first().is_some_and(|s| self.shadow.is_above(&s.layer)),
            },
            "clickThrough": through,
            "targetDisplay": [
                self.target_display.left,
                self.target_display.top,
                self.target_display.right,
                self.target_display.bottom
            ],
            "strips": self
                .strips
                .iter()
                .map(|s| [s.layer.rect.left, s.layer.rect.top, s.layer.rect.right, s.layer.rect.bottom])
                .collect::<Vec<_>>(),
            "islandRect": [r.left, r.top, r.right, r.bottom],
            "pauseButton": screen_point(self.layout.pause.cx, self.layout.pause.cy),
            "stopButton": screen_point(self.layout.stop.cx, self.layout.stop.cy),
            "buttonRadius": self.layout.pause.r * transform.scale,
            "text": self.state.text,
            "pointer": self.state.pointer,
            "pointerRendered": [self.pointer_pos.0.round() as i32, self.pointer_pos.1.round() as i32],
            "frames": {
                "border": self.stats.border,
                "island": self.stats.island,
                "pointer": self.stats.pointer,
            },
            "fps": {
                "border": self.stats.fps(self.stats.border),
                "island": self.stats.fps(self.stats.island),
                "pointer": self.stats.fps(self.stats.pointer),
            },
            "drawMs": self.stats.draw_ns as f64 / 1.0e6,
            "pumpMs": self.stats.pump_ns as f64 / 1.0e6,
            "layerMs": {
                "border": self.stats.border_ns as f64 / 1.0e6,
                "borderPresent": self.stats.border_present_ns as f64 / 1.0e6,
                "island": self.stats.island_ns as f64 / 1.0e6,
                "pointer": self.stats.pointer_ns as f64 / 1.0e6,
            },
            "ticks": self.stats.ticks,
            "uptimeMs": self.stats.started.elapsed().as_millis() as u64,
            "cpuPercent": self.stats.cpu_percent(),
            "lastRenderError": self.last_error,
        })
    }
}

fn transform_rect(layout: &Layout, rect: &Rect, t: &Transform) -> Rect {
    let (x0, y0) = t.apply(layout, rect.x as f32, rect.y as f32);
    let (x1, y1) = t.apply(layout, (rect.x + rect.w) as f32, (rect.y + rect.h) as f32);
    Rect {
        x: x0.round() as i32,
        y: y0.round() as i32,
        w: (x1 - x0).round().max(1.0) as i32,
        h: (y1 - y0).round().max(1.0) as i32,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_island_base(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    layout: &Layout,
    transform: &Transform,
    pose: &Motion,
    mode: Mode,
    agent_text: &str,
    paused_icon: bool,
) {
    canvas.reset_clip();
    canvas.clear();
    let alpha = pose.island_alpha.clamp(0.0, 1.0);
    if alpha <= 0.004 {
        return;
    }
    let scale = layout.scale * transform.scale;
    let pill = layout.pill_transformed(transform);
    let radius = layout.radius * transform.scale;
    canvas.fill_rounded_rect(
        pill,
        radius,
        ISLAND_TOP,
        ISLAND_BOTTOM,
        (f32::from(ISLAND_ALPHA) * alpha).round() as u8,
    );
    // Glass approximation: a hairline edge plus an inner top highlight, no backdrop.
    canvas.stroke_rounded_rect(pill, radius, 1.0, ISLAND_EDGE, (46.0 * alpha) as u8);
    let inner = Rect {
        x: pill.x + 1,
        y: pill.y + 1,
        w: pill.w - 2,
        h: pill.h - 2,
    };
    canvas.stroke_rounded_rect(
        inner,
        (radius - 1.0).max(0.0),
        1.0,
        (255, 255, 255),
        (28.0 * alpha) as u8,
    );

    let accent = state_color(pose.paused_mix, pose.stop_mix);
    let (mx, my) = transform.apply(layout, layout.mark.cx, layout.mark.cy);
    let mark = Circle {
        cx: mx,
        cy: my,
        r: layout.mark.r * transform.scale,
    };
    canvas.stroke_circle(mark, 2.0 * scale, accent, (255.0 * alpha) as u8);
    canvas.fill_circle(
        Circle {
            cx: mx,
            cy: my,
            r: mark.r * 0.45,
        },
        mix(accent, ACCENT_HI, 0.5),
        (255.0 * alpha) as u8,
    );

    let word = transform_rect(layout, &layout.word, transform);
    text.draw(
        canvas,
        state_word(mode),
        word,
        TextStyle {
            px: (12.0 * scale).round() as i32,
            weight: 700,
        },
        word_color(pose.paused_mix, pose.stop_mix),
        (255.0 * alpha) as u8,
    );
    let agent = transform_rect(layout, &layout.text, transform);
    text.draw(
        canvas,
        agent_text,
        agent,
        TextStyle {
            px: (14.0 * scale).round() as i32,
            weight: 400,
        },
        TEXT,
        (235.0 * alpha) as u8,
    );

    let (px, py) = transform.apply(layout, layout.pause.cx, layout.pause.cy);
    let pr = layout.pause.r * transform.scale;
    canvas.fill_circle(
        Circle {
            cx: px,
            cy: py,
            r: pr,
        },
        accent,
        (255.0 * alpha) as u8,
    );
    let ink = (255.0 * alpha) as u8;
    if paused_icon {
        canvas.fill_polygon(
            &[
                (px - 4.5 * scale, py - 6.5 * scale),
                (px + 6.5 * scale, py),
                (px - 4.5 * scale, py + 6.5 * scale),
            ],
            BUTTON_INK,
            ink,
        );
    } else {
        // Two clearly separate bars. The gap has to stay wide enough that the two
        // bars never touch, or the pause sign reads as one thick line: at 125% a
        // narrow gap leaves a single pixel between them and they merge visually.
        let icon = crate::visual::pause_icon(scale);
        let bar = icon.bar;
        let tall = icon.tall;
        for offset in icon.offsets() {
            canvas.fill_rounded_rect(
                Rect {
                    x: px.round() as i32 + offset,
                    y: py.round() as i32 - tall / 2,
                    w: bar,
                    h: tall,
                },
                1.5 * scale,
                BUTTON_INK,
                BUTTON_INK,
                ink,
            );
        }
    }

    let (sx, sy) = transform.apply(layout, layout.stop.cx, layout.stop.cy);
    let sr = layout.stop.r * transform.scale;
    let stop_circle = Circle {
        cx: sx,
        cy: sy,
        r: sr,
    };
    canvas.fill_circle(stop_circle, BUTTON_DARK, (255.0 * alpha) as u8);
    // The hairline sits just inside the rim, so the painted pixels end exactly where
    // the hit area ends.
    canvas.stroke_circle(
        Circle {
            cx: sx,
            cy: sy,
            r: (sr - 0.5).max(0.0),
        },
        1.0,
        (255, 255, 255),
        (30.0 * alpha) as u8,
    );
    let side = crate::visual::stop_icon_side(scale);
    canvas.fill_rounded_rect(
        Rect {
            x: sx.round() as i32 - side / 2,
            y: sy.round() as i32 - side / 2,
            w: side,
            h: side,
        },
        2.0 * scale,
        STOP_TEXT,
        STOP_TEXT,
        (255.0 * alpha) as u8,
    );
}

fn paint_dot(canvas: &mut Canvas, dot: &Circle, pose: &Motion, alpha: f32, now_ms: u64) {
    if alpha <= 0.004 {
        return;
    }
    let accent = state_color(pose.paused_mix, pose.stop_mix);
    let phase = (now_ms % 1600) as f32 / 1600.0;
    let pulse = (phase * std::f32::consts::TAU).sin();
    let live = pose.paused_mix < 0.5 && pose.stop_mix < 0.5;
    let swell = if live { 1.0 + 0.28 * pulse } else { 1.0 };
    canvas.fill_circle(
        Circle {
            cx: dot.cx,
            cy: dot.cy,
            r: dot.r * swell,
        },
        accent,
        (255.0 * alpha) as u8,
    );
    let halo_alpha = if live { 70.0 + 60.0 * pulse } else { 60.0 };
    canvas.stroke_circle(
        Circle {
            cx: dot.cx,
            cy: dot.cy,
            r: dot.r * swell + 3.5 * (dot.r / 4.5),
        },
        1.5,
        accent,
        (halo_alpha * alpha) as u8,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_pointer(
    canvas: &mut Canvas,
    text: &mut TextRenderer,
    layout: &Layout,
    pose: &Motion,
    travel: (f32, f32),
    trail: f32,
    click_ms: Option<f32>,
    now_ms: u64,
) {
    canvas.reset_clip();
    canvas.clear();
    let alpha = pose.pointer_alpha.clamp(0.0, 1.0);
    if alpha <= 0.004 {
        return;
    }
    let base = layout.scale * pose.pointer_scale.clamp(0.05, 1.6);
    let press = click_ms.map_or(1.0, |ms| {
        let p = (ms / 260.0).clamp(0.0, 1.0);
        1.0 - 0.2 * (std::f32::consts::PI * p).sin()
    });
    let s = base * press;
    let tip = POINTER_TIP;
    let accent = state_color(pose.paused_mix, pose.stop_mix);
    let light = mix(accent, ACCENT_HI, 0.65);
    let strength = trail.clamp(0.0, 1.0);

    // Motion: a tapered streak plus two fading echoes of the arrow itself.
    let length = (travel.0 * travel.0 + travel.1 * travel.1).sqrt();
    if length > 1.5 && strength > 0.02 {
        let reach = length.min(84.0);
        let (ux, uy) = (travel.0 / length, travel.1 / length);
        let tail = (tip.0 + ux * reach, tip.1 + uy * reach);
        canvas.streak(
            tail,
            tip,
            9.0 * base,
            accent,
            (150.0 * strength * alpha) as u8,
        );
        canvas.streak(
            tail,
            tip,
            3.0 * base,
            CYAN,
            (190.0 * strength * alpha) as u8,
        );
        for (k, a) in [(1.0, 0.36), (1.9, 0.2)] {
            let off = 15.0 * k * base;
            let ghost = dart((tip.0 + ux * off, tip.1 + uy * off), base * 0.62);
            canvas.fill_polygon(&ghost, accent, (255.0 * a * strength * alpha) as u8);
        }
    }

    canvas.radial_glow(
        tip.0 + 9.0 * s,
        tip.1 + 11.0 * s,
        30.0 * s,
        accent,
        (72.0 * alpha) as u8,
    );
    let body = dart(tip, s);
    canvas.fill_polygon(&body, accent, (255.0 * alpha) as u8);
    canvas.fill_polygon(&[body[0], body[1], body[2]], light, (255.0 * alpha) as u8);
    canvas.stroke_polygon(&body, (1.5 * base).max(1.0), INK, (215.0 * alpha) as u8);
    canvas.streak(body[2], body[0], 2.2 * base, CYAN, (235.0 * alpha) as u8);

    let phase = (now_ms % 1800) as f32 / 1800.0;
    let pulse = (phase * std::f32::consts::TAU).sin();
    canvas.stroke_circle(
        Circle {
            cx: tip.0 + 9.0 * base,
            cy: tip.1 + 11.0 * base,
            r: (16.0 + 3.0 * pulse) * base,
        },
        1.5,
        CYAN,
        ((64.0 + 40.0 * pulse) * alpha) as u8,
    );

    if let Some(ms) = click_ms.filter(|ms| *ms < 640.0) {
        let p = ms / 640.0;
        let eased = 1.0 - (1.0 - p) * (1.0 - p);
        canvas.stroke_circle(
            Circle {
                cx: tip.0,
                cy: tip.1,
                r: (10.0 + 42.0 * eased) * base,
            },
            2.5,
            CYAN,
            (235.0 * (1.0 - p) * alpha) as u8,
        );
        if ms > 110.0 {
            let p2 = ((ms - 110.0) / 530.0).clamp(0.0, 1.0);
            let eased2 = 1.0 - (1.0 - p2) * (1.0 - p2);
            canvas.stroke_circle(
                Circle {
                    cx: tip.0,
                    cy: tip.1,
                    r: (6.0 + 30.0 * eased2) * base,
                },
                2.0,
                accent,
                (210.0 * (1.0 - p2) * alpha) as u8,
            );
        }
    }

    let tag = Rect {
        x: (tip.0 + 24.0 * base).round() as i32,
        y: (tip.1 + 22.0 * base).round() as i32,
        w: (28.0 * base).round().max(8.0) as i32,
        h: (17.0 * base).round().max(8.0) as i32,
    };
    canvas.fill_rounded_rect(
        tag,
        tag.h as f32 / 2.0,
        accent,
        accent,
        (255.0 * alpha) as u8,
    );
    text.draw(
        canvas,
        "AI",
        Rect {
            x: tag.x + (5.0 * base).round() as i32,
            y: tag.y,
            w: tag.w - (8.0 * base).round() as i32,
            h: tag.h,
        },
        TextStyle {
            px: (11.0 * base).round().max(6.0) as i32,
            weight: 700,
        },
        BUTTON_INK,
        (255.0 * alpha) as u8,
    );
}

fn run(
    gate: Gate,
    rx: Receiver<Command>,
    ready: Sender<Result<()>>,
    takeover: crate::takeover::TakeoverState,
    target: Option<&str>,
) {
    UI_GATE.with(|slot| *slot.borrow_mut() = Some(gate.clone()));
    let mut view = match View::create(takeover, target) {
        Ok(view) => view,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    loop {
        let pump_at = Instant::now();
        super::pump_messages(64);
        view.stats.pump_ns += pump_at.elapsed().as_nanos();
        let now = Instant::now();
        if let Err(e) = view.draw(&gate, now, false) {
            view.last_error = Some(e.to_string());
        }
        match rx.recv_timeout(Duration::from_millis(TICK_MS)) {
            Ok(Command { request, reply }) => {
                let result = match request {
                    Request::Shutdown => break,
                    Request::Capture(include) => view
                        .capture(include)
                        .map(|_| json!({"includeOverlay": include})),
                    Request::Update(args) => view.update(&args, &gate),
                    Request::Target(display_id) => view.set_target(&display_id),
                    Request::Takeover(state) => Ok(view.set_takeover(state)),
                    Request::Probe => Ok(view.probe(&gate)),
                };
                let _ = reply.send(result);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    UI_GATE.with(|slot| *slot.borrow_mut() = None);
    UI_HIT.with(|slot| *slot.borrow_mut() = None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual::steady;
    use crate::windows::watcher::LeftEvent;

    fn probe_layout() -> Layout {
        Layout::new(1.0)
    }

    /// Straight RGB of one premultiplied pixel.
    fn straight(px: [u8; 4]) -> [i32; 3] {
        let a = i32::from(px[3]).max(1);
        [
            (i32::from(px[2]) * 255 / a).clamp(0, 255),
            (i32::from(px[1]) * 255 / a).clamp(0, 255),
            (i32::from(px[0]) * 255 / a).clamp(0, 255),
        ]
    }

    /// True when a pixel is visibly different from the pill background on the same
    /// row. The stop button sits only a few levels above the glass, so an absolute
    /// colour tolerance cannot tell it from the pill; a difference from the row's own
    /// background can.
    fn differs_from(background: [u8; 4], px: [u8; 4]) -> bool {
        let (b, p) = (straight(background), straight(px));
        (b[0] - p[0]).abs() > 10 || (b[1] - p[1]).abs() > 10 || (b[2] - p[2]).abs() > 10
    }

    fn painted_island(layout: &Layout, transform: &Transform, mode: Mode) -> Canvas {
        let mut canvas = Canvas::new(layout.window.w as usize, layout.window.h as usize);
        let mut text = TextRenderer::new();
        paint_island_base(
            &mut canvas,
            &mut text,
            layout,
            transform,
            &steady(mode),
            mode,
            "probe",
            false,
        );
        canvas
    }

    /// Every painted button pixel hits, and the first pixel past the painted edge
    /// misses. Shared by the single-scale and the DPI-sweep tests.
    fn assert_painted_buttons_hit(layout: &Layout, transform: &Transform, canvas: &Canvas) {
        for (circle, action) in [(layout.pause, "pause"), (layout.stop, "terminate")] {
            let (cx, cy) = transform.apply(layout, circle.cx, circle.cy);
            let row = cy.round() as usize;
            // Scan a window two pixels wider than the button: the state word and the
            // status dot use the same accent colour, and the neighbouring button sits
            // only eight pixels away, so a wider window would count them as this one.
            let reach = (circle.r * transform.scale).ceil() as usize + 2;
            let lo = (cx.round() as usize).saturating_sub(reach);
            let hi = ((cx.round() as usize) + reach).min(canvas.width - 1);
            let background = canvas.pixel(lo, row);
            let mut first = None;
            let mut last = None;
            for x in lo..=hi {
                if differs_from(background, canvas.pixel(x, row)) {
                    first.get_or_insert(x);
                    last = Some(x);
                }
            }
            let (first, last) = (first.expect("button must be painted"), last.unwrap());
            let diameter = (last - first + 1) as f32;
            assert!(
                (diameter - 2.0 * circle.r * transform.scale).abs() <= 3.0,
                "painted {action} diameter {diameter} does not match the layout at scale {}",
                layout.scale
            );
            for x in first..=last {
                assert_eq!(
                    control_at(layout, transform, x as i32, row as i32),
                    Some(action),
                    "{action}: painted pixel {x} must hit at scale {}",
                    layout.scale
                );
            }
            for x in [first.saturating_sub(3), last + 3] {
                assert_eq!(
                    control_at(layout, transform, x as i32, row as i32),
                    None,
                    "{action}: pixel {x} is past the painted edge and must miss at scale {}",
                    layout.scale
                );
            }
            assert_eq!(
                control_at(layout, transform, cx.round() as i32, cy.round() as i32),
                Some(action)
            );
        }
    }

    /// The pause sign must be painted as two separate strokes.
    ///
    /// The rendered pixels are read back from the canvas: the button row must hold
    /// exactly two ink runs with a gap of clear pixels between them. A single run
    /// would mean the two bars merged into one thick line.
    #[test]
    fn the_pause_sign_is_painted_as_two_separate_strokes() {
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let layout = Layout::new(scale);
            let transform = Transform::identity();
            let canvas = painted_island(&layout, &transform, Mode::Active);
            let cx = layout.pause.cx.round() as usize;
            let row = layout.pause.cy.round() as usize;
            // Sample the middle of the sign, where both bars are present.
            let icon = crate::visual::pause_icon(scale);
            let [left, right] = icon.offsets();
            let bar_left = (cx as i32 + left) as usize;
            let bar_right = (cx as i32 + right + icon.bar - 1) as usize;
            let background = canvas.pixel(bar_left.saturating_sub(6), row);
            // Count the ink runs between the two bar edges.
            let mut runs = 0;
            let mut previous_ink = false;
            for x in bar_left..=bar_right {
                let ink = differs_from(background, canvas.pixel(x, row));
                if ink && !previous_ink {
                    runs += 1;
                }
                previous_ink = ink;
            }
            assert_eq!(
                runs, 2,
                "at scale {scale} the pause sign must be two strokes, found {runs}"
            );
            // The clear pixels between them are real: the gap is not painted.
            let gap_start = bar_left + icon.bar as usize;
            for x in gap_start..(gap_start + icon.clear_gap as usize) {
                assert!(
                    !differs_from(background, canvas.pixel(x, row)),
                    "at scale {scale} the gap pixel {x} must stay clear"
                );
            }
        }
    }

    /// The painted button edge and the hit area must be the same pixels: every
    /// painted button pixel hits, the first pixel past the painted edge misses.
    #[test]
    fn painted_buttons_and_hit_areas_are_the_same_pixels() {
        let layout = probe_layout();
        for transform in [
            Transform::identity(),
            Transform {
                scale: 0.96,
                dy: -12.0,
            },
            Transform {
                scale: 1.03,
                dy: 4.0,
            },
            Transform {
                scale: 0.94,
                dy: -16.0,
            },
        ] {
            let canvas = painted_island(&layout, &transform, Mode::Active);
            assert_painted_buttons_hit(&layout, &transform, &canvas);
        }
    }

    /// Scale invariance: the painted pixels and the hit pixels stay the same pixels
    /// at every display scale, in every pose. This is what keeps the stop button
    /// clickable on a 125% or 150% display, where the island is drawn larger.
    #[test]
    fn painted_buttons_and_hit_areas_are_the_same_pixels_at_every_dpi_scale() {
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
            let layout = Layout::new(scale);
            for transform in [
                Transform::identity(),
                Transform {
                    scale: 0.96,
                    dy: -12.0,
                },
                Transform {
                    scale: 1.03,
                    dy: 4.0,
                },
                Transform {
                    scale: 0.94,
                    dy: -16.0,
                },
            ] {
                let canvas = painted_island(&layout, &transform, Mode::Active);
                assert_painted_buttons_hit(&layout, &transform, &canvas);
            }
        }
    }

    /// Every display gets its own four band strips, and no strip leaves its own
    /// display or reaches into a neighbouring one. A second display left of or above
    /// the primary has a negative origin, which is where an origin mistake shows.
    #[test]
    fn every_display_gets_its_own_band_strips() {
        let displays = [
            rect(0, 0, 1920, 1080),
            rect(-1920, 0, 0, 1080),
            rect(1920, -1080, 3840, 0),
        ];
        for display in displays {
            let areas = strip_areas(&display);
            for (edge, area) in areas {
                assert!(
                    area.left >= display.left
                        && area.top >= display.top
                        && area.right <= display.right
                        && area.bottom <= display.bottom,
                    "{edge:?} leaves its own display {display:?}"
                );
                assert!(area.right > area.left && area.bottom > area.top);
            }
            let [(_, top), (_, bottom), (_, left), (_, right)] = areas;
            assert_eq!((top.left, top.top), (display.left, display.top));
            assert_eq!(
                (bottom.right, bottom.bottom),
                (display.right, display.bottom)
            );
            assert_eq!((left.left, right.right), (display.left, display.right));
            assert_eq!(
                left.top, top.bottom,
                "the side strips start under the top strip"
            );
            assert_eq!(
                right.bottom, bottom.top,
                "the side strips end above the bottom strip"
            );
        }
    }

    /// The island is placed on its own display at that display's DPI scale, and the
    /// screen point the probe reports for a button is exactly the point the window
    /// procedure hit-tests. This is the multi-monitor guarantee: the hit test works
    /// from the island window's own origin, wherever that window sits on the virtual
    /// desktop.
    #[test]
    fn island_placement_and_hit_test_agree_on_every_display_and_scale() {
        for display in [
            rect(0, 0, 1920, 1080),
            rect(-1920, 0, 0, 1080),
            rect(1920, -1080, 3840, 0),
            rect(0, 0, 3840, 2160),
        ] {
            for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0] {
                let layout = Layout::new(scale);
                let island = island_rect(&display, &layout);
                let origin = (island.left, island.top);
                // The window carries a transparent margin for the shadow and for
                // transitions, so the window itself may hang over the display edge;
                // the painted pill may not.
                let pill_left = origin.0 + layout.pill.x;
                let pill_top = origin.1 + layout.pill.y;
                assert!(
                    pill_left >= display.left
                        && pill_top >= display.top
                        && pill_left + layout.pill.w <= display.right
                        && pill_top + layout.pill.h <= display.bottom,
                    "the painted pill leaves its display at scale {scale}: {island:?} vs {display:?}"
                );
                assert_eq!(
                    (island.right - island.left, island.bottom - island.top),
                    (layout.window.w, layout.window.h),
                    "the island window must be exactly the layout window"
                );
                let transform = Transform::identity();
                for (circle, action) in [(layout.pause, "pause"), (layout.stop, "terminate")] {
                    let (x, y) = transform.apply(&layout, circle.cx, circle.cy);
                    // The screen point the diagnostics report for this button.
                    let screen = (origin.0 + x.round() as i32, origin.1 + y.round() as i32);
                    assert!(
                        screen.0 >= display.left
                            && screen.0 < display.right
                            && screen.1 >= display.top
                            && screen.1 < display.bottom,
                        "{action} at {screen:?} is off its display {display:?}"
                    );
                    // What the window procedure does with a click at that screen point.
                    let local = (screen.0 - origin.0, screen.1 - origin.1);
                    assert_eq!(
                        control_at(&layout, &transform, local.0, local.1),
                        Some(action),
                        "{action} must hit at scale {scale} on {display:?}"
                    );
                    assert!(
                        pill_contains(&layout, &transform, local.0, local.1),
                        "the pill must keep the click at scale {scale} on {display:?}"
                    );
                }
            }
        }
    }

    /// The AI pointer is an arrow: a sharp tip, a body along the spine and nothing
    /// behind the tip. A dot would fail the last two.
    #[test]
    fn ai_pointer_is_an_arrow_not_a_dot() {
        let layout = probe_layout();
        let mut canvas = Canvas::new(POINTER_SIZE, POINTER_SIZE);
        let mut text = TextRenderer::new();
        paint_pointer(
            &mut canvas,
            &mut text,
            &layout,
            &steady(Mode::Active),
            (0.0, 0.0),
            0.0,
            None,
            0,
        );
        let tip = (POINTER_TIP.0 as usize, POINTER_TIP.1 as usize);
        assert!(
            canvas.pixel(tip.0 + 2, tip.1 + 2)[3] > 200,
            "the arrow tip must be solid"
        );
        assert!(
            canvas.pixel(tip.0 + 14, tip.1 + 10)[3] > 200,
            "the arrow body must run along its spine, which a dot would not"
        );
        assert!(
            canvas.pixel(tip.0 - 6, tip.1 - 6)[3] < 24,
            "nothing may be painted behind the tip; that would be a blob, not an arrow"
        );
        let behind = canvas.pixel(tip.0 - 20, tip.1 - 20);
        assert_eq!(
            behind[3], 0,
            "the pointer must not fill the corner behind it"
        );
    }

    /// A moving part must keep producing new poses for the whole transition; if the
    /// quantised key saturates, the island freezes mid-flight.
    #[test]
    fn pose_key_tracks_every_step_of_a_transition() {
        for (from, to) in [
            (Mode::Hidden, Mode::Active),
            (Mode::Active, Mode::Terminated),
            (Mode::Active, Mode::Paused),
        ] {
            let mut previous = pose_key(&crate::visual::motion(from, to, 0.0));
            for step in 1..=20 {
                let current = pose_key(&crate::visual::motion(from, to, step as f32 / 20.0));
                assert_ne!(
                    current, previous,
                    "{from:?}->{to:?} step {step} must repaint"
                );
                previous = current;
            }
        }
    }

    /// The effect belongs to one display at a time: only the target display's strips
    /// are ever drawn, and the island is placed on that display at that display's own
    /// scale. A display that is not the target gets nothing.
    #[test]
    fn only_the_target_display_is_drawn_and_it_uses_its_own_scale() {
        let topology = [
            (rect(0, 0, 1920, 1080), 1.25_f32, true),
            (rect(1920, 0, 3840, 1080), 1.0, false),
            (rect(3840, 0, 5280, 900), 1.0, false),
        ];
        for (target, display) in [(0usize, topology[0]), (1, topology[1]), (2, topology[2])] {
            let (area, scale) = (display.0, display.1);
            let others: Vec<RECT> = topology
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != target)
                .map(|(_, d)| d.0)
                .collect();

            let strips = target_strips(&area);
            assert_eq!(strips.len(), 4, "the target display gets its four edges");
            for (_, strip) in &strips {
                assert!(
                    strip.left >= area.left
                        && strip.top >= area.top
                        && strip.right <= area.right
                        && strip.bottom <= area.bottom,
                    "a strip leaves the target display: {strip:?} vs {area:?}"
                );
                for other in &others {
                    assert!(
                        strip.right <= other.left
                            || strip.left >= other.right
                            || strip.bottom <= other.top
                            || strip.top >= other.bottom,
                        "a strip of the target reaches into another display"
                    );
                }
            }

            let layout = Layout::new(scale);
            let island = island_rect(&area, &layout);
            let pill = (
                island.left + layout.pill.x,
                island.top + layout.pill.y,
                layout.pill.w,
                layout.pill.h,
            );
            assert!(
                pill.0 >= area.left
                    && pill.1 >= area.top
                    && pill.0 + pill.2 <= area.right
                    && pill.1 + pill.3 <= area.bottom,
                "the painted pill leaves the target display"
            );
            for other in &others {
                assert!(
                    pill.0 + pill.2 <= other.left
                        || pill.0 >= other.right
                        || pill.1 + pill.3 <= other.top
                        || pill.1 >= other.bottom,
                    "the pill overlaps a display that is not the target"
                );
            }
        }
    }

    /// Only the target display carries any part of the effect.
    ///
    /// Every layer the takeover paints is counted per display: the four band
    /// strips and the island pill. A non-target display must have none of them,
    /// so the effect can never appear on two screens at once.
    #[test]
    fn only_the_target_display_carries_the_effect() {
        let displays = [
            rect(0, 0, 1920, 1080),
            rect(1920, 0, 3840, 1080),
            rect(3840, 0, 5760, 1080),
        ];
        for target_index in 0..displays.len() {
            let target = displays[target_index];
            let layout = Layout::new(1.25);
            let strips: Vec<RECT> = target_strips(&target).iter().map(|(_, r)| *r).collect();
            let island = island_rect(&target, &layout);
            let pill = rect(
                island.left + layout.pill.x,
                island.top + layout.pill.y,
                island.left + layout.pill.x + layout.pill.w,
                island.top + layout.pill.y + layout.pill.h,
            );
            for (index, display) in displays.iter().enumerate() {
                let overlaps = |area: &RECT| {
                    area.left < display.right
                        && area.right > display.left
                        && area.top < display.bottom
                        && area.bottom > display.top
                };
                let strip_count = strips.iter().filter(|s| overlaps(s)).count();
                let island_count = usize::from(overlaps(&pill));
                if index == target_index {
                    assert_eq!(
                        strip_count, 4,
                        "the target display must carry all four band strips"
                    );
                    assert_eq!(island_count, 1, "the target display must carry the island");
                } else {
                    assert_eq!(
                        strip_count, 0,
                        "a non-target display must carry no band strip"
                    );
                    assert_eq!(island_count, 0, "a non-target display must carry no island");
                }
            }
        }
    }

    /// The corner cells must fade inward, not stay at full strength.
    ///
    /// The depth of a corner cell is its distance to the nearest display edge, and
    /// the band profile reads it as the glow strength: a deeper cell is dimmer. The
    /// cells along the inner rows of the top band therefore run from the bright core
    /// out to transparent. Measured from the strip rectangle instead of the display,
    /// the distance to the bottom edge is tiny everywhere, so every cell would sit
    /// at depth zero and the fade would become a hard edge.
    #[test]
    fn the_corner_cells_fade_inward_instead_of_staying_solid() {
        let display = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let profile = strip_profile(1.0, 1.0, 0.0);
        let core = crate::visual::BORDER_CORE as usize;
        for edge in [Edge::Top, Edge::Bottom] {
            let area = match edge {
                Edge::Top => RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 28,
                },
                _ => RECT {
                    left: 0,
                    top: 1052,
                    right: 1920,
                    bottom: 1080,
                },
            };
            // The cells come from the view that the creation path builds, so a
            // strip rectangle there would show up here.
            let view =
                View::create_for_target(crate::takeover::TakeoverState::Active, display, 1.0)
                    .expect("the view must start");
            let strip = view
                .strips
                .iter()
                .find(|s| s.edge == edge)
                .expect("the view must carry the strip");
            let cells = &strip.corners;
            assert!(!cells.is_empty(), "the {edge:?} strip must have corners");
            let deepest = cells.iter().map(|c| c.depth).max().expect("a depth");
            let shallowest = cells.iter().map(|c| c.depth).min().expect("a depth");
            assert_eq!(
                shallowest, 0,
                "the cell on the display edge must sit at depth zero"
            );
            // The corner block is 28 by 28, so the deepest cell of the top band is
            // 27 steps from the display edge: the fade must reach the whole depth
            // of the glow, not stop at the edge of the solid core.
            assert!(
                deepest > core,
                "the {edge:?} corners must reach the deep part of the band, got {deepest}"
            );
            // The profile is the visible strength: the solid core is the bright
            // part, and every cell deeper than it fades further.
            let bright = profile[shallowest];
            let dim = profile[deepest.min(profile.len() - 1)];
            assert!(
                dim < bright,
                "the {edge:?} corners must fade: depth {deepest} is {dim}, depth {shallowest} is {bright}"
            );
            // Past the solid core the strength must fall away step by step, so the
            // inward fade of the band is a gradient and not a hard edge.
            let mut previous = profile[core];
            for (depth, value) in profile.iter().enumerate().skip(core + 1) {
                assert!(
                    *value <= previous,
                    "the {edge:?} glow must fall away: depth {depth} is {value} after {previous}"
                );
                previous = *value;
            }
            assert!(
                previous < profile[core],
                "the {edge:?} corners must fade to transparent at the deep end"
            );
            // The perimeter positions come from the whole display, so they are
            // measured against its full width and height. A strip rectangle
            // shortens that height by the depth of the band, and every corner
            // would sit at another place along the band.
            let perimeter = 2 * (display.right - display.left) + 2 * (display.bottom - display.top);
            let w = (area.right - area.left) as usize;
            let h = (area.bottom - area.top) as usize;
            let display_reference = corner_cells(&display, (area.left, area.top), w, h);
            assert_eq!(
                cells.len(),
                display_reference.len(),
                "the {edge:?} corners must be measured from the whole display"
            );
            for (index, (cell, expected)) in cells.iter().zip(display_reference.iter()).enumerate()
            {
                assert_eq!(
                    cell.near, expected.near,
                    "the {edge:?} corner {index} must sit at the perimeter position of the whole display"
                );
                assert_eq!(
                    cell.far, expected.far,
                    "the {edge:?} corner {index} must sit at the perimeter position of the whole display"
                );
                assert!(
                    cell.near >= 0 && cell.near < perimeter as i64,
                    "the {edge:?} corner position {} must sit on the display perimeter",
                    cell.near
                );
                assert!(
                    cell.far >= 0 && cell.far < perimeter as i64,
                    "the {edge:?} corner position {} must sit on the display perimeter",
                    cell.far
                );
            }
            // The cells of the corner block reach the deep part of the glow, so the
            // corner really is a gradient over its whole height.
            let deep_cells = cells.iter().filter(|c| c.depth > core).count();
            assert!(
                deep_cells > 0,
                "the {edge:?} corners must reach into the fading part of the band"
            );
        }
    }

    /// The creation path and the target switch must draw the same corners.
    ///
    /// The corners are measured from the whole display, never from the strip: the
    /// strip says where the pixels are, the display says what the geometry refers
    /// to. A strip rectangle here changes the depth of every corner cell and the
    /// perimeter position of every one of them, which turns the inward fade of the
    /// band into a hard edge.
    #[test]
    fn the_creation_path_and_the_target_switch_agree_on_the_corners() {
        for dpi in [1.0_f32, 1.25] {
            let display = RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            };
            let other = RECT {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            };
            let created =
                View::create_for_target(crate::takeover::TakeoverState::Active, display, dpi)
                    .expect("the view must start");
            let mut switched =
                View::create_for_target(crate::takeover::TakeoverState::Active, other, dpi)
                    .expect("the view must start");
            switched
                .set_target_area(display, dpi)
                .expect("the switch must work");
            for edge in [Edge::Top, Edge::Bottom] {
                let made = created
                    .strips
                    .iter()
                    .find(|s| s.edge == edge)
                    .expect("the created view must carry the strip");
                let moved = switched
                    .strips
                    .iter()
                    .find(|s| s.edge == edge)
                    .expect("the switched view must carry the strip");
                assert!(
                    !made.corners.is_empty(),
                    "the {edge:?} strip must have corner cells"
                );
                // The reference: the corners measured from the whole display.
                let reference = corner_cells(
                    &display,
                    (made.layer.rect.left, made.layer.rect.top),
                    made.canvas.width,
                    made.canvas.height,
                );
                assert_eq!(
                    reference.len(),
                    made.corners.len(),
                    "the {edge:?} corners must be measured from the whole display"
                );
                assert_eq!(
                    reference.len(),
                    moved.corners.len(),
                    "the {edge:?} corners must be measured from the whole display"
                );
                for (index, (cell, expected)) in
                    made.corners.iter().zip(reference.iter()).enumerate()
                {
                    assert_eq!(cell.at, expected.at, "{edge:?} corner {index} position");
                    assert_eq!(cell.depth, expected.depth, "{edge:?} corner {index} depth");
                    assert_eq!(cell.near, expected.near, "{edge:?} corner {index} near");
                    assert_eq!(cell.far, expected.far, "{edge:?} corner {index} far");
                    assert_eq!(
                        cell.weight, expected.weight,
                        "{edge:?} corner {index} weight"
                    );
                }
                for (index, (cell, expected)) in
                    moved.corners.iter().zip(reference.iter()).enumerate()
                {
                    assert_eq!(cell.at, expected.at, "{edge:?} corner {index} position");
                    assert_eq!(cell.depth, expected.depth, "{edge:?} corner {index} depth");
                    assert_eq!(cell.near, expected.near, "{edge:?} corner {index} near");
                    assert_eq!(cell.far, expected.far, "{edge:?} corner {index} far");
                    assert_eq!(
                        cell.weight, expected.weight,
                        "{edge:?} corner {index} weight"
                    );
                }
            }
        }
    }

    /// Switching target moves the whole effect: the strips of the old display are no
    /// longer drawn at all, and the new display gets all four of its own.
    #[test]
    fn switching_target_leaves_the_old_display_with_nothing() {
        let first = rect(0, 0, 1920, 1080);
        let second = rect(1920, 0, 3840, 1080);
        let before = target_strips(&first);
        let after = target_strips(&second);
        assert_eq!(before.len(), 4);
        assert_eq!(after.len(), 4);
        for (_, strip) in &before {
            assert!(
                strip.right <= second.left,
                "the old display still draws on the new one"
            );
        }
        for (_, strip) in &after {
            assert!(
                strip.left >= second.left,
                "the new display draws on the old one"
            );
        }
    }

    /// A pointer position belongs to the target display: a point on another display
    /// is refused rather than drawn on the target, so the AI pointer can never appear
    /// to be somewhere the agent is not operating.
    #[test]
    fn a_pointer_point_off_the_target_display_is_refused() {
        let target = rect(1920, 0, 3840, 1080);
        assert!(point_on_display(&target, (2880, 540)));
        assert!(point_on_display(&target, (1920, 0)));
        assert!(
            !point_on_display(&target, (1919, 540)),
            "one pixel left is another display"
        );
        assert!(
            !point_on_display(&target, (3840, 540)),
            "the right edge is exclusive"
        );
        assert!(
            !point_on_display(&target, (2880, 1080)),
            "the bottom edge is exclusive"
        );
    }

    /// A gap between two displays is not part of either: a point in it belongs to no
    /// display, so the effect can never be drawn there.
    #[test]
    fn a_point_in_a_gap_between_displays_is_on_no_display() {
        let left = rect(0, 0, 1920, 1080);
        let right = rect(2400, 0, 4800, 1350);
        let gap_point = (2100, 500);
        assert!(!point_on_display(&left, gap_point));
        assert!(!point_on_display(&right, gap_point));
    }

    /// A refused pointer update leaves no trace. This is the ordering the live HUD
    /// depends on: checking after committing would keep the rejected point, and every
    /// later update would then be refused for a reason the caller can no longer see.
    #[test]
    fn a_refused_pointer_update_leaves_the_state_untouched() {
        let target = rect(1920, 0, 3840, 1080);
        let mut live = HudState::default();
        live = validated_state(
            &live,
            &json!({"text":"good","pointerX":2880,"pointerY":540}),
            &target,
        )
        .expect("a point on the target display is accepted");
        assert_eq!(live.pointer, Some((2880, 540)));

        // An update whose point is off the target must be refused and must not be
        // committed: the caller keeps the state it had.
        let refused = validated_state(
            &live,
            &json!({"text":"off target","pointerX":100,"pointerY":100}),
            &target,
        );
        assert!(
            refused.is_err(),
            "a point off the target display must be refused"
        );
        assert_eq!(
            live.pointer,
            Some((2880, 540)),
            "the live state must be untouched"
        );
        assert_eq!(live.text, "good", "the refused text must not be committed");

        // And the next valid update is accepted again, which it would not be if the
        // rejected point had been left behind.
        let next = validated_state(
            &live,
            &json!({"text":"next","pointerX":2000,"pointerY":100}),
            &target,
        )
        .expect("a later valid update must still be accepted");
        assert_eq!(next.pointer, Some((2000, 100)));
        assert_eq!(next.text, "next");
    }

    /// A point in a gap between two displays belongs to neither, so it is refused too.
    #[test]
    fn a_pointer_point_in_a_gap_is_refused() {
        let target = rect(2400, 0, 4800, 1350);
        let live = HudState::default();
        assert!(
            validated_state(&live, &json!({"pointerX":2100,"pointerY":500}), &target).is_err(),
            "a point in the gap between displays must be refused"
        );
    }

    /// A steady present must put its new frame on the window, not merely return Ok.
    ///
    /// `UpdateLayeredWindow` reports success even when the source rectangle it is given
    /// reaches past the DIB, and then it updates nothing at all. The island DIB is the
    /// size of the window, so a source point inside the window makes the source
    /// rectangle overrun the DIB and every steady frame silently disappears. That is
    /// what this test catches: it presents two different frames and reads the window
    /// back, so a silent no-op cannot pass.
    ///
    /// The window is created far off the virtual desktop and never activated, so the
    /// test cannot disturb what is on a real screen.
    #[test]
    fn a_steady_present_puts_its_second_frame_on_the_window() {
        use ::windows::Win32::Foundation::{COLORREF, POINT, SIZE};
        use ::windows::Win32::Graphics::Gdi::{
            BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
        };
        use ::windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
        use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use ::windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, RegisterClassExW, SW_SHOWNOACTIVATE, ShowWindow,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use ::windows::core::PCWSTR;

        // Far outside any display, so nothing can appear on a real screen.
        const OFFSCREEN: i32 = -20_000;
        const RED: [u8; 4] = [0, 0, 255, 255];
        const GREEN: [u8; 4] = [0, 255, 0, 255];
        const W: i32 = 200;
        const H: i32 = 100;
        let (w, h) = (W, H);

        unsafe extern "system" fn probe_proc(
            hwnd: HWND,
            msg: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            // SAFETY: forwarding to the default window procedure.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }

        let class: Vec<u16> = "SkydiveSteadyPresentProbe\0".encode_utf16().collect();
        let title: Vec<u16> = "probe\0".encode_utf16().collect();
        // SAFETY: a private class, window, DC and DIB, all released before returning.
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let desc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(
                    probe_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
                ),
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassExW(&desc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                OFFSCREEN,
                OFFSCREEN,
                w,
                h,
                HWND::default(),
                HMENU::default(),
                instance,
                None,
            )
            .expect("probe window");
            let screen = GetDC(HWND::default());
            let memory = CreateCompatibleDC(screen);
            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = w;
            info.bmiHeader.biHeight = -h;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .expect("probe DIB");
            let previous = SelectObject(memory, bitmap);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            let fill = |color: [u8; 4]| {
                let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                for px in pixels.as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&color);
                }
            };
            let present = |size: SIZE, src: POINT| {
                let dst = POINT {
                    x: OFFSCREEN,
                    y: OFFSCREEN,
                };
                let blend = BLENDFUNCTION {
                    BlendOp: 0,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: 1,
                };
                UpdateLayeredWindow(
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
                .expect("UpdateLayeredWindow must report success");
            };
            let centre = || {
                let dc = CreateCompatibleDC(screen);
                let mut read = BITMAPINFO::default();
                read.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                read.bmiHeader.biWidth = w;
                read.bmiHeader.biHeight = -h;
                read.bmiHeader.biPlanes = 1;
                read.bmiHeader.biBitCount = 32;
                let mut out = std::ptr::null_mut();
                let target = CreateDIBSection(dc, &read, DIB_RGB_COLORS, &mut out, None, 0)
                    .expect("readback DIB");
                let target_previous = SelectObject(dc, target);
                assert!(
                    PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(2)).as_bool(),
                    "PrintWindow must succeed"
                );
                let pixels = std::slice::from_raw_parts(out as *const u8, (w * h * 4) as usize);
                let at = ((h / 2) * w + w / 2) as usize * 4;
                let px = [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]];
                SelectObject(dc, target_previous);
                let _ = DeleteObject(target);
                let _ = DeleteDC(dc);
                px
            };

            // First frame: a full present, which always works.
            fill(RED);
            present(SIZE { cx: w, cy: h }, POINT { x: 0, y: 0 });
            assert_eq!(centre(), RED, "the first frame must reach the window");

            // Second frame through the geometry the steady path submits. This is the
            // frame that used to disappear without any error.
            fill(GREEN);
            let (dst, size, src) = present_geometry(
                &rect(OFFSCREEN, OFFSCREEN, OFFSCREEN + w, OFFSCREEN + h),
                Some((50, 25, 60, 60)),
            );
            present(size, src);
            assert_eq!(
                centre(),
                GREEN,
                "a steady present must reach the window; it silently updated nothing"
            );

            SelectObject(memory, previous);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(memory);
            let _ = ReleaseDC(HWND::default(), screen);
            let _ = DestroyWindow(hwnd);
            let _ = dst;
        }
    }

    /// A present must always submit the whole window, whatever region changed.
    ///
    /// `UpdateLayeredWindow` redefines the window from the position and size it is
    /// given, so submitting only the breathing-dot region would shrink the island
    /// window to that region and the rest of the island would vanish from the screen.
    #[test]
    fn a_present_always_submits_the_whole_window() {
        let window = rect(4199, -12, 4921, 128);
        let (w, h) = (window.right - window.left, window.bottom - window.top);
        for dirty in [
            None,
            Some((40, 40, 60, 60)),
            Some((0, 0, 1, 1)),
            Some((-50, -50, 10, 10)),
            Some((w + 100, h + 100, 20, 20)),
        ] {
            let (dst, size, src) = present_geometry(&window, dirty);
            assert_eq!(
                (dst.x, dst.y),
                (window.left, window.top),
                "the window must not move for {dirty:?}"
            );
            assert_eq!(
                (size.cx, size.cy),
                (w, h),
                "the window must keep its full size for {dirty:?}"
            );
            assert_eq!(
                (src.x, src.y),
                (0, 0),
                "the source must start at the DIB origin for {dirty:?}: the DIB is the window size, so any other source rectangle overruns it"
            );
        }
    }
    /// The band layers disappear once the band has fully retreated.
    #[test]
    fn a_fully_retreated_band_draws_nothing() {
        let profile = strip_profile(1.0, 0.0, 0.0);
        assert!(profile.iter().all(|v| *v == 0));
    }

    /// An injected click must never act on an island button.
    ///
    /// The agent drives the pointer itself, so a click it injects into the pause or
    /// stop button would otherwise pause or terminate its own session. The
    /// classification is the watcher's: the injected flag of the message extra info,
    /// or the injector's own tag.
    #[test]
    fn an_injected_click_never_acts_on_an_island_button() {
        for state in ["DRY_RUN", "ACTIVE", "PAUSED", "TERMINATED"] {
            for action in [Some("pause"), Some("terminate"), None] {
                assert_eq!(
                    control_effect(action, true, state),
                    ControlEffect::None,
                    "an injected {action:?} click in {state} must do nothing"
                );
            }
        }
    }

    /// A human click still reaches every button.
    #[test]
    fn a_human_click_still_acts_on_an_island_button() {
        assert_eq!(
            control_effect(Some("pause"), false, "ACTIVE"),
            ControlEffect::Pause
        );
        assert_eq!(
            control_effect(Some("pause"), false, "DRY_RUN"),
            ControlEffect::Pause
        );
        assert_eq!(
            control_effect(Some("pause"), false, "PAUSED"),
            ControlEffect::Resume
        );
        assert_eq!(
            control_effect(Some("terminate"), false, "ACTIVE"),
            ControlEffect::Terminate
        );
        assert_eq!(
            control_effect(Some("terminate"), false, "PAUSED"),
            ControlEffect::Terminate
        );
        assert_eq!(control_effect(None, false, "ACTIVE"), ControlEffect::None);
    }

    /// A click the low-level hook classified as injected must never act on an island
    /// button, even when the message carries no tag and no injected bit.
    ///
    /// The window procedure cannot see the hook's injected flag: for an untagged
    /// SendInput event `GetMessageExtraInfo` reports zero. The island therefore reads
    /// the hook's own verdict, which is what makes both paths classify one event the
    /// same way.
    #[test]
    fn a_hook_classified_injected_click_never_acts_on_an_island_button() {
        let hook = LeftEvent {
            injected: true,
            x: 1182,
            y: 42,
            at_mono_ms: 1_000,
        };
        for state in ["DRY_RUN", "ACTIVE", "PAUSED", "TERMINATED"] {
            for action in [Some("pause"), Some("terminate")] {
                let injected = island_click_injected(0, (1182, 42), 1_020, Some(hook));
                assert!(
                    injected,
                    "an untagged injected click must be classified injected"
                );
                assert_eq!(
                    control_effect(action, injected, state),
                    ControlEffect::None,
                    "a hook-classified injected {action:?} click in {state} must do nothing"
                );
            }
        }
    }

    /// The hook's verdict is used only for the event it belongs to.
    #[test]
    fn the_hook_verdict_applies_only_to_its_own_event() {
        let human = LeftEvent {
            injected: false,
            x: 1182,
            y: 42,
            at_mono_ms: 1_000,
        };
        assert!(
            !island_click_injected(0, (1182, 42), 1_020, Some(human)),
            "a human event must stay human"
        );
        let injected = LeftEvent {
            injected: true,
            x: 1182,
            y: 42,
            at_mono_ms: 1_000,
        };
        assert!(
            !island_click_injected(0, (1183, 42), 1_020, Some(injected)),
            "a different point is a different event"
        );
        assert!(
            !island_click_injected(
                0,
                (1182, 42),
                1_000 + HOOK_VERDICT_WINDOW_MS + 1,
                Some(injected)
            ),
            "a stale verdict must not classify a later click"
        );
        assert!(
            !island_click_injected(0, (1182, 42), 1_020, None),
            "without a verdict the click is classified by its own extra info"
        );
        assert!(
            island_click_injected(crate::windows::inject::INJECT_TAG, (1182, 42), 1_020, None),
            "the product's own tag must classify the click even without a verdict"
        );
    }

    /// The point the island compares against the hook is the screen point, never the
    /// window-local one. The hook reports physical screen coordinates; a local point
    /// would never match and an untagged injected click would act on the button.
    #[test]
    fn the_island_compares_the_hook_verdict_in_screen_coordinates() {
        let display = rect(0, 0, 1920, 1080);
        let layout = Layout::new(1.0);
        let island = island_rect(&display, &layout);
        let origin = (island.left, island.top);
        let transform = Transform::identity();
        for (circle, action) in [(layout.pause, "pause"), (layout.stop, "terminate")] {
            let (x, y) = transform.apply(&layout, circle.cx, circle.cy);
            let local = (x.round() as i32, y.round() as i32);
            assert_eq!(
                control_at(&layout, &transform, local.0, local.1),
                Some(action)
            );
            let screen = island_screen_point(origin, local);
            let hook = LeftEvent {
                injected: true,
                x: screen.0,
                y: screen.1,
                at_mono_ms: 1_000,
            };
            assert!(
                island_click_injected(0, screen, 1_030, Some(hook)),
                "an untagged injected click on {action} must be classified injected"
            );
            // The local point must not be what gets compared: it would not match.
            assert_ne!(
                local, screen,
                "the button must not sit at the window origin"
            );
            assert!(
                !island_click_injected(0, local, 1_030, Some(hook)),
                "comparing the local point would miss the injected click"
            );
        }
    }

    /// The island classifies injection exactly the way the low-level watcher does.
    #[test]
    fn injection_is_classified_the_way_the_watcher_classifies_it() {
        assert!(
            !click_is_injected(0),
            "hardware input carries no extra info"
        );
        assert!(click_is_injected(LLMHF_INJECTED as usize));
        assert!(click_is_injected(crate::windows::inject::INJECT_TAG));
        assert!(island_click_injected(
            crate::windows::inject::INJECT_TAG,
            (1182, 42),
            1_020,
            None
        ));
        assert!(!click_is_injected(0x1234_5678));
        assert!(
            !click_is_injected(2),
            "the lower-integrity bit alone is not part of the watcher's criterion"
        );
    }
}
