use open_skydive::frame::{EncodeSpec, FrameService, RawFrame};
use open_skydive::security::Gate;
use open_skydive::types::*;

fn raw(color: u8) -> RawFrame {
    RawFrame {
        width: 4,
        height: 4,
        rgba: vec![color; 64],
        display_id: "primary".into(),
        dpi_scale: 1.5,
        origin_x: 0.0,
        origin_y: 0.0,
    }
}
#[test]
fn bare_coordinates_are_rejected() {
    assert!(serde_json::from_str::<Coord>(r#"{"x":1,"y":2}"#).is_err());
}
#[test]
fn frame_coordinates_resolve_at_scaled_dpi() {
    let mut f = FrameService::default();
    let frame = f
        .ingest(raw(1), EncodeSpec::default(), 0, false)
        .unwrap()
        .unwrap();
    let target = FrameTarget {
        space: CoordSpace::FramePx,
        frame_id: frame.id.clone(),
        base_seq: frame.seq,
        x: 2.0,
        y: 3.0,
        display_id: "primary".into(),
        dpi_scale: 1.5,
    };
    let c = f.resolve(&target, 10).unwrap();
    assert_eq!(c.space, CoordSpace::LogicalPt);
    assert!((c.x - 2.0 / 1.5).abs() < 0.001);
}
#[test]
fn unchanged_frames_are_gated_with_keyframe_fallback() {
    let mut f = FrameService::default();
    assert!(
        f.ingest(raw(1), EncodeSpec::default(), 0, false)
            .unwrap()
            .is_some()
    );
    assert!(
        f.ingest(raw(1), EncodeSpec::default(), 500, false)
            .unwrap()
            .is_none()
    );
    assert!(
        f.ingest(raw(1), EncodeSpec::default(), 2100, false)
            .unwrap()
            .is_some()
    );
    assert_eq!(f.latest().unwrap().seq, 2);
}
#[test]
fn ring_is_bounded_and_sequence_monotonic() {
    let mut f = FrameService::default();
    for n in 0_u8..12 {
        f.ingest(
            raw(n.saturating_mul(20)),
            EncodeSpec::default(),
            u64::from(n) * 10,
            false,
        )
        .unwrap();
    }
    assert_eq!(f.since(0, 100).frames.len(), 8);
    assert_eq!(f.latest().unwrap().seq, 12);
    assert_eq!(f.since(0, 100).dropped, 4);
}
#[test]
fn stale_changed_frame_is_rejected() {
    let mut f = FrameService::default();
    let a = f
        .ingest(raw(1), EncodeSpec::default(), 0, false)
        .unwrap()
        .unwrap();
    f.ingest(raw(200), EncodeSpec::default(), 10, false)
        .unwrap();
    let target = FrameTarget {
        space: CoordSpace::FramePx,
        frame_id: a.id.clone(),
        base_seq: a.seq,
        x: 1.0,
        y: 1.0,
        display_id: "primary".into(),
        dpi_scale: 1.5,
    };
    assert_eq!(
        f.resolve(&target, 20).unwrap_err().code,
        ErrorCode::FrameExpired
    );
}
#[test]
fn gate_defaults_to_dry_run_and_human_takeover_revokes_token() {
    let gate = Gate::new();
    assert!(!gate.drive_enabled());
    let token = gate.sign(b"click", 1000);
    assert!(gate.validate(&token, b"click", 10).is_ok());
    gate.on_input(InputOrigin::Injected);
    assert!(gate.validate(&token, b"click", 10).is_ok());
    assert!(
        !gate.on_input(InputOrigin::Human),
        "physical input no longer pauses by default"
    );
    gate.set_pause_on_human_input(true);
    gate.on_input(InputOrigin::Human);
    assert_eq!(
        gate.validate(&token, b"click", 10).unwrap_err().code,
        ErrorCode::TakenOver
    );
}
#[test]
fn gate_state_transitions_are_monotonic_in_epoch() {
    let gate = Gate::new();
    let lease = gate.sign(b"click", 100_000);
    let start = gate.epoch();
    assert_eq!(gate.status().state, "DRY_RUN");

    gate.set_pause_on_human_input(true);
    gate.on_input_at(InputOrigin::Human, "human_input", 123);
    let paused = gate.status();
    assert_eq!(paused.state, "PAUSED");
    assert_eq!(paused.stop_reason.as_deref(), Some("human_input"));
    assert_eq!(paused.stop_at_mono_ms, Some(123));
    assert!(paused.resumable);
    assert!(paused.epoch > start);
    assert_eq!(
        gate.validate(&lease, b"click", 124).unwrap_err().code,
        ErrorCode::TakenOver
    );

    let before_terminate = gate.epoch();
    gate.terminate_at("double_escape", 456);
    let terminated = gate.status();
    assert_eq!(terminated.state, "TERMINATED");
    assert_eq!(terminated.stop_reason.as_deref(), Some("double_escape"));
    assert_eq!(terminated.stop_at_mono_ms, Some(456));
    assert!(!terminated.resumable);
    assert!(terminated.epoch > before_terminate);
    assert_eq!(
        gate.validate(&lease, b"click", 457).unwrap_err().code,
        ErrorCode::TakenOver
    );
}

#[test]
fn action_binding_and_expiry_are_enforced() {
    let gate = Gate::new();
    let token = gate.sign(b"click", 100);
    assert!(gate.validate(&token, b"type", 0).is_err());
    assert!(gate.validate(&token, b"click", 101).is_err());
}

#[test]
fn unknown_input_is_fail_safe_takeover() {
    let gate = Gate::new();
    let token = gate.sign(b"click", 1000);
    gate.set_pause_on_human_input(true);
    assert!(gate.on_input(InputOrigin::Unknown));
    assert_eq!(
        gate.validate(&token, b"click", 1).unwrap_err().code,
        ErrorCode::TakenOver
    );
}
