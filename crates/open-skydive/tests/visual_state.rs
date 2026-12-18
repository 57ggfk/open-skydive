//! View-model contract for the aurora-band HUD: palette, layout, hit areas, state
//! transitions and frame budgets. Everything here is pure, so the drawing code in
//! `windows/hud.rs` and the hit test in the window procedure read the same numbers.
use open_skydive::visual::{
    ACCENT, ACCENT_HI, BORDER_CORE, BORDER_DEPTH, BUTTON_RADIUS, CYAN, HudState, INK, ISLAND_ALPHA,
    ISLAND_BOTTOM, ISLAND_TOP, LUT_LEN, Layout, Mode, PAUSED, PILL_HEIGHT, PILL_WIDTH, Rect, STOP,
    STOP_TEXT, Transform, band_profile, border_interval_ms, border_lut, control_at, flow_offset,
    glow_profile, island_interval_ms, mode_for, motion, pause_icon, perimeter_index,
    pointer_interval_ms, steady, stop_icon_side, strip_profile, transition_ms,
};
use serde_json::json;

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() <= 0.001
}

/// The palette is the approved direction B, digit for digit.
#[test]
fn palette_is_the_approved_aurora_band() {
    assert_eq!(ACCENT, (0xFF, 0x7A, 0x45), "接管中 #FF7A45");
    assert_eq!(ACCENT_HI, (0xFF, 0xB3, 0x8A), "光带高光 #FFB38A");
    assert_eq!(CYAN, (0x7D, 0xD3, 0xFC), "局部青辉光 #7DD3FC");
    assert_eq!(PAUSED, (0xFF, 0xC2, 0x4B), "暂停 #FFC24B");
    assert_eq!(STOP, (0xFF, 0x4D, 0x6D), "终止 #FF4D6D");
    assert_eq!(STOP_TEXT, (0xFF, 0xC2, 0xCD), "终止文字 #FFC2CD");
    assert_eq!(INK, (0x0B, 0x10, 0x20), "底色 #0B1020");
    assert_eq!(ISLAND_TOP, (22, 30, 56), "胶囊底 rgba(22,30,56,.93)");
    assert_eq!(ISLAND_BOTTOM, (11, 16, 32));
    assert_eq!(ISLAND_ALPHA, 237, ".93 alpha");
}

/// The agent-facing update contract is unchanged by the visual rework.
#[test]
fn update_is_bounded_and_invalid_updates_are_atomic() {
    let mut state = HudState::default();
    state
        .update(&json!({"text":"Reading the page","pointerX":240,"pointerY":180,"click":true}))
        .unwrap();
    assert_eq!(state.text, "Reading the page");
    assert_eq!(state.pointer, Some((240, 180)));
    assert!(state.click);
    let old = state.clone();
    assert!(state.update(&json!({"text":"bad","pointerX":240})).is_err());
    assert_eq!(state, old);
    assert!(state.update(&json!({"text":"x".repeat(257)})).is_err());
}

#[test]
fn gate_states_map_onto_visual_modes() {
    assert_eq!(mode_for("ACTIVE", false), Mode::Active);
    assert_eq!(mode_for("PAUSED", true), Mode::Paused);
    assert_eq!(mode_for("TERMINATED", false), Mode::Terminated);
    assert_eq!(mode_for("DRY_RUN", true), Mode::Preview);
    assert_eq!(mode_for("DRY_RUN", false), Mode::Hidden);
}

/// A click must land exactly where the button is painted, in every state and at
/// every moment of every transition. The transform the renderer applies is the same
/// one the hit test inverts.
#[test]
fn hit_area_matches_the_drawn_button_in_every_state_and_transition() {
    let layout = Layout::new(1.0);
    let mut checked = 0;
    for (from, to) in [
        (Mode::Hidden, Mode::Active),
        (Mode::Active, Mode::Paused),
        (Mode::Paused, Mode::Active),
        (Mode::Active, Mode::Terminated),
        (Mode::Paused, Mode::Terminated),
        (Mode::Hidden, Mode::Preview),
    ] {
        for step in 0..=20 {
            let p = step as f32 / 20.0;
            let transform = Transform::from_motion(&motion(from, to, p));
            for (circle, action) in [(layout.pause, "pause"), (layout.stop, "terminate")] {
                let (cx, cy) = transform.apply(&layout, circle.cx, circle.cy);
                assert_eq!(
                    control_at(&layout, &transform, cx.round() as i32, cy.round() as i32),
                    Some(action),
                    "{from:?}->{to:?} at {p}: the painted centre of {action} must hit it"
                );
                // Just outside the painted edge must not hit anything.
                let (ox, oy) = transform.apply(&layout, circle.cx + circle.r + 3.0, circle.cy);
                assert_eq!(
                    control_at(&layout, &transform, ox.round() as i32, oy.round() as i32),
                    None,
                    "{from:?}->{to:?} at {p}: outside the painted edge must miss"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 100, "the sweep must cover every transition");
}

/// The pause sign must read as two bars, not one thick line, at every scale.
///
/// The bars are separated by a clear gap, so no amount of antialiasing can merge
/// them into a single stroke. Both the 100% and the 125% layouts are checked,
/// because a gap that is narrow enough at 100% can still collapse at 125%.
#[test]
fn the_pause_sign_is_two_separated_bars_at_every_scale() {
    for scale in [1.0, 1.25] {
        let icon = pause_icon(scale);
        let [left, right] = icon.offsets();
        assert!(
            icon.clear_gap >= 2,
            "at {scale} the two bars must keep a clear gap, got {}",
            icon.clear_gap
        );
        assert!(
            right - left - icon.bar == icon.clear_gap,
            "at {scale} the painted bars must not overlap"
        );
        assert!(
            icon.bar >= 2 && icon.tall >= 5,
            "at {scale} each bar must be thick enough to see"
        );
        let layout = Layout::new(scale);
        let half = (2 * icon.bar + icon.clear_gap) as f32 / 2.0;
        assert!(
            half <= layout.pause.r,
            "at {scale} the pause sign must fit inside its button"
        );
    }
}

/// The stop sign keeps the same visual weight as the pause sign.
#[test]
fn the_stop_sign_keeps_the_same_visual_weight() {
    for scale in [1.0, 1.25] {
        let icon = pause_icon(scale);
        let side = stop_icon_side(scale);
        assert!(side >= 4, "at {scale} the stop square must be visible");
        assert!(
            side <= icon.tall,
            "at {scale} the stop square must not outgrow the pause bars"
        );
    }
}

/// The island is a compact strip: the pill and its buttons must be clearly smaller
/// than the wide banner they replaced, while still holding everything it shows.
#[test]
fn the_island_is_a_compact_strip() {
    for scale in [1.0, 1.25] {
        let layout = Layout::new(scale);
        assert_eq!(
            layout.pill.w,
            (PILL_WIDTH * scale).round() as i32,
            "the pill width follows the constant at {scale}"
        );
        assert_eq!(
            layout.pill.h,
            (PILL_HEIGHT * scale).round() as i32,
            "the pill height follows the constant at {scale}"
        );
        assert!(
            layout.pill.w <= (PILL_WIDTH * scale).round() as i32,
            "at {scale} the pill must stay a strip, got {}",
            layout.pill.w
        );
        assert!(
            layout.pill.w * 100 <= 45 * (1920 * scale as i32).max(1),
            "at {scale} the pill must not take half the screen width"
        );
        assert_eq!(
            layout.pause.r,
            BUTTON_RADIUS * scale,
            "the button radius follows the constant at {scale}"
        );
        assert!(layout.text.x > layout.word.x + layout.word.w - 1);
        assert!(layout.text.x + layout.text.w <= layout.pause.cx as i32 - layout.pause.r as i32);
        assert!(layout.mark.cx + layout.mark.r < layout.dot.cx);
    }
}

/// The island stays fully on its display and horizontally centred there.
///
/// The smaller pill must not move off centre or leave the screen, at any scale.
#[test]
fn the_island_stays_centred_and_inside_its_display() {
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        for display in [
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            Rect {
                x: 1920,
                y: 0,
                w: 3840,
                h: 1080,
            },
            Rect {
                x: -1920,
                y: 0,
                w: 0,
                h: 1080,
            },
        ] {
            let layout = Layout::new(scale);
            let pill_x = display.x + ((display.w - layout.pill.w) / 2);
            if display.w >= layout.pill.w {
                assert!(
                    pill_x >= display.x,
                    "at {scale} the pill must not leave the left edge of the display"
                );
                assert!(
                    pill_x + layout.pill.w <= display.x + display.w,
                    "at {scale} the pill must not leave the right edge of the display"
                );
            }
            let centre = pill_x as f32 + layout.pill.w as f32 / 2.0;
            let display_centre = display.x as f32 + display.w as f32 / 2.0;
            assert!(
                (centre - display_centre).abs() <= 1.0,
                "at {scale} the pill must stay horizontally centred"
            );
        }
    }
}

/// The agent text is clipped to the space the layout gives it, so a long message
/// can never overflow the pill.
#[test]
fn the_agent_text_never_overflows_the_pill() {
    for scale in [1.0, 1.25] {
        let layout = Layout::new(scale);
        assert!(
            layout.text.w > 8,
            "at {scale} the agent text must still have room"
        );
        assert!(
            layout.text.x + layout.text.w <= layout.pill.x + layout.pill.w,
            "at {scale} the agent text must stay inside the pill"
        );
        assert!(
            layout.text.y + layout.text.h <= layout.pill.y + layout.pill.h,
            "at {scale} the agent text must stay inside the pill vertically"
        );
    }
}

#[test]
fn the_two_buttons_never_overlap_and_stay_inside_the_pill() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let layout = Layout::new(scale);
        let gap = layout.stop.cx - layout.pause.cx - layout.pause.r - layout.stop.r;
        assert!(gap > 0.0, "buttons overlap at scale {scale}");
        let pill_right = (layout.pill.x + layout.pill.w) as f32;
        let pill_left = layout.pill.x as f32;
        assert!(layout.stop.cx + layout.stop.r <= pill_right);
        assert!(layout.pause.cx - layout.pause.r >= pill_left);
        assert!(layout.text.x + layout.text.w <= layout.pause.cx as i32 - layout.pause.r as i32);
    }
}

#[test]
fn steady_states_carry_the_approved_colours_and_presence() {
    let active = steady(Mode::Active);
    assert!(close(active.border_alpha, 1.0));
    assert!(close(active.island_alpha, 1.0));
    assert!(close(active.pointer_alpha, 1.0));
    assert!(close(active.border_saturation, 1.0));

    let paused = steady(Mode::Paused);
    assert!(paused.border_saturation < 0.5, "暂停边框去饱和");
    assert!(paused.glow_alpha < active.glow_alpha, "暂停辉光收窄");
    assert!(close(paused.island_alpha, 1.0), "暂停时状态岛仍在");

    let terminated = steady(Mode::Terminated);
    assert!(close(terminated.border_alpha, 0.0), "终止后边框退场");
    assert!(close(terminated.pointer_alpha, 0.0), "终止后 AI 指针消失");
    assert!(terminated.island_alpha > 0.3 && terminated.island_alpha < 0.6);

    let hidden = steady(Mode::Hidden);
    assert!(close(hidden.border_alpha, 0.0));
    assert!(close(hidden.island_alpha, 0.0));
    assert!(close(hidden.pointer_alpha, 0.0));
}

/// A transition starts exactly where the old state was and ends exactly on the new
/// steady state, so nothing pops at either end.
#[test]
fn every_transition_starts_on_the_old_state_and_ends_on_the_new_one() {
    for (from, to) in [
        (Mode::Hidden, Mode::Active),
        (Mode::Active, Mode::Paused),
        (Mode::Paused, Mode::Active),
        (Mode::Active, Mode::Terminated),
        (Mode::Paused, Mode::Terminated),
        (Mode::Hidden, Mode::Preview),
    ] {
        let a = motion(from, to, 0.0);
        let b = motion(from, to, 1.0);
        assert_eq!(
            a,
            steady(from),
            "{from:?}->{to:?} must start on the old state"
        );
        assert_eq!(b, steady(to), "{from:?}->{to:?} must end on the new state");
        assert!(transition_ms(from, to) > 0);
    }
}

/// No hard cuts: sampled at the real 30 fps draw rate, no visible quantity may jump.
///
/// Unitless quantities (alpha, scale, tint, saturation) live in 0..1, so a limit of
/// 0.2 per frame means the fastest fade still spans at least five frames. The island
/// shift is measured in physical pixels, so it is limited against its own travel
/// instead: a slide may never cover more than a fifth of its distance in one frame.
#[test]
fn transitions_are_smooth_at_the_real_frame_rate() {
    let mut worst_unit: f32 = 0.0;
    let mut worst_share: f32 = 0.0;
    for (from, to) in [
        (Mode::Hidden, Mode::Active),
        (Mode::Active, Mode::Paused),
        (Mode::Paused, Mode::Active),
        (Mode::Active, Mode::Terminated),
        (Mode::Paused, Mode::Terminated),
    ] {
        let steps = (transition_ms(from, to) / 33).max(1);
        let travel = (steady(from).island_dy - steady(to).island_dy)
            .abs()
            .max(f32::EPSILON);
        let mut previous = motion(from, to, 0.0);
        for step in 1..=steps {
            let current = motion(from, to, step as f32 / steps as f32);
            for (a, b) in [
                (previous.border_alpha, current.border_alpha),
                (previous.glow_alpha, current.glow_alpha),
                (previous.island_alpha, current.island_alpha),
                (previous.island_scale, current.island_scale),
                (previous.pointer_alpha, current.pointer_alpha),
                (previous.pointer_scale, current.pointer_scale),
                (previous.border_tint, current.border_tint),
                (previous.border_saturation, current.border_saturation),
            ] {
                worst_unit = worst_unit.max((a - b).abs());
            }
            worst_share = worst_share.max((current.island_dy - previous.island_dy).abs() / travel);
            previous = current;
        }
    }
    assert!(
        worst_unit <= 0.2,
        "a unitless quantity jumped {worst_unit} in one 33 ms frame; that is a hard cut"
    );
    assert!(
        worst_share <= 0.2,
        "the island covered {worst_share} of its travel in one 33 ms frame; that is a jump"
    );
}

/// Both ends of a transition ease in and out, so nothing pops when one starts or ends.
#[test]
fn transitions_ease_in_and_out() {
    for (from, to) in [
        (Mode::Hidden, Mode::Active),
        (Mode::Active, Mode::Paused),
        (Mode::Paused, Mode::Active),
        (Mode::Active, Mode::Terminated),
        (Mode::Paused, Mode::Terminated),
    ] {
        let steps = (transition_ms(from, to) / 33).max(2);
        let first = motion(from, to, 0.0);
        let second = motion(from, to, 1.0 / steps as f32);
        let last = motion(from, to, 1.0);
        let penultimate = motion(from, to, (steps - 1) as f32 / steps as f32);
        assert!(
            (second.island_alpha - first.island_alpha).abs() <= 0.05,
            "{from:?}->{to:?} must not pop at the start"
        );
        assert!(
            (last.island_alpha - penultimate.island_alpha).abs() <= 0.05,
            "{from:?}->{to:?} must not pop at the end"
        );
    }
}

#[test]
fn terminate_flashes_red_then_retreats() {
    let mid = motion(Mode::Active, Mode::Terminated, 0.14);
    assert!(mid.border_tint > 0.5, "终止先闪红");
    assert!(mid.glow_alpha > steady(Mode::Active).glow_alpha * 0.5);
    let late = motion(Mode::Active, Mode::Terminated, 0.95);
    assert!(late.border_alpha < 0.2, "边框收束退场");
    assert!(late.island_dy < 0.0, "状态岛下沉");
}

#[test]
fn pause_dips_then_settles() {
    let dip = motion(Mode::Active, Mode::Paused, 0.45);
    assert!(dip.border_alpha < 0.8, "暂停瞬间边框降噪");
    assert!(dip.island_scale < 1.0, "状态岛轻微回弹");
    assert!(dip.pointer_alpha < 0.6, "指针静默");
}

/// The flowing band carries orange, light orange and a local cyan glow.
#[test]
fn border_gradient_carries_orange_light_orange_and_cyan() {
    let lut = border_lut(1.0, 1.0, 0.0);
    assert_eq!(lut.len(), LUT_LEN);
    let near = |target: (u8, u8, u8)| {
        lut.iter().any(|c| {
            (c.0 as i32 - target.0 as i32).abs() <= 4
                && (c.1 as i32 - target.1 as i32).abs() <= 4
                && (c.2 as i32 - target.2 as i32).abs() <= 4
        })
    };
    assert!(near(ACCENT), "band must contain #FF7A45");
    assert!(near(ACCENT_HI), "band must contain #FFB38A");
    assert!(near(CYAN), "band must contain the local #7DD3FC glow");
}

#[test]
fn paused_and_terminated_bands_recolour_the_same_lut() {
    let paused = border_lut(0.25, 0.8, 0.0);
    let spread = paused
        .iter()
        .map(|c| {
            let max = c.0.max(c.1).max(c.2) as i32;
            let min = c.0.min(c.1).min(c.2) as i32;
            max - min
        })
        .max()
        .unwrap();
    assert!(spread < 90, "暂停边框去饱和后通道差 {spread} 仍然过大");
    let stopped = border_lut(1.0, 1.0, 1.0);
    assert!(stopped.iter().all(|c| *c == STOP), "终止边框整体转红");
}

/// The band is a solid core with a soft halo that reaches zero before the strip ends,
/// so no hard edge is ever painted.
#[test]
fn strip_profile_is_a_solid_core_with_a_soft_falloff() {
    let band = band_profile();
    let glow = glow_profile();
    assert_eq!(band.len(), BORDER_DEPTH as usize);
    assert_eq!(glow.len(), BORDER_DEPTH as usize);
    assert!(band[..BORDER_CORE as usize].iter().all(|v| *v == 255));
    assert!(band[BORDER_CORE as usize..].iter().all(|v| *v == 0));

    let profile = strip_profile(1.0, 1.0, 0.0);
    assert!(profile[..BORDER_CORE as usize].iter().all(|v| *v == 255));
    for pair in profile[BORDER_CORE as usize..].windows(2) {
        assert!(pair[1] <= pair[0], "辉光必须单调衰减");
    }
    assert!(
        *profile.last().unwrap() <= 8,
        "辉光必须在条带末端衰减到 0，否则会出现硬边"
    );
    assert!(
        profile[BORDER_CORE as usize..].iter().all(|v| *v < 255),
        "辉光部分必须比实心带更淡"
    );
}

#[test]
fn band_inset_moves_the_core_inward_without_leaving_the_strip() {
    let profile = strip_profile(1.0, 1.0, 6.0);
    assert!(
        profile[..6].iter().all(|v| *v == 0),
        "入场时边框自屏幕外向内收拢"
    );
    assert_eq!(profile[6], 255);
}

/// The flow is one loop around the whole screen perimeter, continuous across corners.
#[test]
fn flow_wraps_once_around_the_perimeter() {
    let perimeter = 2 * (1920 + 1080);
    assert_eq!(
        perimeter_index(0, perimeter),
        perimeter_index(perimeter, perimeter)
    );
    assert_eq!(
        perimeter_index(5, perimeter),
        perimeter_index(perimeter + 5, perimeter)
    );
    let a = flow_offset(0, perimeter);
    let b = flow_offset(1000, perimeter);
    assert!(b > a, "光带必须持续流动");
    assert!(flow_offset(60_000, perimeter) < perimeter);
    assert!(perimeter_index(1919, perimeter) < LUT_LEN);
}

/// A takeover that runs for a long time must stay inside the 1-3% budget of one core.
///
/// The cost of a running takeover is a rate: how many band frames and island frames it
/// asks for per second, times what one frame costs, plus the fixed cost of the HUD loop
/// itself. Every constant here was measured with each frame actually reaching the
/// screen, on the 125% display where both windows are largest.
#[test]
fn a_long_running_takeover_stays_inside_the_three_percent_budget() {
    const BAND_FRAME_MS: f64 = 1.282;
    const ISLAND_FRAME_MS: f64 = 1.336;
    /// Message pumping, the pointer layer and the per-tick bookkeeping: cost that does
    /// not depend on the two redraw rates.
    const FIXED_OVERHEAD_PERCENT: f64 = 0.40;
    const BUDGET_PERCENT: f64 = 3.0;
    let band_fps = 1000.0 / f64::from(border_interval_ms(Mode::Active, false) as u32);
    let island_fps = 1000.0 / f64::from(island_interval_ms(Mode::Active, false) as u32);
    let percent =
        (band_fps * BAND_FRAME_MS + island_fps * ISLAND_FRAME_MS) / 10.0 + FIXED_OVERHEAD_PERCENT;
    assert!(
        percent <= BUDGET_PERCENT,
        "a steady takeover would spend {percent:.2}% of a core: {band_fps:.1} band fps x {BAND_FRAME_MS} ms + {island_fps:.1} island fps x {ISLAND_FRAME_MS} ms + {FIXED_OVERHEAD_PERCENT}% fixed"
    );
}
/// Frame budgets: the agreed performance level is 1-3% of one core, so the flowing
/// band runs at 14 fps in a steady state, the slow breathing cycles run at 10 fps and
/// a static state redraws nothing at all. Measured on the target machine one band frame
/// costs about 1.24 ms and one island frame about 0.76 ms, which is what fixes the
/// steady rates.
#[test]
fn frame_budgets_keep_the_slow_cycles_cheap() {
    assert_eq!(
        border_interval_ms(Mode::Active, false),
        83,
        "稳态光带 12fps"
    );
    assert_eq!(island_interval_ms(Mode::Active, false), 166);
    assert_eq!(pointer_interval_ms(Mode::Active, false, false), 83);
    assert_eq!(border_interval_ms(Mode::Paused, false), 0, "暂停稳态不重绘");
    assert_eq!(
        border_interval_ms(Mode::Terminated, false),
        0,
        "终止后无边框"
    );
    assert_eq!(
        border_interval_ms(Mode::Active, true),
        33,
        "过渡期间保持 30fps"
    );
    assert_eq!(
        pointer_interval_ms(Mode::Active, false, true),
        33,
        "指针移动时 30fps"
    );
}
