//! Software rasteriser for the layered HUD: analytic antialiasing, premultiplied BGRA
//! and a clip rectangle for dirty-region redraw. No Windows API and no dependencies.
use crate::visual::{Circle, Rect, Rgb};

/// Premultiplied BGRA pixel buffer, ready for `UpdateLayeredWindow` with ULW_ALPHA.
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
    clip: (usize, usize, usize, usize),
}

fn sd_rounded_rect(rect: Rect, radius: f32, x: f32, y: f32) -> f32 {
    let (left, top) = (rect.x as f32, rect.y as f32);
    let (right, bottom) = ((rect.x + rect.w) as f32, (rect.y + rect.h) as f32);
    let radius = radius.clamp(0.0, ((right - left).min(bottom - top)) / 2.0);
    let cx = (left + right) / 2.0;
    let cy = (top + bottom) / 2.0;
    let dx = (x - cx).abs() - ((right - left) / 2.0 - radius);
    let dy = (y - cy).abs() - ((bottom - top) / 2.0 - radius);
    let outside = (dx.max(0.0) * dx.max(0.0) + dy.max(0.0) * dy.max(0.0)).sqrt();
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius
}

/// Antialiased coverage of one sample point against a rounded rectangle.
pub fn coverage_rounded_rect(rect: Rect, radius: f32, x: f32, y: f32) -> f32 {
    (0.5 - sd_rounded_rect(rect, radius, x, y)).clamp(0.0, 1.0)
}

/// Antialiased coverage of one sample point against a circle.
pub fn coverage_circle(circle: Circle, x: f32, y: f32) -> f32 {
    let d = ((x - circle.cx) * (x - circle.cx) + (y - circle.cy) * (y - circle.cy)).sqrt();
    (0.5 - (d - circle.r)).clamp(0.0, 1.0)
}

fn sd_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (px, py) = (p.0 - a.0, p.1 - a.1);
    let (bx, by) = (b.0 - a.0, b.1 - a.1);
    let len2 = bx * bx + by * by;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        ((px * bx + py * by) / len2).clamp(0.0, 1.0)
    };
    let (dx, dy) = (px - bx * t, py - by * t);
    (dx * dx + dy * dy).sqrt()
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0; width * height * 4],
            clip: (0, 0, width, height),
        }
    }

    /// Restrict every primitive to one rectangle; this is the dirty region.
    pub fn set_clip(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        self.clip = (x.min(self.width), y.min(self.height), x1, y1);
    }

    pub fn reset_clip(&mut self) {
        self.clip = (0, 0, self.width, self.height);
    }

    pub fn clip(&self) -> (usize, usize, usize, usize) {
        self.clip
    }

    fn inside(&self, x: usize, y: usize) -> bool {
        x >= self.clip.0 && x < self.clip.2 && y >= self.clip.1 && y < self.clip.3
    }

    pub fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        let i = (y * self.width + x) * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    pub fn clear(&mut self) {
        let (x0, y0, x1, y1) = self.clip;
        for y in y0..y1 {
            let start = (y * self.width + x0) * 4;
            let end = (y * self.width + x1) * 4;
            self.data[start..end].fill(0);
        }
    }

    /// Write one premultiplied pixel without blending; used for pre-rendered tiles.
    pub fn put(&mut self, x: usize, y: usize, color: Rgb, alpha: u8) {
        if !self.inside(x, y) {
            return;
        }
        let a = u32::from(alpha);
        let i = (y * self.width + x) * 4;
        let scale = |v: u8| ((u32::from(v) * a + 127) / 255) as u8;
        self.data[i] = scale(color.2);
        self.data[i + 1] = scale(color.1);
        self.data[i + 2] = scale(color.0);
        self.data[i + 3] = alpha;
    }

    /// Copy one rectangle from another canvas of the same size; the dirty-region
    /// restore used when only a small part of a layer changes.
    pub fn copy_rect_from(&mut self, src: &Canvas, x: usize, y: usize, w: usize, h: usize) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for row in y..y1 {
            let start = (row * self.width + x) * 4;
            let end = (row * self.width + x1) * 4;
            let from = (row * src.width + x) * 4;
            self.data[start..end].copy_from_slice(&src.data[from..from + (end - start)]);
        }
    }

    /// Blend one colour over the buffer with a coverage in 0..1.
    pub fn blend_coverage(&mut self, x: usize, y: usize, color: Rgb, coverage: f32) {
        let sa = coverage.clamp(0.0, 1.0);
        if sa <= 0.0 || !self.inside(x, y) {
            return;
        }
        let i = (y * self.width + x) * 4;
        let da = f32::from(self.data[i + 3]) / 255.0;
        let out_a = sa + da * (1.0 - sa);
        let channel = |src: u8, dst: u8| -> u8 {
            (f32::from(src) * sa + f32::from(dst) * (1.0 - sa))
                .round()
                .clamp(0.0, 255.0) as u8
        };
        let alpha = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[i] = channel(color.2, self.data[i]).min(alpha);
        self.data[i + 1] = channel(color.1, self.data[i + 1]).min(alpha);
        self.data[i + 2] = channel(color.0, self.data[i + 2]).min(alpha);
        self.data[i + 3] = alpha;
    }

    /// Blend one opaque-alpha pixel.
    pub fn blend(&mut self, x: usize, y: usize, color: Rgb, alpha: u8) {
        self.blend_coverage(x, y, color, f32::from(alpha) / 255.0);
    }

    fn each_sample(
        &mut self,
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
        mut f: impl FnMut(&mut Self, usize, usize, f32, f32),
    ) {
        let (cx0, cy0, cx1, cy1) = self.clip;
        let x0 = (left.floor().max(0.0) as usize).max(cx0);
        let y0 = (top.floor().max(0.0) as usize).max(cy0);
        let x1 = (right.ceil().max(0.0) as usize).min(cx1);
        let y1 = (bottom.ceil().max(0.0) as usize).min(cy1);
        for y in y0..y1 {
            for x in x0..x1 {
                f(self, x, y, x as f32 + 0.5, y as f32 + 0.5);
            }
        }
    }

    pub fn fill_rounded_rect(&mut self, rect: Rect, radius: f32, top: Rgb, bottom: Rgb, alpha: u8) {
        let (left, t, right, b) = (
            rect.x as f32,
            rect.y as f32,
            (rect.x + rect.w) as f32,
            (rect.y + rect.h) as f32,
        );
        let span = (b - t).max(1.0);
        let a = f32::from(alpha) / 255.0;
        self.each_sample(
            left - 1.0,
            t - 1.0,
            right + 1.0,
            b + 1.0,
            |canvas, x, y, px, py| {
                let coverage = coverage_rounded_rect(rect, radius, px, py);
                if coverage > 0.0 {
                    let k = ((py - t) / span).clamp(0.0, 1.0);
                    let c = crate::visual::mix(top, bottom, k);
                    canvas.blend_coverage(x, y, c, coverage * a);
                }
            },
        );
    }

    pub fn stroke_rounded_rect(
        &mut self,
        rect: Rect,
        radius: f32,
        width: f32,
        color: Rgb,
        alpha: u8,
    ) {
        let (left, t, right, b) = (
            rect.x as f32,
            rect.y as f32,
            (rect.x + rect.w) as f32,
            (rect.y + rect.h) as f32,
        );
        let half = width / 2.0;
        let a = f32::from(alpha) / 255.0;
        self.each_sample(
            left - half - 1.0,
            t - half - 1.0,
            right + half + 1.0,
            b + half + 1.0,
            |canvas, x, y, px, py| {
                let sd = sd_rounded_rect(rect, radius, px, py).abs();
                let coverage = (0.5 + (half - sd)).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    canvas.blend_coverage(x, y, color, coverage * a);
                }
            },
        );
    }

    pub fn fill_circle(&mut self, circle: Circle, color: Rgb, alpha: u8) {
        let a = f32::from(alpha) / 255.0;
        self.each_sample(
            circle.cx - circle.r - 1.0,
            circle.cy - circle.r - 1.0,
            circle.cx + circle.r + 1.0,
            circle.cy + circle.r + 1.0,
            |canvas, x, y, px, py| {
                let coverage = coverage_circle(circle, px, py);
                if coverage > 0.0 {
                    canvas.blend_coverage(x, y, color, coverage * a);
                }
            },
        );
    }

    pub fn stroke_circle(&mut self, circle: Circle, width: f32, color: Rgb, alpha: u8) {
        let half = width / 2.0;
        let a = f32::from(alpha) / 255.0;
        let outer = circle.r + half + 1.0;
        self.each_sample(
            circle.cx - outer,
            circle.cy - outer,
            circle.cx + outer,
            circle.cy + outer,
            |canvas, x, y, px, py| {
                let d = ((px - circle.cx) * (px - circle.cx) + (py - circle.cy) * (py - circle.cy))
                    .sqrt();
                let coverage = (0.5 + (half - (d - circle.r).abs())).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    canvas.blend_coverage(x, y, color, coverage * a);
                }
            },
        );
    }

    /// Antialiased closed polygon outline.
    pub fn stroke_polygon(&mut self, points: &[(f32, f32)], width: f32, color: Rgb, alpha: u8) {
        if points.len() < 2 {
            return;
        }
        let half = width / 2.0;
        let a = f32::from(alpha) / 255.0;
        let (mut left, mut top) = (f32::MAX, f32::MAX);
        let (mut right, mut bottom) = (f32::MIN, f32::MIN);
        for (x, y) in points {
            left = left.min(*x);
            top = top.min(*y);
            right = right.max(*x);
            bottom = bottom.max(*y);
        }
        self.each_sample(
            left - half - 1.0,
            top - half - 1.0,
            right + half + 1.0,
            bottom + half + 1.0,
            |canvas, x, y, px, py| {
                let mut best = f32::MAX;
                for i in 0..points.len() {
                    let p = points[i];
                    let q = points[(i + 1) % points.len()];
                    best = best.min(sd_segment((px, py), p, q));
                }
                let coverage = (0.5 + (half - best)).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    canvas.blend_coverage(x, y, color, coverage * a);
                }
            },
        );
    }

    /// Antialiased polygon fill, even-odd, 4x4 supersampled.
    pub fn fill_polygon(&mut self, points: &[(f32, f32)], color: Rgb, alpha: u8) {
        if points.len() < 3 {
            return;
        }
        let a = f32::from(alpha) / 255.0;
        let (mut left, mut top) = (f32::MAX, f32::MAX);
        let (mut right, mut bottom) = (f32::MIN, f32::MIN);
        for (x, y) in points {
            left = left.min(*x);
            top = top.min(*y);
            right = right.max(*x);
            bottom = bottom.max(*y);
        }
        let inside = |px: f32, py: f32| {
            let mut crossings = false;
            for i in 0..points.len() {
                let (x0, y0) = points[i];
                let (x1, y1) = points[(i + 1) % points.len()];
                if (y0 > py) != (y1 > py) {
                    let at = x0 + (py - y0) / (y1 - y0) * (x1 - x0);
                    if px < at {
                        crossings = !crossings;
                    }
                }
            }
            crossings
        };
        const SUB: usize = 4;
        self.each_sample(left, top, right, bottom, |canvas, x, y, px, py| {
            let mut hits = 0u32;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let ox = (sx as f32 + 0.5) / SUB as f32 - 0.5;
                    let oy = (sy as f32 + 0.5) / SUB as f32 - 0.5;
                    if inside(px + ox, py + oy) {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                canvas.blend_coverage(x, y, color, hits as f32 / (SUB * SUB) as f32 * a);
            }
        });
    }

    /// Soft radial falloff, strongest at the centre and zero at the radius.
    pub fn radial_glow(&mut self, cx: f32, cy: f32, radius: f32, color: Rgb, alpha: u8) {
        if radius <= 0.0 {
            return;
        }
        let a = f32::from(alpha) / 255.0;
        self.each_sample(
            cx - radius,
            cy - radius,
            cx + radius,
            cy + radius,
            |canvas, x, y, px, py| {
                let d = ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt() / radius;
                if d < 1.0 {
                    let k = (1.0 - d) * (1.0 - d);
                    canvas.blend_coverage(x, y, color, k * a);
                }
            },
        );
    }

    /// Tapered streak from `from` (thin, faded) to `to` (full width).
    pub fn streak(&mut self, from: (f32, f32), to: (f32, f32), width: f32, color: Rgb, alpha: u8) {
        let (bx, by) = (to.0 - from.0, to.1 - from.1);
        let len2 = bx * bx + by * by;
        if len2 <= f32::EPSILON {
            return;
        }
        let a = f32::from(alpha) / 255.0;
        let pad = width / 2.0 + 1.0;
        let (left, top) = (from.0.min(to.0) - pad, from.1.min(to.1) - pad);
        let (right, bottom) = (from.0.max(to.0) + pad, from.1.max(to.1) + pad);
        self.each_sample(left, top, right, bottom, |canvas, x, y, px, py| {
            let t = (((px - from.0) * bx + (py - from.1) * by) / len2).clamp(0.0, 1.0);
            let (dx, dy) = (px - (from.0 + bx * t), py - (from.1 + by * t));
            let dist = (dx * dx + dy * dy).sqrt();
            let half = width / 2.0 * t;
            let coverage = (0.5 + (half - dist)).clamp(0.0, 1.0);
            if coverage > 0.0 {
                canvas.blend_coverage(x, y, color, coverage * t * t * a);
            }
        });
    }

    /// Blend a coverage mask (one byte per pixel, row-major) as one colour.
    pub fn blend_mask(
        &mut self,
        mask: &[u8],
        stride: usize,
        at: (usize, usize),
        color: Rgb,
        alpha: u8,
    ) {
        if stride == 0 {
            return;
        }
        let rows = mask.len() / stride;
        let a = f32::from(alpha) / 255.0;
        for row in 0..rows {
            for col in 0..stride {
                let value = mask[row * stride + col];
                if value == 0 {
                    continue;
                }
                self.blend_coverage(at.0 + col, at.1 + row, color, f32::from(value) / 255.0 * a);
            }
        }
    }
}

/// One-off soft shadow mask for a rounded pill, computed analytically.
///
/// `blur` sets how far the shadow reaches; `dy` shifts it, so the shadow follows the
/// island while it sinks or rises.
pub fn blurred_pill_mask(
    w: usize,
    h: usize,
    rect: Rect,
    radius: f32,
    blur: f32,
    dy: f32,
) -> Vec<u8> {
    let shifted = Rect {
        y: rect.y + dy.round() as i32,
        ..rect
    };
    let reach = (blur * 2.5).max(1.0);
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let sd = sd_rounded_rect(shifted, radius, x as f32 + 0.5, y as f32 + 0.5);
            out[y * w + x] = if sd <= 0.0 {
                255
            } else {
                let t = (sd / reach).clamp(0.0, 1.0);
                ((1.0 - t) * (1.0 - t) * 255.0).round().clamp(0.0, 255.0) as u8
            };
        }
    }
    out
}
