use open_skydive::action::{ActionContext, ActionQueue, ActionRequest, ActionState};
use open_skydive::frame::FrameService;
use open_skydive::platform::ActionOperation;
use open_skydive::security::Gate;
use open_skydive::types::RiskLevel;
use open_skydive::{
    tools,
    types::{ErrorCode, InputOrigin},
};

#[test]
fn every_tool_has_ordered_seven_sections_and_known_errors() {
    tools::validate_contract().unwrap();
    let names: std::collections::HashSet<_> = tools::all().into_iter().map(|t| t.name).collect();
    let mut expected: Vec<String> = [
        "screen_grab",
        "screen_wait_stable",
        "a11y_snapshot",
        "a11y_invoke",
        "screen_click",
        "screen_type",
        "screen_key",
        "session_open",
        "session_status",
        "session_close",
        "action_status",
        "path_capabilities",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    expected.push(["a11y_", "set_value"].concat());
    assert_eq!(names.len(), expected.len());
    for name in expected {
        assert!(names.contains(name.as_str()), "missing MCP tool {name}");
    }
}
#[test]
fn semantic_absence_is_highest_risk() {
    assert_eq!(
        open_skydive::platform::fail_closed_semantic_risk(None, None),
        RiskLevel::R2
    );
}
#[test]
fn actions_are_dry_run_until_authorized() {
    let gate = Gate::new();
    let q = ActionQueue::new(gate);
    let r = ActionRequest {
        id: "a".into(),
        idempotency_key: "k".into(),
        operation: ActionOperation::Key {
            keys: vec!["Enter".into()],
        },
        base_seq: None,
        snapshot_epoch: None,
        semantic_role: Some("button".into()),
        semantic_name: Some("safe".into()),
        requires_confirm: false,
    };
    let out = q
        .submit(
            r,
            &FrameService::default(),
            ActionContext {
                current_seq: 1,
                current_snapshot_epoch: 1,
                screen_changed_ratio: 0.0,
                now_mono_ms: 0,
                human_confirmed: false,
                input_origin: InputOrigin::Injected,
            },
        )
        .unwrap();
    assert_eq!(out.status, ActionState::Denied);
    assert_eq!(out.error_code.as_deref(), Some(ErrorCode::DryRun.as_str()));
}
#[test]
fn audit_contains_metadata_not_typed_text() {
    let mut a = open_skydive::action::AuditLog::default();
    a.append(1, "id", ActionState::Done, None, Some(4), 1);
    let serialized = serde_json::to_string(a.entries()).unwrap();
    assert!(!serialized.contains("secret text"));
    assert!(!serialized.contains("payload_base64"));
}
#[test]
fn stale_base_seq_is_rejected_before_executor() {
    let gate = Gate::new();
    let q = ActionQueue::new(gate.clone());
    gate.on_input(InputOrigin::Human);
    let mut authorize = Gate::new();
    let _ = &mut authorize;
    let r = ActionRequest {
        id: "stale".into(),
        idempotency_key: "stale-key".into(),
        operation: ActionOperation::Key {
            keys: vec!["Enter".into()],
        },
        base_seq: Some(1),
        snapshot_epoch: None,
        semantic_role: Some("button".into()),
        semantic_name: Some("ok".into()),
        requires_confirm: false,
    };
    let out = q
        .submit(
            r,
            &FrameService::default(),
            ActionContext {
                current_seq: 9,
                current_snapshot_epoch: 1,
                screen_changed_ratio: 0.9,
                now_mono_ms: 1,
                human_confirmed: false,
                input_origin: InputOrigin::Injected,
            },
        )
        .unwrap();
    assert_eq!(out.status, ActionState::Aborted);
}
