//! Native HUD view model for the aurora-band direction: palette, layout, hit areas,
//! state transitions and frame budgets. No frame pixels or input text are retained here.
use crate::types::{ErrorCode, Result, SkydiveError};
use serde_json::Value;

/// Straight RGB triple. The layered DIB stores it as BGRA; see `render::Canvas`.
pub type Rgb = (u8, u8, u8);

// ---- approved direction B palette -------------------------------------------------
/// 接管中 #FF7A45
pub const ACCENT: Rgb = (0xFF, 0x7A, 0x45);
/// 光带高光 #FFB38A
pub const ACCENT_HI: Rgb = (0xFF, 0xB3, 0x8A);
/// 局部青辉光 #7DD3FC
pub const CYAN: Rgb = (0x7D, 0xD3, 0xFC);
/// 暂停 #FFC24B
pub const PAUSED: Rgb = (0xFF, 0xC2, 0x4B);
/// 终止 #FF4D6D
pub const STOP: Rgb = (0xFF, 0x4D, 0x6D);
/// 终止文字 #FFC2CD
pub const STOP_TEXT: Rgb = (0xFF, 0xC2, 0xCD);
/// 底色 #0B1020
pub const INK: Rgb = (0x0B, 0x10, 0x20);
/// 状态岛正文
pub const TEXT: Rgb = (0xF2, 0xF5, 0xFC);
/// 胶囊底 rgba(22,30,56,.93) 的上端色
pub const ISLAND_TOP: Rgb = (22, 30, 56);
/// 胶囊底的下端色
pub const ISLAND_BOTTOM: Rgb = (11, 16, 32);
/// 胶囊底的 .93 alpha
pub const ISLAND_ALPHA: u8 = 237;
/// 胶囊细边线
pub const ISLAND_EDGE: Rgb = (168, 199, 255);
/// 终止按钮底色
pub const BUTTON_DARK: Rgb = (0x1B, 0x24, 0x40);
/// 主按钮图标色
pub const BUTTON_INK: Rgb = (0x1B, 0x0E, 0x06);

// ---- border geometry --------------------------------------------------------------
/// Solid band thickness at the screen edge, in physical pixels.
pub const BORDER_CORE: i32 = 5;
/// Total depth of one edge strip: band plus outer glow.
pub const BORDER_DEPTH: i32 = 28;
/// Largest inward offset used while the band converges onto the edge.
pub const BORDER_INSET_MAX: f32 = 6.0;
/// Glow strength where it leaves the band.
pub const GLOW_STRENGTH: f32 = 0.55;
/// Entries in the pre-rendered perimeter colour table.
pub const LUT_LEN: usize = 4096;
/// Flow speed in hundredths of a pixel per millisecond (320 px/s).
pub const FLOW_SPEED: i64 = 32;

/// Island pill size at 100% DPI.
///
/// The island is a compact status strip, not a banner: it holds the state mark, the
/// state word, the agent's own text and the two control buttons, and nothing else.
pub const PILL_WIDTH: f32 = 480.0;
pub const PILL_HEIGHT: f32 = 56.0;
/// Radius of the two control buttons at 100% DPI.
pub const BUTTON_RADIUS: f32 = 17.0;
/// Transparent margin around the pill: room for the shadow and for transitions.
pub const ISLAND_MARGIN: f32 = 36.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Circle {
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudState {
    pub text: String,
    pub pointer: Option<(i32, i32)>,
    pub click: bool,
}
impl Default for HudState {
    fn default() -> Self {
        Self {
            text: "Ready to assist".into(),
            pointer: None,
            click: false,
        }
    }
}
impl HudState {
    pub fn update(&mut self, args: &Value) -> Result<()> {
        let mut next = self.clone();
        if let Some(text) = args.get("text") {
            let text = text
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.chars().count() <= 256)
                .ok_or_else(|| invalid("text must contain 1..256 characters"))?;
            next.text = text.into();
        }
        if args.get("pointerX").is_some() || args.get("pointerY").is_some() {
            let coord = |name| {
                args.get(name)
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| {
                        invalid("pointerX and pointerY must both be physical-pixel integers")
                    })
            };
            next.pointer = Some((coord("pointerX")?, coord("pointerY")?));
        }
        next.click = match args.get("click") {
            Some(v) => v
                .as_bool()
                .ok_or_else(|| invalid("click must be boolean"))?,
            None => false,
        };
        *self = next;
        Ok(())
    }
}
fn invalid(message: &str) -> SkydiveError {
    SkydiveError::new(ErrorCode::InvalidRequest, message)
}

// ---- modes and transitions --------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nothing is shown: no session is driving and no visual update arrived yet.
    Hidden,
    /// A visual update arrived while the gate is not driving.
    Preview,
    Active,
    Paused,
    Terminated,
}

/// Map the gate state plus the preview flag onto the visual mode.
pub fn mode_for(state: &str, preview: bool) -> Mode {
    match state {
        "ACTIVE" => Mode::Active,
        "PAUSED" => Mode::Paused,
        "TERMINATED" => Mode::Terminated,
        _ if preview => Mode::Preview,
        _ => Mode::Hidden,
    }
}

pub fn state_word(mode: Mode) -> &'static str {
    match mode {
        Mode::Active | Mode::Preview => "AI 接管中",
        Mode::Paused => "已暂停",
        Mode::Terminated => "已终止",
        Mode::Hidden => "",
    }
}

/// Every visible quantity the renderer interpolates. One value per frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Motion {
    pub border_alpha: f32,
    pub border_saturation: f32,
    pub border_brightness: f32,
    pub border_tint: f32,
    pub border_inset: f32,
    pub glow_alpha: f32,
    pub island_alpha: f32,
    pub island_scale: f32,
    pub island_dy: f32,
    pub pointer_alpha: f32,
    pub pointer_scale: f32,
    pub paused_mix: f32,
    pub stop_mix: f32,
}

impl Motion {
    fn lerp(&self, other: &Motion, t: f32) -> Motion {
        let f = |a: f32, b: f32| a + (b - a) * t;
        Motion {
            border_alpha: f(self.border_alpha, other.border_alpha),
            border_saturation: f(self.border_saturation, other.border_saturation),
            border_brightness: f(self.border_brightness, other.border_brightness),
            border_tint: f(self.border_tint, other.border_tint),
            border_inset: f(self.border_inset, other.border_inset),
            glow_alpha: f(self.glow_alpha, other.glow_alpha),
            island_alpha: f(self.island_alpha, other.island_alpha),
            island_scale: f(self.island_scale, other.island_scale),
            island_dy: f(self.island_dy, other.island_dy),
            pointer_alpha: f(self.pointer_alpha, other.pointer_alpha),
            pointer_scale: f(self.pointer_scale, other.pointer_scale),
            paused_mix: f(self.paused_mix, other.paused_mix),
            stop_mix: f(self.stop_mix, other.stop_mix),
        }
    }
}

/// The pose each mode settles on. Hidden is the pre-entrance pose, so the entrance
/// transition starts exactly where nothing was drawn.
pub fn steady(mode: Mode) -> Motion {
    let base = Motion {
        border_alpha: 1.0,
        border_saturation: 1.0,
        border_brightness: 1.0,
        border_tint: 0.0,
        border_inset: 0.0,
        glow_alpha: 0.85,
        island_alpha: 1.0,
        island_scale: 1.0,
        island_dy: 0.0,
        pointer_alpha: 1.0,
        pointer_scale: 1.0,
        paused_mix: 0.0,
        stop_mix: 0.0,
    };
    match mode {
        Mode::Active | Mode::Preview => base,
        Mode::Paused => Motion {
            border_saturation: 0.25,
            border_brightness: 0.8,
            glow_alpha: 0.22,
            pointer_alpha: 0.75,
            paused_mix: 1.0,
            ..base
        },
        Mode::Terminated => Motion {
            border_alpha: 0.0,
            glow_alpha: 0.0,
            border_tint: 1.0,
            island_alpha: 0.42,
            island_scale: 0.96,
            island_dy: -12.0,
            pointer_alpha: 0.0,
            pointer_scale: 0.3,
            stop_mix: 1.0,
            ..base
        },
        Mode::Hidden => Motion {
            border_alpha: 0.0,
            glow_alpha: 0.0,
            border_inset: BORDER_INSET_MAX,
            island_alpha: 0.0,
            island_scale: 0.94,
            island_dy: -16.0,
            pointer_alpha: 0.0,
            pointer_scale: 0.3,
            ..base
        },
    }
}

/// How long one transition runs, in milliseconds.
pub fn transition_ms(from: Mode, to: Mode) -> u64 {
    match to {
        Mode::Terminated => 900,
        Mode::Paused => 500,
        Mode::Active | Mode::Preview => {
            if from == Mode::Hidden {
                700
            } else {
                500
            }
        }
        Mode::Hidden => 300,
    }
}

fn ease(p: f32) -> f32 {
    if p < 0.5 {
        4.0 * p * p * p
    } else {
        let q = -2.0 * p + 2.0;
        1.0 - q * q * q / 2.0
    }
}

fn bump(p: f32) -> f32 {
    let s = (std::f32::consts::PI * p).sin();
    s * s
}

/// Interpolate from an arbitrary pose into `to`.
///
/// The endpoints are exact: p=0 returns `from` unchanged and p=1 returns the steady
/// pose of `to`, so neither end of a transition pops. The overlays in between are
/// smooth bumps that vanish at both ends.
pub fn motion_between(from: &Motion, to: Mode, p: f32) -> Motion {
    let p = p.clamp(0.0, 1.0);
    if p <= 0.0 {
        return *from;
    }
    let target = steady(to);
    if p >= 1.0 {
        return target;
    }
    let mut m = from.lerp(&target, ease(p));
    match to {
        Mode::Paused => {
            // 暂停：边框降噪、辉光收窄、状态岛回弹、指针静默
            let dip = bump(p);
            m.border_alpha *= 1.0 - 0.65 * dip;
            m.glow_alpha *= 1.0 - 0.75 * dip;
            m.island_scale *= 1.0 - 0.025 * dip;
            m.pointer_alpha *= 1.0 - 0.55 * dip;
        }
        Mode::Terminated => {
            // 终止：先闪红，再收束退场
            m.border_tint =
                from.border_tint + (1.0 - from.border_tint) * (p / 0.22).clamp(0.0, 1.0);
            let flash = bump((p / 0.44).clamp(0.0, 1.0));
            m.island_scale *= 1.0 + 0.03 * flash;
            m.glow_alpha *= 1.0 + 0.5 * flash;
        }
        Mode::Active | Mode::Preview => {
            // 开始接管 / 恢复：辉光略微过冲后落定
            m.glow_alpha *= 1.0 + 0.12 * bump(p);
        }
        Mode::Hidden => {}
    }
    m
}

/// Convenience wrapper for a transition between two modes.
pub fn motion(from: Mode, to: Mode, p: f32) -> Motion {
    motion_between(&steady(from), to, p)
}

/// Island colour for a pose: active orange, paused amber, terminated red.
pub fn state_color(paused_mix: f32, stop_mix: f32) -> Rgb {
    mix(mix(ACCENT, PAUSED, paused_mix), STOP, stop_mix)
}

/// Word colour for a pose; the terminated word uses the softer pink.
pub fn word_color(paused_mix: f32, stop_mix: f32) -> Rgb {
    mix(mix(ACCENT, PAUSED, paused_mix), STOP_TEXT, stop_mix)
}

fn mix_channel(a: u8, b: u8, t: f32) -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
        .round()
        .clamp(0.0, 255.0) as u8
}
/// Linear mix that is exact at both ends.
pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    if t <= 0.0 {
        return a;
    }
    if t >= 1.0 {
        return b;
    }
    (
        mix_channel(a.0, b.0, t),
        mix_channel(a.1, b.1, t),
        mix_channel(a.2, b.2, t),
    )
}
fn luminance(c: Rgb) -> u8 {
    (0.2126 * f32::from(c.0) + 0.7152 * f32::from(c.1) + 0.0722 * f32::from(c.2))
        .round()
        .clamp(0.0, 255.0) as u8
}
fn scale(c: Rgb, k: f32) -> Rgb {
    let f = |v: u8| (f32::from(v) * k).round().clamp(0.0, 255.0) as u8;
    (f(c.0), f(c.1), f(c.2))
}

// ---- layout, transform and hit areas ----------------------------------------------

/// Island geometry in window-local physical pixels.
#[derive(Clone, Debug)]
pub struct Layout {
    pub scale: f32,
    pub window: Rect,
    pub pill: Rect,
    pub radius: f32,
    pub mark: Circle,
    pub dot: Circle,
    pub word: Rect,
    pub text: Rect,
    pub pause: Circle,
    pub stop: Circle,
}

impl Layout {
    pub fn new(scale: f32) -> Self {
        let s = scale.clamp(0.5, 4.0);
        let margin = (ISLAND_MARGIN * s).round() as i32;
        let pw = (PILL_WIDTH * s).round() as i32;
        let ph = (PILL_HEIGHT * s).round() as i32;
        let pill = Rect {
            x: margin,
            y: margin,
            w: pw,
            h: ph,
        };
        let cy = pill.y as f32 + ph as f32 / 2.0;
        let r = BUTTON_RADIUS * s;
        let stop_cx = pill.x as f32 + pw as f32 - 11.0 * s - r;
        let pause_cx = stop_cx - 2.0 * r - 7.0 * s;
        let text_x = pill.x + (136.0 * s).round() as i32;
        let text_right = (pause_cx - r - 12.0 * s).floor() as i32;
        Self {
            scale: s,
            window: Rect {
                x: 0,
                y: 0,
                w: pw + 2 * margin,
                h: ph + 2 * margin,
            },
            pill,
            radius: ph as f32 / 2.0,
            mark: Circle {
                cx: pill.x as f32 + 24.0 * s,
                cy,
                r: 7.0 * s,
            },
            dot: Circle {
                cx: pill.x as f32 + 47.0 * s,
                cy,
                r: 4.0 * s,
            },
            word: Rect {
                x: pill.x + (56.0 * s).round() as i32,
                y: pill.y + ((ph as f32 - 18.0 * s) / 2.0).round() as i32,
                w: (78.0 * s).round() as i32,
                h: (18.0 * s).round() as i32,
            },
            text: Rect {
                x: text_x,
                y: pill.y + ((ph as f32 - 22.0 * s) / 2.0).round() as i32,
                w: (text_right - text_x).max(8),
                h: (22.0 * s).round() as i32,
            },
            pause: Circle {
                cx: pause_cx,
                cy,
                r,
            },
            stop: Circle { cx: stop_cx, cy, r },
        }
    }

    pub fn pill_center(&self) -> (f32, f32) {
        (
            self.pill.x as f32 + self.pill.w as f32 / 2.0,
            self.pill.y as f32 + self.pill.h as f32 / 2.0,
        )
    }

    /// The pill rectangle after a pose transform.
    pub fn pill_transformed(&self, t: &Transform) -> Rect {
        let (x0, y0) = t.apply(self, self.pill.x as f32, self.pill.y as f32);
        let (x1, y1) = t.apply(
            self,
            (self.pill.x + self.pill.w) as f32,
            (self.pill.y + self.pill.h) as f32,
        );
        Rect {
            x: x0.round() as i32,
            y: y0.round() as i32,
            w: (x1 - x0).round() as i32,
            h: (y1 - y0).round() as i32,
        }
    }
}

/// The island pose: scale about the pill centre plus a vertical shift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    pub scale: f32,
    pub dy: f32,
}

impl Transform {
    pub fn identity() -> Self {
        Self {
            scale: 1.0,
            dy: 0.0,
        }
    }
    pub fn from_motion(m: &Motion) -> Self {
        Self {
            scale: m.island_scale,
            dy: m.island_dy,
        }
    }
    /// Window-local point -> where the renderer paints it.
    pub fn apply(&self, layout: &Layout, x: f32, y: f32) -> (f32, f32) {
        let (cx, cy) = layout.pill_center();
        (
            cx + (x - cx) * self.scale,
            cy + (y - cy) * self.scale + self.dy,
        )
    }
    /// Where the renderer paints -> window-local point.
    pub fn invert(&self, layout: &Layout, x: f32, y: f32) -> (f32, f32) {
        let (cx, cy) = layout.pill_center();
        let s = if self.scale.abs() < 1.0e-6 {
            1.0
        } else {
            self.scale
        };
        (cx + (x - cx) / s, cy + (y - cy - self.dy) / s)
    }
}

/// Island-local physical pixels. Non-button content never triggers a control.
///
/// The point is first mapped back through the pose the renderer used, so the hit
/// area is exactly the painted button at every moment of every transition.
///
/// The rasteriser samples coverage at pixel centres, so the cursor position is
/// sampled the same way, and the radius covers the half-pixel antialiasing fringe:
/// every pixel the renderer paints belongs to the button, and nothing beyond it does.
pub fn control_at(layout: &Layout, transform: &Transform, x: i32, y: i32) -> Option<&'static str> {
    let (lx, ly) = transform.invert(layout, x as f32 + 0.5, y as f32 + 0.5);
    for (circle, action) in [(&layout.pause, "pause"), (&layout.stop, "terminate")] {
        let dx = lx - circle.cx;
        let dy = ly - circle.cy;
        let reach = circle.r + 0.5;
        if dx * dx + dy * dy < reach * reach {
            return Some(action);
        }
    }
    None
}

/// The geometry of the pause sign: two bars of `bar` pixels, `tall` pixels high,
/// separated by `clear_gap` clear pixels.
///
/// The clear gap is the whole point: two bars that touch read as one thick line,
/// so the gap is kept wide enough that they stay two bars at every scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PauseIcon {
    pub bar: i32,
    pub tall: i32,
    /// The clear pixels between the two bars.
    pub clear_gap: i32,
}

impl PauseIcon {
    /// The left edge of each bar, relative to the button centre.
    ///
    /// The offsets are derived from the clear gap, so the two bars are always
    /// exactly `clear_gap` pixels apart and never overlap, however the total
    /// width rounds at a given scale.
    pub fn offsets(&self) -> [i32; 2] {
        let total = 2 * self.bar + self.clear_gap;
        let left = -(total / 2);
        [left, left + self.bar + self.clear_gap]
    }
}

/// The pause sign at a given scale.
pub fn pause_icon(scale: f32) -> PauseIcon {
    let s = scale.clamp(0.5, 4.0);
    PauseIcon {
        bar: (3.5 * s).round().max(2.0) as i32,
        tall: (15.0 * s).round().max(5.0) as i32,
        clear_gap: (4.0 * s).round().max(2.0) as i32,
    }
}

/// The stop sign at a given scale: a square of `side` pixels.
pub fn stop_icon_side(scale: f32) -> i32 {
    let s = scale.clamp(0.5, 4.0);
    (9.0 * s).round().max(4.0) as i32
}

/// True when the point falls inside the painted pill, so the island keeps the click.
pub fn pill_contains(layout: &Layout, transform: &Transform, x: i32, y: i32) -> bool {
    let (lx, ly) = transform.invert(layout, x as f32 + 0.5, y as f32 + 0.5);
    let p = &layout.pill;
    let (left, top) = (p.x as f32, p.y as f32);
    let (right, bottom) = ((p.x + p.w) as f32, (p.y + p.h) as f32);
    if lx < left || lx > right || ly < top || ly > bottom {
        return false;
    }
    let r = layout.radius;
    let dx = (lx - (left + right) / 2.0).abs() - ((right - left) / 2.0 - r);
    let dy = (ly - (top + bottom) / 2.0).abs() - ((bottom - top) / 2.0 - r);
    if dx <= 0.0 || dy <= 0.0 {
        return true;
    }
    dx * dx + dy * dy <= r * r
}

// ---- flowing band ----------------------------------------------------------------

fn gradient(t: f32) -> Rgb {
    // Plateaus at each stop keep the approved colours exactly present in the table,
    // and keep the cyan a local glow rather than a rainbow.
    const STOPS: [(f32, Rgb); 8] = [
        (0.00, ACCENT),
        (0.06, ACCENT),
        (0.20, ACCENT_HI),
        (0.26, ACCENT_HI),
        (0.38, CYAN),
        (0.44, CYAN),
        (0.60, ACCENT),
        (1.00, ACCENT),
    ];
    for pair in STOPS.windows(2) {
        let (t0, c0) = pair[0];
        let (t1, c1) = pair[1];
        if t >= t0 && t <= t1 {
            if t1 - t0 <= f32::EPSILON {
                return c0;
            }
            return mix(c0, c1, (t - t0) / (t1 - t0));
        }
    }
    ACCENT
}

/// Pre-render the perimeter colour table for one pose.
pub fn border_lut(saturation: f32, brightness: f32, tint: f32) -> Vec<Rgb> {
    (0..LUT_LEN)
        .map(|i| {
            let base = gradient(i as f32 / LUT_LEN as f32);
            let mut c = base;
            if saturation < 1.0 {
                let g = luminance(base);
                c = mix((g, g, g), base, saturation.clamp(0.0, 1.0));
            }
            if (brightness - 1.0).abs() > f32::EPSILON {
                c = scale(c, brightness.clamp(0.0, 1.0));
            }
            if tint > 0.0 {
                c = mix(c, STOP, tint.clamp(0.0, 1.0));
            }
            c
        })
        .collect()
}

/// Depth profile of the solid band alone.
pub fn band_profile() -> Vec<u8> {
    (0..BORDER_DEPTH)
        .map(|d| if d < BORDER_CORE { 255 } else { 0 })
        .collect()
}

fn falloff(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    (1.0 - t) * (1.0 - t)
}

/// Depth profile of the outer glow alone, indexed by absolute depth.
pub fn glow_profile() -> Vec<u8> {
    let span = (BORDER_DEPTH - BORDER_CORE - 1).max(1) as f32;
    (0..BORDER_DEPTH)
        .map(|d| {
            if d < BORDER_CORE {
                0
            } else {
                let t = (d - BORDER_CORE) as f32 / span;
                (GLOW_STRENGTH * falloff(t) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8
            }
        })
        .collect()
}

/// Combined band-plus-glow depth profile for one pose.
///
/// `inset` moves the band inward from the screen edge, which is how the entrance
/// converges onto the edge.
pub fn strip_profile(brightness: f32, alpha: f32, inset: f32) -> Vec<u8> {
    let inset = inset
        .round()
        .clamp(0.0, (BORDER_DEPTH - BORDER_CORE) as f32);
    let span = (BORDER_DEPTH as f32 - BORDER_CORE as f32 - inset).max(1.0);
    let k = brightness.clamp(0.0, 1.0) * alpha.clamp(0.0, 1.0);
    (0..BORDER_DEPTH)
        .map(|d| {
            let d = d as f32;
            let raw = if d < inset {
                0.0
            } else if d < inset + BORDER_CORE as f32 {
                1.0
            } else {
                GLOW_STRENGTH * falloff((d - inset - BORDER_CORE as f32) / span)
            };
            (raw * k * 255.0).round().clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// Wrap a perimeter position into `0..perimeter`.
pub fn perimeter_index(pos: i64, perimeter: i64) -> usize {
    pos.rem_euclid(perimeter.max(1)).max(0) as usize
}

/// How far the band has flowed at `now_ms`, in perimeter pixels.
pub fn flow_offset(now_ms: u64, perimeter: i64) -> i64 {
    ((now_ms as i64 * FLOW_SPEED) / 100).rem_euclid(perimeter.max(1))
}

// ---- frame budgets ---------------------------------------------------------------

/// Redraw interval of the border in milliseconds; 0 means the state is static.
///
/// The steady flow runs at 12 fps rather than 24. Measured on this machine with every
/// frame actually reaching the screen, one band frame costs about 1.28 ms including its
/// four layered-window presents, so 24 fps spent about 3% of a core on the band alone
/// and pushed a takeover that stays up for minutes past the 1-3% budget. A transition
/// still runs at 30 fps, because that is where the motion is fastest and it lasts under
/// a second.
///
/// This is a deliberate downgrade of steady-state smoothness for cost: the flow is
/// slower, the colours and the geometry are unchanged.
pub fn border_interval_ms(mode: Mode, transitioning: bool) -> u64 {
    if transitioning {
        return 33;
    }
    match mode {
        Mode::Active | Mode::Preview => 83,
        _ => 0,
    }
}

/// Redraw interval of the island in milliseconds; 0 means the state is static.
///
/// The steady breathing cycle runs at 6 fps. Measured with every frame actually
/// reaching the screen, one island frame costs about 1.19 ms on the 125% display, so
/// 10 fps alone spent 1.2% of a core and pushed a long-running takeover past the 1-3%
/// budget. The breathing pulse has a 1.6 s period, so six frames per cycle still reads
/// as a pulse; the aurora band, which carries the fast motion, keeps its own rate.
pub fn island_interval_ms(mode: Mode, transitioning: bool) -> u64 {
    if transitioning {
        return 33;
    }
    match mode {
        Mode::Active | Mode::Preview => 166,
        _ => 0,
    }
}

/// Redraw interval of the AI pointer in milliseconds; 0 means the state is static.
pub fn pointer_interval_ms(mode: Mode, transitioning: bool, moving: bool) -> u64 {
    if transitioning || moving {
        return 33;
    }
    match mode {
        Mode::Active | Mode::Preview => 83,
        _ => 0,
    }
}
