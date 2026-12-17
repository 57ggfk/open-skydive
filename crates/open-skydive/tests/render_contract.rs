//! Software rasteriser contract: antialiased coverage, premultiplied output and the
//! one-off blurred shadow mask. Pure pixel maths, no Windows API.
use open_skydive::render::{Canvas, blurred_pill_mask, coverage_circle, coverage_rounded_rect};
use open_skydive::visual::{Circle, Rect, Rgb};

fn premultiplied(canvas: &Canvas) -> bool {
    (0..canvas.height).all(|y| {
        (0..canvas.width).all(|x| {
            let p = canvas.pixel(x, y);
            p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]
        })
    })
}

#[test]
fn coverage_is_antialiased_across_the_edge() {
    let rect = Rect {
        x: 10,
        y: 10,
        w: 40,
        h: 20,
    };
    assert_eq!(coverage_rounded_rect(rect, 6.0, 30.0, 20.0), 1.0);
    assert_eq!(coverage_rounded_rect(rect, 6.0, 2.0, 2.0), 0.0);
    let edge = coverage_rounded_rect(rect, 6.0, 10.0, 20.0);
    assert!(
        edge > 0.2 && edge < 0.8,
        "边界像素必须部分覆盖，得到 {edge}"
    );

    let circle = Circle {
        cx: 20.0,
        cy: 20.0,
        r: 10.0,
    };
    assert_eq!(coverage_circle(circle, 20.0, 20.0), 1.0);
    assert_eq!(coverage_circle(circle, 40.0, 20.0), 0.0);
    let rim = coverage_circle(circle, 30.0, 20.0);
    assert!(rim > 0.2 && rim < 0.8, "圆边必须抗锯齿，得到 {rim}");
}

#[test]
fn every_primitive_keeps_the_buffer_premultiplied() {
    let mut canvas = Canvas::new(96, 96);
    canvas.clear();
    canvas.fill_rounded_rect(
        Rect {
            x: 8,
            y: 8,
            w: 80,
            h: 40,
        },
        20.0,
        (22, 30, 56),
        (11, 16, 32),
        237,
    );
    canvas.stroke_rounded_rect(
        Rect {
            x: 8,
            y: 8,
            w: 80,
            h: 40,
        },
        20.0,
        1.0,
        (168, 199, 255),
        46,
    );
    canvas.fill_circle(
        Circle {
            cx: 30.0,
            cy: 28.0,
            r: 9.0,
        },
        (255, 122, 69),
        255,
    );
    canvas.stroke_circle(
        Circle {
            cx: 60.0,
            cy: 28.0,
            r: 9.0,
        },
        2.0,
        (125, 211, 252),
        200,
    );
    canvas.fill_polygon(
        &[(10.0, 60.0), (40.0, 70.0), (25.0, 75.0), (20.0, 90.0)],
        (255, 179, 138),
        255,
    );
    canvas.radial_glow(48.0, 48.0, 20.0, (255, 122, 69), 90);
    canvas.streak((10.0, 10.0), (40.0, 40.0), 8.0, (255, 179, 138), 160);
    let mask = vec![128u8; 16];
    canvas.blend_mask(&mask, 4, (4, 4), (242, 245, 252), 255);
    assert!(premultiplied(&canvas), "ULW_ALPHA 需要预乘缓冲");
}

#[test]
fn gradient_runs_top_to_bottom_inside_the_pill() {
    let mut canvas = Canvas::new(40, 40);
    canvas.fill_rounded_rect(
        Rect {
            x: 0,
            y: 0,
            w: 40,
            h: 40,
        },
        0.0,
        (22, 30, 56),
        (11, 16, 32),
        255,
    );
    let top = canvas.pixel(20, 1);
    let bottom = canvas.pixel(20, 38);
    assert!(top[2] > bottom[2], "胶囊自上而下由亮到暗 (B 通道)");
    assert_eq!(top[3], 255);
}

#[test]
fn polygon_covers_its_interior_and_spares_its_exterior() {
    let mut canvas = Canvas::new(64, 64);
    canvas.clear();
    let dart = [(8.0, 8.0), (40.0, 22.0), (26.0, 26.0), (22.0, 40.0)];
    canvas.fill_polygon(&dart, (255, 122, 69), 255);
    assert!(canvas.pixel(14, 14)[3] > 200, "箭头内部必须被填充");
    assert_eq!(canvas.pixel(60, 60)[3], 0, "箭头外部必须保持透明");
    assert!(premultiplied(&canvas));
}

#[test]
fn mask_blend_uses_the_mask_as_coverage() {
    let mut canvas = Canvas::new(8, 8);
    canvas.clear();
    let mask = vec![0u8, 128, 255, 64];
    canvas.blend_mask(&mask, 4, (0, 0), (255, 255, 255), 255);
    assert_eq!(canvas.pixel(0, 0)[3], 0);
    assert_eq!(canvas.pixel(1, 0)[3], 128);
    assert_eq!(canvas.pixel(2, 0)[3], 255);
    assert_eq!(canvas.pixel(3, 0)[3], 64);
    assert_eq!(canvas.pixel(1, 1)[3], 0, "掩码只覆盖第一行");
}

#[test]
fn blurred_pill_mask_is_soft_and_fades_outward() {
    let mask = blurred_pill_mask(
        120,
        120,
        Rect {
            x: 30,
            y: 30,
            w: 60,
            h: 40,
        },
        20.0,
        8.0,
        0.0,
    );
    let at = |x: i32, y: i32| mask[(y * 120 + x) as usize];
    assert!(at(60, 50) > 200, "胶囊内部为实心");
    let mut previous = at(60, 50);
    for y in 51..120 {
        let value = at(60, y);
        assert!(value <= previous, "阴影向外单调衰减");
        previous = value;
    }
    assert!(at(60, 119) < 40, "阴影在图层边缘前衰减干净");
}

#[test]
fn clear_resets_every_pixel() {
    let mut canvas = Canvas::new(16, 16);
    canvas.fill_circle(
        Circle {
            cx: 8.0,
            cy: 8.0,
            r: 6.0,
        },
        (255, 0, 0),
        255,
    );
    canvas.clear();
    assert!(canvas.data.iter().all(|b| *b == 0));
}

#[test]
fn rgb_helper_keeps_channel_order() {
    let color: Rgb = (1, 2, 3);
    let mut canvas = Canvas::new(2, 2);
    canvas.blend(0, 0, color, 255);
    let p = canvas.pixel(0, 0);
    assert_eq!((p[0], p[1], p[2], p[3]), (3, 2, 1, 255), "DIB 是 BGRA 顺序");
}
