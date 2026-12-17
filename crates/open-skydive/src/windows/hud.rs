//! Runtime HUD. All HWNDs and GDI resources belong to one UI thread.
//! Border and AI pointer windows are click-through; only the island accepts input.
use crate::{
    security::Gate,
    types::{ErrorCode, Result, SkydiveError},
    visual::{HudState, ISLAND_HEIGHT, ISLAND_WIDTH, border_color, control_at},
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
    sync::{
        Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

thread_local! { static UI_GATE: RefCell<Option<Gate>> = const { RefCell::new(None) }; }
const CLASS: &str = "OpenSkydiveRuntimeHud";
const THICKNESS: i32 = 5;
enum Request {
    Update(Value),
    Capture(bool),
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
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("skydive-runtime-hud".into())
            .spawn(move || run(gate, rx, ready_tx))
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

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Only the island is tagged. Border/pointer windows never intercept input.
    if msg == WM_LBUTTONUP && unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } == 1 {
        let x = (l.0 as u16) as i16 as i32;
        let y = ((l.0 >> 16) as u16) as i16 as i32;
        if let Some(action) = control_at(x, y) {
            UI_GATE.with(|slot| {
                if let Some(gate) = slot.borrow().as_ref() {
                    if action == "pause" {
                        if gate.status().state == "PAUSED" {
                            let _ = gate.resume();
                        } else {
                            gate.pause_at("hud_pause", super::mono_ms());
                        }
                    } else {
                        gate.terminate_at("hud_terminate", super::mono_ms());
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
            SetBkMode(memory, TRANSPARENT);
            let _ = SelectObject(memory, GetStockObject(DEFAULT_GUI_FONT));
            Ok(Self {
                hwnd,
                screen,
                memory,
                bitmap,
                previous,
                bits: bits as *mut u8,
                rect,
            })
        }
    }
    fn width(&self) -> i32 {
        self.rect.right - self.rect.left
    }
    fn height(&self) -> i32 {
        self.rect.bottom - self.rect.top
    }
    fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the live top-down 32-bit DIB has exactly width*height pixels.
        unsafe {
            std::slice::from_raw_parts_mut(self.bits, (self.width() * self.height() * 4) as usize)
        }
    }
    fn clear(&mut self) {
        self.pixels().fill(0);
    }
    fn fill(&mut self, r: RECT, bgr: (u8, u8, u8)) {
        let (w, h) = (self.width(), self.height());
        let px = self.pixels();
        for y in r.top.max(0)..r.bottom.min(h) {
            for x in r.left.max(0)..r.right.min(w) {
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&[bgr.0, bgr.1, bgr.2, 255]);
            }
        }
    }
    fn text(&mut self, text: &str, r: RECT, color: u32) {
        let mut text = super::display::wide(text);
        let mut rect = r;
        // SAFETY: drawing only into the owned memory DC.
        unsafe {
            SetTextColor(self.memory, COLORREF(color));
            DrawTextW(
                self.memory,
                &mut text,
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
        // GDI text clears alpha; restore alpha only inside this opaque text region.
        let w = self.width();
        let h = self.height();
        let px = self.pixels();
        for y in r.top.max(0)..r.bottom.min(h) {
            for x in r.left.max(0)..r.right.min(w) {
                px[((y * w + x) * 4 + 3) as usize] = 255;
            }
        }
    }
    fn present(&self) -> Result<()> {
        let point = POINT {
            x: self.rect.left,
            y: self.rect.top,
        };
        let size = SIZE {
            cx: self.width(),
            cy: self.height(),
        };
        let src = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1,
        };
        // SAFETY: all handles live on this thread; dimensions match the DIB.
        unsafe {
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
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                point.x,
                point.y,
                size.cx,
                size.cy,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        Ok(())
    }
    fn hide(&self) {
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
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
struct View {
    borders: Vec<Layer>,
    island: Layer,
    pointer: Layer,
    state: HudState,
    preview: bool,
    click_at: Option<Instant>,
    frames: u64,
    include: bool,
    last_error: Option<String>,
}
impl View {
    fn create() -> Result<Self> {
        super::display::set_per_monitor_v2()?;
        let displays = super::display::enumerate()?;
        let primary = displays.iter().find(|d| d.primary).unwrap_or(&displays[0]);
        let mut borders = Vec::new();
        for display in &displays {
            let r = display.physical;
            let t = THICKNESS;
            for area in [
                rect(r.left, r.top, r.right, r.top + t),
                rect(r.left, r.bottom - t, r.right, r.bottom),
                rect(r.left, r.top + t, r.left + t, r.bottom - t),
                rect(r.right - t, r.top + t, r.right, r.bottom - t),
            ] {
                borders.push(Layer::new(area, false)?);
            }
        }
        let x = primary.physical.left + (primary.physical_width() as i32 - ISLAND_WIDTH) / 2;
        let y = primary.physical.top + 20;
        Ok(Self {
            borders,
            island: Layer::new(rect(x, y, x + ISLAND_WIDTH, y + ISLAND_HEIGHT), true)?,
            pointer: Layer::new(rect(0, 0, 64, 80), false)?,
            state: HudState::default(),
            preview: false,
            click_at: None,
            frames: 0,
            include: false,
            last_error: None,
        })
    }
    fn capture(&mut self, include: bool) -> Result<()> {
        for layer in self.borders.iter().chain([&self.island, &self.pointer]) {
            if let Err(e) = layer.affinity(include) {
                for layer in self.borders.iter().chain([&self.island, &self.pointer]) {
                    let _ = layer.affinity(false);
                }
                self.include = false;
                return Err(e);
            }
        }
        self.include = include;
        Ok(())
    }
    fn draw(&mut self, gate: &Gate) -> Result<()> {
        let status = gate.status();
        if !self.preview && !status.drive_enabled {
            for layer in self.borders.iter().chain([&self.island, &self.pointer]) {
                layer.hide();
            }
            return Ok(());
        }
        self.frames += 1;
        let active = status.drive_enabled;
        if active || status.state == "DRY_RUN" {
            for layer in &mut self.borders {
                layer.fill(
                    rect(0, 0, layer.width(), layer.height()),
                    border_color(super::mono_ms()),
                );
                layer.present()?;
            }
        } else {
            for layer in &self.borders {
                layer.hide();
            }
        }
        self.island.clear();
        // Pill silhouette with transparent rounded corners.
        for y in 0..ISLAND_HEIGHT {
            let edge = if y < 16 {
                16 - y
            } else if y >= 64 {
                y - 63
            } else {
                0
            };
            self.island
                .fill(rect(edge, y, ISLAND_WIDTH - edge, y + 1), (29, 25, 24));
        }
        self.island.fill(
            rect(20, 25, 26, 55),
            if active {
                (230, 204, 72)
            } else {
                (112, 112, 112)
            },
        );
        let label = if active {
            "AI CONTROL"
        } else if status.state == "DRY_RUN" {
            "OBSERVE / PREVIEW"
        } else {
            &status.state
        };
        self.island.text(label, rect(40, 10, 430, 32), 0x00E7CE71);
        self.island
            .text(&self.state.text, rect(40, 34, 430, 68), 0x00F5F4F2);
        let (toggle_label, toggle_colour) = if status.state == "PAUSED" {
            ("Resume", (60, 120, 60))
        } else {
            ("Pause", (73, 65, 55))
        };
        self.island.fill(rect(448, 12, 512, 68), toggle_colour);
        self.island
            .text(toggle_label, rect(457, 12, 510, 68), 0x00FFFFFF);
        self.island.fill(rect(528, 12, 592, 68), (69, 55, 125));
        self.island.text("Stop", rect(540, 12, 590, 68), 0x00FFFFFF);
        self.island.present()?;
        if let Some((x, y)) = self.state.pointer.filter(|_| active || self.preview) {
            self.pointer.clear();
            // Bright, independent AI arrow; it never moves the user's hardware cursor.
            for row in 4..37 {
                let width = ((row - 4) * 2 / 3).max(3);
                self.pointer
                    .fill(rect(4, row, 4 + width, row + 1), (245, 218, 103));
            }
            self.pointer.text("AI", rect(6, 42, 35, 61), 0x00FFFFFF);
            if let Some(at) = self
                .click_at
                .filter(|at| at.elapsed() < Duration::from_millis(600))
            {
                let radius = 12 + (at.elapsed().as_millis() / 30) as i32;
                for yy in 0..64 {
                    for xx in 0..64 {
                        let d = (xx - 30) * (xx - 30) + (yy - 30) * (yy - 30);
                        if d >= radius * radius && d <= (radius + 2) * (radius + 2) {
                            self.pointer
                                .fill(rect(xx, yy, xx + 1, yy + 1), (255, 170, 130));
                        }
                    }
                }
            }
            self.pointer.rect = rect(x, y, x + 64, y + 80);
            self.pointer.present()?;
        } else {
            self.pointer.hide();
        }
        Ok(())
    }
    fn probe(&self, gate: &Gate) -> Value {
        let r = self.island.rect;
        let mut excluded = true;
        let mut through = true;
        for layer in self.borders.iter().chain([&self.island, &self.pointer]) {
            let mut affinity = 0;
            excluded &= unsafe { GetWindowDisplayAffinity(layer.hwnd, &mut affinity) }.is_ok()
                && affinity == WDA_EXCLUDEFROMCAPTURE.0;
        }
        for layer in self.borders.iter().chain([&self.pointer]) {
            through &= unsafe { GetWindowLongW(layer.hwnd, GWL_EXSTYLE) } as u32
                & WS_EX_TRANSPARENT.0
                != 0;
        }
        json!({"visible":unsafe{IsWindowVisible(self.island.hwnd)}.as_bool(),"islandHwnd":self.island.hwnd.0 as i64,"islandTitle":"Open Skydive - agent status","state":gate.status().state,"animationFrames":self.frames,"captureExcluded":excluded,"includeOverlay":self.include,"clickThrough":through,"islandRect":[r.left,r.top,r.right,r.bottom],"text":self.state.text,"pointer":self.state.pointer,"lastRenderError":self.last_error})
    }
}
fn run(gate: Gate, rx: Receiver<Command>, ready: Sender<Result<()>>) {
    UI_GATE.with(|slot| *slot.borrow_mut() = Some(gate.clone()));
    let mut view = match View::create() {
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
        super::pump_messages(64);
        if let Err(e) = view.draw(&gate) {
            view.last_error = Some(e.to_string());
        }
        match rx.recv_timeout(Duration::from_millis(33)) {
            Ok(Command { request, reply }) => {
                let result = match request {
                    Request::Shutdown => break,
                    Request::Capture(include) => view
                        .capture(include)
                        .map(|_| json!({"includeOverlay":include})),
                    Request::Update(args) => view.state.update(&args).and_then(|_| {
                        if let Some((x, y)) = view.state.pointer {
                            super::display::entry_at_physical(x, y)?;
                        }
                        view.preview = true;
                        if view.state.click {
                            view.click_at = Some(Instant::now());
                        }
                        view.draw(&gate)?;
                        Ok(view.probe(&gate))
                    }),
                    Request::Probe => Ok(view.probe(&gate)),
                };
                let _ = reply.send(result);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    UI_GATE.with(|slot| *slot.borrow_mut() = None);
}
