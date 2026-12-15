//! Regression tests for the four defects found in self-review before M0 was committed.
//!
//! Each test names the production change that would make it fail:
//! - dropping `sid` from the `screen_grab` schema
//! - dispatching a click without re-sampling the screen after the consent wait
//! - copying the encoded image into the text content as well as the image content
//! - wrapping a failed action in one generic error code
use open_skydive::action::{ActionRecord, ActionState};
use open_skydive::daemon;
use open_skydive::frame::{EncodeSpec, FrameService, RawFrame};
use open_skydive::types::ErrorCode;
use serde_json::json;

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

/// Defect 1: `screen_grab` was advertised without `sid`, so a conforming client
/// omitted it and the daemon rejected the call with E_INVALID_REQUEST.
#[test]
fn screen_grab_schema_requires_sid() {
    let tools = open_skydive::tools::all();
    let grab = tools
        .iter()
        .find(|t| t.name == "screen_grab")
        .expect("screen_grab must exist");
    let required = grab.input_schema["required"]
        .as_array()
        .expect("screen_grab must declare a required list");
    assert!(
        required.iter().any(|v| v.as_str() == Some("sid")),
        "screen_grab must require sid, got {required:?}"
    );
    assert!(
        grab.input_schema["properties"]["sid"].is_object(),
        "screen_grab must declare the sid property"
    );

    // The same contract holds for every session-scoped tool; only the two
    // session-independent tools may omit sid.
    for tool in &tools {
        if tool.name == "session_open" || tool.name == "path_capabilities" {
            continue;
        }
        let required = tool.input_schema["required"]
            .as_array()
            .unwrap_or_else(|| panic!("{} must declare a required list", tool.name));
        assert!(
            required.iter().any(|v| v.as_str() == Some("sid")),
            "{} must require sid",
            tool.name
        );
    }
}

/// Defect 2: the screen was sampled before the consent card, so a change that
/// happened while the human was deciding was never observed.
#[test]
fn consent_wait_resamples_before_dispatch() {
    let mut frames = FrameService::default();
    frames
        .ingest(raw(1), EncodeSpec::default(), 0, false)
        .unwrap()
        .unwrap();
    let seq_before = frames.latest().unwrap().seq;

    // An unchanged screen passes and refreshes the verified timestamp without
    // publishing a duplicate frame.
    daemon::resample_after_consent(&mut frames, raw(1), 9_000)
        .expect("an unchanged screen must survive the consent wait");
    assert_eq!(frames.latest().unwrap().seq, seq_before);
    assert_eq!(frames.latest().unwrap().captured_at_mono_ms, 9_000);

    // A screen that changed during the consent wait must refuse the action.
    let mut changed = FrameService::default();
    changed
        .ingest(raw(1), EncodeSpec::default(), 0, false)
        .unwrap()
        .unwrap();
    let err = daemon::resample_after_consent(&mut changed, raw(200), 9_000)
        .expect_err("a changed screen must be refused");
    assert_eq!(err.code, ErrorCode::FrameExpired);
}

/// Defect 3: the encoded frame was returned both as an image content item and
/// inside the text content, so every byte crossed the wire twice.
#[test]
fn screen_grab_result_carries_image_bytes_exactly_once() {
    let payload = "T1BGRS1NQVktTUFSS0VSLU5PVC1MT0c=";
    let data = json!({
        "seq": 1,
        "width": 4,
        "height": 4,
        "encoding": "png",
        "bytes": 16,
        "payload_base64": payload,
    });
    let result = daemon::tool_result("screen_grab", data);
    let serialized = serde_json::to_string(&result).unwrap();

    assert_eq!(
        serialized.matches(payload).count(),
        1,
        "image bytes must appear exactly once in the tool result"
    );
    assert!(
        result["structuredContent"].get("payload_base64").is_none(),
        "structured content must not repeat the image bytes"
    );
    let content = result["content"].as_array().expect("content list");
    assert_eq!(content.len(), 1, "screen_grab returns one content item");
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/png");
    assert!(
        !content.iter().any(|c| c["type"] == "text"),
        "screen_grab must not add a text item next to the image"
    );

    // A non-image tool keeps its text rendering.
    let other = daemon::tool_result("session_status", json!({"state": "DRY_RUN"}));
    assert_eq!(other["content"][0]["type"], "text");
    assert_eq!(other["structuredContent"]["state"], "DRY_RUN");
}

/// Defect 4: every non-DONE action was reported as one generic code, so the
/// caller could not tell a stale target from an injection failure.
#[test]
fn action_failure_preserves_the_specific_error_code() {
    let injected = ActionRecord {
        id: "a".into(),
        status: ActionState::Failed,
        error_code: Some("E_INJECT_FAILED".into()),
        resolved: None,
    };
    assert_eq!(
        daemon::action_failure_code(&injected),
        ErrorCode::InjectFailed
    );

    let taken = ActionRecord {
        id: "b".into(),
        status: ActionState::Aborted,
        error_code: Some("E_TAKEN_OVER".into()),
        resolved: None,
    };
    assert_eq!(daemon::action_failure_code(&taken), ErrorCode::TakenOver);

    let stale = ActionRecord {
        id: "c".into(),
        status: ActionState::StaleRefused,
        error_code: Some("E_FRAME_EXPIRED".into()),
        resolved: None,
    };
    assert_eq!(daemon::action_failure_code(&stale), ErrorCode::FrameExpired);

    // Only a record without a usable code falls back to the generic one.
    let unknown = ActionRecord {
        id: "d".into(),
        status: ActionState::Failed,
        error_code: None,
        resolved: None,
    };
    assert_eq!(daemon::action_failure_code(&unknown), ErrorCode::Internal);

    // The MCP error envelope carries that exact code to the client.
    let envelope = daemon::tool_error(&open_skydive::types::SkydiveError::new(
        daemon::action_failure_code(&injected),
        "action did not complete",
    ));
    assert_eq!(envelope["isError"], json!(true));
    assert_eq!(
        envelope["structuredContent"]["error"]["code"],
        json!("E_INJECT_FAILED")
    );
}
