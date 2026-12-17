use open_skydive::visual::{HudState, border_color, control_at};
use serde_json::json;

#[test]
fn update_is_bounded_and_invalid_updates_are_atomic() {
    let mut state = HudState::default();
    state
        .update(&json!({"text":"Reading the page","pointerX":240,"pointerY":180,"click":true}))
        .unwrap();
    assert_eq!(state.text, "Reading the page");
    assert_eq!(state.pointer, Some((240, 180)));
    let old = state.clone();
    assert!(state.update(&json!({"text":"bad","pointerX":240})).is_err());
    assert_eq!(state, old);
    assert!(state.update(&json!({"text":"x".repeat(257)})).is_err());
}

#[test]
fn controls_have_non_overlapping_hit_areas() {
    assert_eq!(control_at(470, 40), Some("pause"));
    assert_eq!(control_at(550, 40), Some("terminate"));
    assert_eq!(control_at(400, 40), None);
    assert_eq!(control_at(470, 81), None);
    assert_ne!(border_color(0), border_color(300));
}
