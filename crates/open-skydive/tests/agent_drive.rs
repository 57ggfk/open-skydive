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

#[test]
fn a_paused_session_resumes_but_a_terminated_one_never_does() {
    let gate = Gate::new();
    gate.enable_agent_drive();
    gate.pause_at("hud_pause", 10);
    assert_eq!(gate.status().state, "PAUSED");
    assert!(gate.status().resumable);
    let paused_epoch = gate.epoch();

    gate.resume().expect("a paused session resumes");
    let status = gate.status();
    assert_eq!(status.state, "ACTIVE");
    assert!(status.drive_enabled);
    assert!(status.stop_reason.is_none());
    assert!(
        status.epoch > paused_epoch,
        "resume must invalidate old leases"
    );

    gate.terminate_at("hud_terminate", 20);
    assert!(
        gate.resume().is_err(),
        "a terminated session can never resume"
    );
    assert_eq!(gate.status().state, "TERMINATED");
}

#[test]
fn resuming_an_active_session_is_refused() {
    let gate = Gate::new();
    gate.enable_agent_drive();
    assert!(
        gate.resume().is_err(),
        "only a paused session can be resumed"
    );
    assert_eq!(gate.status().state, "ACTIVE");
}
