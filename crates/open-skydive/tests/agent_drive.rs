use open_skydive::action::{ActionContext, ActionQueue, ActionRequest, ActionState};
use open_skydive::frame::FrameService;
use open_skydive::platform::ActionOperation;
use open_skydive::security::Gate;
use open_skydive::types::InputOrigin;

#[test]
fn agent_opened_session_drives_without_a_human_interface_approval() {
    let gate = Gate::new();
    gate.enable_agent_drive();
    assert_eq!(gate.status().state, "ACTIVE");
    assert!(gate.drive_enabled());
    let queue = ActionQueue::new(gate);
    let record = queue
        .execute(
            ActionRequest {
                id: "a".into(),
                idempotency_key: "k".into(),
                operation: ActionOperation::Key {
                    keys: vec!["Enter".into()],
                },
                base_seq: None,
                snapshot_epoch: None,
                semantic_role: None,
                semantic_name: None,
                requires_confirm: false,
            },
            &FrameService::default(),
            ActionContext {
                current_seq: 1,
                current_snapshot_epoch: 1,
                screen_changed_ratio: 0.0,
                now_mono_ms: 1,
                human_confirmed: false,
                input_origin: InputOrigin::Injected,
            },
            None,
        )
        .unwrap();
    assert_ne!(record.error_code.as_deref(), Some("E_DRY_RUN"));
    assert_ne!(record.error_code.as_deref(), Some("E_CONFIRM_REQUIRED"));
}

#[test]
fn physical_input_does_not_pause_by_default() {
    let gate = Gate::new();
    gate.enable_agent_drive();
    assert!(!gate.on_input(InputOrigin::Human));
    assert_eq!(gate.status().state, "ACTIVE");
    gate.set_pause_on_human_input(true);
    assert!(gate.on_input(InputOrigin::Human));
    assert_eq!(gate.status().state, "PAUSED");
}
