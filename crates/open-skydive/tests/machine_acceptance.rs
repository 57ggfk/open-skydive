//! Machine acceptance probes. Every test here touches the real Windows input queue or
//! the real capture path, so all of them are `#[ignore]`d and must be run explicitly on
//! an idle machine:
//!
//! ```text
//! cargo test --test machine_acceptance -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The low-level hooks are process-global, so these tests must never run in parallel
//! with each other or with the daemon smoke test.
//!
//! No test writes a frame to disk and none prints screen content.
#![cfg(windows)]
use open_skydive::platform::GlobalInputWatcher;
use open_skydive::security::Gate;
use open_skydive::types::InputOrigin;
use open_skydive::windows::InputWatcher;
use std::time::Duration;

/// Wait for the hook thread to observe one event.
fn await_origin(watcher: &InputWatcher, budget: Duration) -> Option<InputOrigin> {
    let deadline = std::time::Instant::now() + budget;
    while std::time::Instant::now() < deadline {
        if let Ok(Some(origin)) = watcher.poll() {
            return Some(origin);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// An event this process synthesises must never be mistaken for a human.
///
/// SendInput marks every event it produces, so the watcher must classify it as
/// `Injected` and leave the gate alone. If this failed, the agent could trip or
/// clear the takeover state by driving the mouse itself.
#[test]
#[ignore = "installs real low-level hooks; run on an idle machine"]
fn injected_input_is_never_classified_as_human() {
    use ::windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };

    let gate = Gate::new();
    let watcher = InputWatcher::start(gate.clone()).expect("hooks must install");
    // Drop anything the hooks saw before this test took over the machine.
    while watcher.poll().unwrap().is_some() {}
    assert!(!gate.taken_over(), "no input yet, so no takeover");

    let event = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 1,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: one correctly sized INPUT structure.
    let sent = unsafe { SendInput(&[event], std::mem::size_of::<INPUT>() as i32) };
    assert_eq!(sent, 1, "the synthetic event must be accepted");

    let origin = await_origin(&watcher, Duration::from_secs(3));
    println!("injected event classified as: {origin:?}");
    assert_eq!(
        origin,
        Some(InputOrigin::Injected),
        "a synthetic event must be classified as injected"
    );
    assert!(
        !gate.taken_over(),
        "injected input must never trip the human-takeover gate"
    );
    assert_eq!(gate.epoch(), 0, "injected input must not advance the epoch");
}


/// The coordinate chain on a real captured frame: frame pixels must resolve to a
/// logical point that lands back on the same display, and re-scaling by the display's
/// own dpiScale must reproduce the physical pixel inside the monitor rectangle.
///
/// This proves the chain is self-consistent on live data. It does not prove a click
/// lands exactly on a target; that needs an authorized drive session.
#[test]
#[ignore = "captures a real display frame; run on an idle machine"]
fn real_frame_coordinates_resolve_onto_the_source_display() {
    use open_skydive::frame::{EncodeSpec, FrameEncoding, FrameService};
    use open_skydive::platform::ScreenSource;
    use open_skydive::types::{CoordSpace, FrameTarget};
    use open_skydive::windows::{WgcCapture, display};

    display::set_per_monitor_v2().expect("PerMonitorV2 must be available");
    let capture = WgcCapture::new();
    let displays = capture.displays().expect("at least one display");
    let info = displays
        .iter()
        .find(|d| d.primary)
        .unwrap_or(&displays[0])
        .clone();
    println!(
        "display={} physical={}x{} logical={}x{} dpiScale={}",
        info.display_id,
        info.physical_width,
        info.physical_height,
        info.logical_width,
        info.logical_height,
        info.dpi_scale
    );

    // The frame service stamps frames with a monotonic clock; the acceptance probe
    // supplies its own so the frame is resolved at the instant it was captured.
    let started = std::time::Instant::now();
    let raw = capture.grab(&info.display_id).expect("a real frame");
    let mut frames = FrameService::default();
    let frame = frames
        .ingest(
            raw,
            EncodeSpec {
                max_width: 1920,
                encoding: FrameEncoding::Png,
                jpeg_quality: 80,
            },
            started.elapsed().as_millis() as u64,
            false,
        )
        .expect("ingest")
        .expect("the first frame is always a keyframe");
    println!(
        "frame seq={} {}x{} src={}x{} scale={}",
        frame.seq, frame.width, frame.height, frame.src_width, frame.src_height, frame.scale
    );

    // The frame centre, expressed in frame pixels.
    let target = FrameTarget {
        space: CoordSpace::FramePx,
        frame_id: frame.id.clone(),
        base_seq: frame.seq,
        x: frame.width as f64 / 2.0,
        y: frame.height as f64 / 2.0,
        display_id: info.display_id.clone(),
        dpi_scale: frame.dpi_scale,
    };
    let resolved = frames
        .resolve(&target, frame.captured_at_mono_ms)
        .expect("a fresh frame must resolve");
    println!(
        "resolved space={:?} x={:.3} y={:.3} display={} dpiScale={}",
        resolved.space, resolved.x, resolved.y, resolved.display_id, resolved.dpi_scale
    );
    assert_eq!(resolved.space, CoordSpace::LogicalPt);
    assert_eq!(resolved.display_id, info.display_id);
    assert_eq!(resolved.dpi_scale, frame.dpi_scale);

    // Re-scale to physical pixels and confirm the point is on the monitor.
    let physical_x = (resolved.x * resolved.dpi_scale).round() as i32;
    let physical_y = (resolved.y * resolved.dpi_scale).round() as i32;
    println!("physical px = ({physical_x}, {physical_y})");
    // The point must be inside the monitor rectangle of the named display. The
    // monitor origin is physical, so the rectangle is compared in physical pixels.
    let logical = info.logical_width as f64;
    assert!(
        physical_x >= 0
            && physical_y >= 0
            && (physical_x as f64) < logical * info.dpi_scale
            && (physical_y as f64) < info.logical_height as f64 * info.dpi_scale,
        "resolved point ({physical_x}, {physical_y}) is outside the monitor"
    );
    assert_eq!(
        display::find_display(&resolved.display_id)
            .expect("the resolved display must still be attached")
            .display_id,
        info.display_id
    );

    // The frame centre maps to the monitor centre, within one logical point of rounding.
    let expected_x = info.logical_width as f64 / 2.0;
    let expected_y = info.logical_height as f64 / 2.0;
    assert!(
        (resolved.x - expected_x).abs() <= 1.0 && (resolved.y - expected_y).abs() <= 1.0,
        "frame centre resolved to ({}, {}), expected about ({expected_x}, {expected_y})",
        resolved.x,
        resolved.y
    );
}


/// A real hardware event must take control immediately and stop automation.
///
/// **This test needs a human.** It installs the real low-level hooks, then waits for
/// you to move the mouse or press a key. The moment a physical event arrives the gate
/// must report a takeover and advance the epoch, and an action submitted afterwards
/// must be refused as `E_TAKEN_OVER` without ever reaching an injector.
///
/// Run it on an idle machine and move the mouse when prompted:
///
/// ```text
/// cargo test --test machine_acceptance -- --ignored --nocapture --test-threads=1
/// ```
#[test]
#[ignore = "needs a human to move the mouse while the probe runs"]
fn human_input_takes_over_immediately() {
    use open_skydive::action::{ActionContext, ActionQueue, ActionRequest, ActionState};
    use open_skydive::frame::FrameService;
    use open_skydive::platform::ActionOperation;
    use open_skydive::types::ErrorCode;

    let gate = Gate::new();
    let watcher = InputWatcher::start(gate.clone()).expect("hooks must install");
    while watcher.poll().unwrap().is_some() {}
    assert!(!gate.taken_over(), "no input yet, so no takeover");
    assert_eq!(gate.epoch(), 0);

    println!("MOVE THE MOUSE OR PRESS A KEY NOW (waiting up to 30 s)...");
    let origin = await_origin(&watcher, Duration::from_secs(30));
    println!("event classified as: {origin:?}");
    assert_eq!(
        origin,
        Some(InputOrigin::Human),
        "a physical event must be classified as human"
    );

    // Takeover must be immediate: the hook calls the gate from the callback itself.
    assert!(gate.taken_over(), "human input must trip the takeover gate");
    assert!(gate.epoch() >= 1, "human input must advance the epoch");
    println!(
        "takeover: taken_over={} epoch={} driveEnabled={}",
        gate.taken_over(),
        gate.epoch(),
        gate.drive_enabled()
    );

    // An action submitted after the takeover must stop before any injection.
    let queue = ActionQueue::new(gate.clone());
    let record = queue
        .submit(
            ActionRequest {
                id: "after-takeover".into(),
                idempotency_key: "after-takeover-key".into(),
                operation: ActionOperation::Key {
                    keys: vec!["Enter".into()],
                },
                base_seq: None,
                snapshot_epoch: None,
                semantic_role: None,
                semantic_name: None,
                requires_confirm: true,
            },
            &FrameService::default(),
            ActionContext {
                current_seq: 1,
                current_snapshot_epoch: 1,
                screen_changed_ratio: 0.0,
                now_mono_ms: 0,
                human_confirmed: true,
                input_origin: InputOrigin::Human,
            },
        )
        .expect("the queue answers even when refusing");
    println!(
        "action after takeover: status={:?} error={:?}",
        record.status, record.error_code
    );
    assert_eq!(
        record.status,
        ActionState::Aborted,
        "automation must stop once a human has taken control"
    );
    assert_eq!(
        record.error_code.as_deref(),
        Some(ErrorCode::TakenOver.as_str()),
        "the refusal must name the takeover, not a generic failure"
    );
}
