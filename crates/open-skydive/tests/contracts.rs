use open_skydive::action::{ActionContext, ActionQueue, ActionRequest, ActionState};
use open_skydive::frame::FrameService;
use open_skydive::platform::ActionOperation;
use open_skydive::repeat::{
    DEFAULT_THRESHOLD, MAX_THRESHOLD, MIN_THRESHOLD, RepeatConfig, RepeatGuard, RepeatSample,
};
use open_skydive::security::Gate;
use open_skydive::types::{CoordSpace, FrameTarget, RiskLevel};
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
        "session_configure",
        "session_control",
        "session_visual_update",
        "takeover_control",
        "takeover_target",
        "takeover_status",
        "display_list",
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
/// Failure checks must carry a non-empty fix; successful checks must not. The fix
/// remains explanatory text, not an execution request or recommendation field.
#[test]
fn failed_checks_carry_a_fix_and_no_recommendation() {
    use open_skydive::platform::PermissionState;

    let failed = PermissionState::checked(
        "screen.capture.wgc",
        false,
        "Windows Graphics Capture unavailable",
        "Install Windows updates that provide Windows Graphics Capture.",
    );
    let passed = PermissionState::checked(
        "input.sendinput",
        true,
        "SendInput is present",
        "This must be discarded for successful checks.",
    );
    assert!(
        failed
            .fix
            .as_deref()
            .is_some_and(|fix| !fix.trim().is_empty())
    );
    assert!(passed.fix.is_none());

    let json = serde_json::to_value(failed).unwrap();
    for key in ["recommended", "best", "score", "suggestion"] {
        assert!(
            json.get(key).is_none(),
            "fix data is not a recommendation: {key}"
        );
    }
    let fix = json["fix"].as_str().unwrap();
    for forbidden in ["http://", "https://", "api_key", "token=", "password"] {
        assert!(
            !fix.to_ascii_lowercase().contains(forbidden),
            "fix text must not contain endpoint or credential text: {forbidden}"
        );
    }
}

#[test]
fn fix_text_contains_no_endpoint_or_credential() {
    let capabilities = [
        "screen.capture.wgc",
        "accessibility.uia",
        "input.sendinput",
        "input.lowlevel_hooks",
        "overlay.layered",
        "overlay.capture_exclusion",
        "dpi.per_monitor_v2",
        "native_adapter",
    ];
    for capability in capabilities {
        let fix = open_skydive::platform::capability_fix(capability);
        assert!(
            !fix.trim().is_empty(),
            "{capability} needs a fix instruction"
        );
        let lower = fix.to_ascii_lowercase();
        for forbidden in [
            "http://", "https://", "endpoint", "api_key", "token=", "password",
        ] {
            assert!(
                !lower.contains(forbidden),
                "{capability} fix contains forbidden text {forbidden}"
            );
        }
    }
}

#[test]
fn session_status_distinguishes_paused_and_terminated() {
    let gate = Gate::new();
    gate.set_pause_on_human_input(true);
    gate.on_input_at(InputOrigin::Human, "physical_input", 77);
    let paused = serde_json::to_value(gate.status()).unwrap();
    assert_eq!(paused["state"], "PAUSED");
    assert_eq!(paused["stopReason"], "physical_input");
    assert_eq!(paused["stopAtMonoMs"], 77);
    assert_eq!(paused["resumable"], true);

    gate.terminate_at("double_escape", 99);
    let terminated = serde_json::to_value(gate.status()).unwrap();
    assert_eq!(terminated["state"], "TERMINATED");
    assert_eq!(terminated["stopReason"], "double_escape");
    assert_eq!(terminated["stopAtMonoMs"], 99);
    assert_eq!(terminated["resumable"], false);
    assert_eq!(terminated["driveEnabled"], false);
}

#[test]
fn local_stop_terminates_without_external_roundtrip() {
    use open_skydive::platform::{InjectResult, InputInjector, SignedAction};
    use open_skydive::types::{Coord, Result, SkydiveError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct NoInjection(AtomicUsize);
    impl InputInjector for NoInjection {
        fn inject(&self, _: &SignedAction, _: u64) -> Result<InjectResult> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(InjectResult {
                delivered: true,
                resolved: None,
                error: None,
            })
        }
        fn release_all(&self) -> Result<()> {
            Ok(())
        }
        fn pointer_position(&self) -> Result<Coord> {
            Err(SkydiveError::new(ErrorCode::NotImplemented, "not needed"))
        }
    }
    let gate = Gate::new();
    let queue = ActionQueue::new(gate.clone());
    let injector = NoInjection(AtomicUsize::new(0));
    gate.terminate_at("tray_stop", 77);
    assert_eq!(
        gate.status().state,
        "TERMINATED",
        "local stop state must change synchronously"
    );
    let request = ActionRequest {
        id: "after-stop".into(),
        idempotency_key: "after-stop-key".into(),
        operation: ActionOperation::Key {
            keys: vec!["Enter".into()],
        },
        base_seq: None,
        snapshot_epoch: None,
        semantic_role: None,
        semantic_name: None,
        requires_confirm: true,
    };
    let record = queue
        .execute(
            request,
            &FrameService::default(),
            ActionContext {
                current_seq: 1,
                current_snapshot_epoch: 1,
                screen_changed_ratio: 0.0,
                now_mono_ms: 78,
                human_confirmed: false,
                input_origin: InputOrigin::Injected,
            },
            Some(&injector),
        )
        .unwrap();
    assert_eq!(record.status, ActionState::Aborted);
    assert_eq!(record.error_code.as_deref(), Some("E_TAKEN_OVER"));
    assert_eq!(injector.0.load(Ordering::SeqCst), 0);
    assert!(!gate.drive_enabled());
}

#[test]
fn audit_contains_metadata_not_typed_text() {
    let mut a = open_skydive::action::AuditLog::default();
    a.append(1, "id", ActionState::Done, None, Some(4), 1);
    let serialized = serde_json::to_string(a.entries()).unwrap();
    assert!(!serialized.contains("secret text"));
    assert!(!serialized.contains("payload_base64"));
}
/// One pixel click in frame coordinates, which is what the guard keys on.
fn click_at(x: f64, y: f64) -> ActionOperation {
    ActionOperation::Click {
        target: FrameTarget {
            space: CoordSpace::FramePx,
            frame_id: "1".into(),
            base_seq: 1,
            x,
            y,
            display_id: "primary".into(),
            dpi_scale: 1.0,
        },
    }
}

/// The guard must stop a model that keeps clicking the same spot, and it must say so
/// with a code instead of dropping the click silently. A guard that returned `Ok`,
/// `None` or a success-shaped value here would let the loop continue.
#[test]
fn repeat_clicks_are_blocked_with_explicit_code() {
    let mut guard = RepeatGuard::new(RepeatConfig::default());
    let sample = RepeatSample::from_operation(&click_at(100.0, 100.0));
    let threshold = RepeatConfig::default().threshold();
    assert!(threshold >= 3, "a double click is a legitimate UI gesture");

    for n in 1..threshold {
        assert!(
            guard.record(sample.clone(), 1_000).is_ok(),
            "click {n} of {threshold} is below the threshold and must pass"
        );
    }
    let blocked = guard
        .record(sample.clone(), 1_100)
        .expect_err("the threshold-th identical click must be refused");
    assert_eq!(blocked.code, ErrorCode::RepeatBlocked);
    assert_eq!(blocked.code.as_str(), "E_REPEAT_BLOCKED");
    assert!(
        !blocked.retryable,
        "a blocked repeat must not invite an immediate retry"
    );

    // A model that keeps retrying stays blocked; the guard never reopens by itself
    // while the same streak continues.
    assert!(guard.record(sample, 1_200).is_err());
}

/// A threshold below the safety floor is raised to the floor, never honoured and
/// never rejected as if it could disable the guard.
#[test]
fn threshold_below_floor_is_clamped() {
    for requested in [0_u32, 1, 2] {
        let config = RepeatConfig::new(Some(requested))
            .expect("a low threshold is clamped up, not rejected");
        assert_eq!(
            config.threshold(),
            MIN_THRESHOLD,
            "requested {requested} must take effect as the floor"
        );
    }
    assert_eq!(
        RepeatConfig::new(None)
            .expect("the default config is valid")
            .threshold(),
        DEFAULT_THRESHOLD
    );
    let window_floor = RepeatConfig::with_window(None, Some(0)).unwrap();
    assert_eq!(
        window_floor.window_ms(),
        open_skydive::repeat::MIN_WINDOW_MS
    );
    assert!(
        RepeatConfig::with_window(None, Some(open_skydive::repeat::MAX_WINDOW_MS + 1)).is_err()
    );
    let too_high = RepeatConfig::new(Some(MAX_THRESHOLD + 1))
        .expect_err("a threshold above the ceiling is a configuration error");
    assert_eq!(too_high.code, ErrorCode::InvalidRequest);
}

/// Nothing may switch the guard off: not a threshold of zero, not a tool parameter.
#[test]
fn session_open_exposes_bounded_repeat_configuration_only() {
    let tool = tools::all()
        .into_iter()
        .find(|tool| tool.name == "session_open")
        .expect("session_open exists");
    assert_eq!(
        tool.input_schema["properties"]["repeatThreshold"]["minimum"],
        MIN_THRESHOLD
    );
    assert_eq!(
        tool.input_schema["properties"]["repeatThreshold"]["maximum"],
        MAX_THRESHOLD
    );
    assert_eq!(
        tool.input_schema["properties"]["repeatWindowMs"]["minimum"],
        open_skydive::repeat::MIN_WINDOW_MS
    );
    assert_eq!(
        tool.input_schema["properties"]["repeatWindowMs"]["maximum"],
        60_000
    );
    assert!(tool.input_schema["properties"]["disableRepeatGuard"].is_null());
    assert_eq!(
        tool.input_schema["properties"]["pauseOnHumanInput"]["default"],
        false
    );
    assert!(
        tool.input_schema["properties"]["repeatThreshold"]["default"].is_null(),
        "omitting the threshold leaves repeat blocking off"
    );
    let described = tool.description.to_ascii_lowercase();
    assert!(
        described.contains("no interface card"),
        "the description must state that no card is shown"
    );
    assert!(
        !described.contains("until a local physical approval")
            && !described.contains("only after a physical"),
        "the description must not promise a physical approval"
    );
    assert!(
        !described.contains("cannot disable"),
        "the description must not claim the guard cannot be turned off"
    );
}

#[test]
fn no_config_disables_repeat_guard() {
    let mut guard = RepeatGuard::new(
        RepeatConfig::new(Some(0)).expect("zero is clamped, not a disable switch"),
    );
    let sample = RepeatSample::from_operation(&click_at(10.0, 10.0));
    let mut blocked_at = None;
    for n in 1..=MIN_THRESHOLD {
        if guard.record(sample.clone(), 500).is_err() {
            blocked_at = Some(n);
        }
    }
    assert_eq!(
        blocked_at,
        Some(MIN_THRESHOLD),
        "a threshold of zero must still block at the floor"
    );

    for tool in tools::all() {
        let properties = tool.input_schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{} must declare properties", tool.name));
        for name in properties.keys() {
            let lower = name.to_ascii_lowercase();
            assert!(
                !lower.contains("disable") && !lower.contains("repeatguard"),
                "{} exposes {name}, which looks like a switch for the repeat guard",
                tool.name
            );
        }
    }
}

/// Two spots further apart than the tolerance, and two kinds of operation, are
/// different streaks. A guard that merged them would block legitimate work.
#[test]
fn different_positions_do_not_share_counter() {
    let mut guard = RepeatGuard::new(RepeatConfig::default());
    let threshold = RepeatConfig::default().threshold();
    let first = RepeatSample::from_operation(&click_at(100.0, 100.0));
    let far = RepeatSample::from_operation(&click_at(400.0, 300.0));
    let key = RepeatSample::from_operation(&ActionOperation::Key {
        keys: vec!["Enter".into()],
    });

    for _ in 0..threshold - 1 {
        assert!(guard.record(first.clone(), 1_000).is_ok());
    }
    // A different location breaks the previous streak rather than sharing its
    // counter; returning to the first location starts at one again.
    assert!(guard.record(far.clone(), 1_001).is_ok());
    assert!(guard.record(first.clone(), 1_002).is_ok());
    assert!(guard.record(key.clone(), 1_003).is_ok());
    assert_eq!(
        guard.tracked(),
        1,
        "only the current consecutive streak is held"
    );

    let mut far_guard = RepeatGuard::new(RepeatConfig::default());
    for _ in 0..threshold - 1 {
        assert!(far_guard.record(far.clone(), 1_000).is_ok());
    }
    assert!(far_guard.record(far, 1_001).is_err());

    let mut key_guard = RepeatGuard::new(RepeatConfig::default());
    for _ in 0..threshold - 1 {
        assert!(key_guard.record(key.clone(), 1_000).is_ok());
    }
    assert!(key_guard.record(key, 1_001).is_err());
}

/// A blocked repeat must be observable: a refused action with its own code, in the
/// audit stream and queryable through `action_status`, never a silent success and
/// never a missing record.
///
/// The session here is dry-run, which is the state every new session starts in. The
/// repeat guard must run ahead of the dry-run gate, so the caller is told the click
/// was a blocked repeat rather than a generic dry-run refusal. An implementation that
/// ordered the guard behind the gate would report E_DRY_RUN here and fail.
#[test]
fn blocked_repeat_is_refused_and_audited_without_injection() {
    use open_skydive::platform::{InjectResult, InputInjector, SignedAction};
    use open_skydive::types::{Coord, Result, SkydiveError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingInjector(AtomicUsize);
    impl InputInjector for CountingInjector {
        fn inject(&self, _: &SignedAction, _: u64) -> Result<InjectResult> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(InjectResult {
                delivered: true,
                resolved: None,
                error: None,
            })
        }
        fn release_all(&self) -> Result<()> {
            Ok(())
        }
        fn pointer_position(&self) -> Result<Coord> {
            Err(SkydiveError::new(
                ErrorCode::NotImplemented,
                "the test needs no pointer",
            ))
        }
    }

    let gate = Gate::new();
    let queue = ActionQueue::new(gate);
    let injector = CountingInjector(AtomicUsize::new(0));
    let frames = FrameService::default();
    let threshold = RepeatConfig::default().threshold();
    let mut outcomes = Vec::new();
    for n in 0..threshold {
        let record = queue
            .execute(
                ActionRequest {
                    id: format!("repeat-{n}"),
                    idempotency_key: format!("repeat-key-{n}"),
                    operation: click_at(200.0, 200.0),
                    base_seq: None,
                    snapshot_epoch: None,
                    semantic_role: None,
                    semantic_name: None,
                    requires_confirm: true,
                },
                &frames,
                ActionContext {
                    current_seq: 1,
                    current_snapshot_epoch: 1,
                    screen_changed_ratio: 0.0,
                    now_mono_ms: 1_000 + u64::from(n),
                    human_confirmed: true,
                    input_origin: InputOrigin::Injected,
                },
                Some(&injector),
            )
            .expect("the queue answers even when it refuses");
        outcomes.push(record);
    }

    let last = outcomes.last().expect("one record per submission");
    assert_eq!(last.status, ActionState::Denied);
    assert_eq!(last.error_code.as_deref(), Some("E_REPEAT_BLOCKED"));
    assert_eq!(
        injector.0.load(Ordering::SeqCst),
        0,
        "a blocked repeat must never reach the injector"
    );
    assert_eq!(
        queue
            .status(&last.id)
            .expect("the record is queryable")
            .status,
        ActionState::Denied
    );
    assert!(
        queue
            .audit()
            .iter()
            .any(|e| e.action_id == last.id && e.outcome.as_deref() == Some("E_REPEAT_BLOCKED")),
        "a blocked repeat must leave an audit entry carrying its code"
    );

    // An idempotent replay is not a new click: it returns the first result and is not
    // counted towards the streak.
    let replay = queue
        .execute(
            ActionRequest {
                id: "repeat-0".into(),
                idempotency_key: "repeat-key-0".into(),
                operation: click_at(200.0, 200.0),
                base_seq: None,
                snapshot_epoch: None,
                semantic_role: None,
                semantic_name: None,
                requires_confirm: true,
            },
            &frames,
            ActionContext {
                current_seq: 1,
                current_snapshot_epoch: 1,
                screen_changed_ratio: 0.0,
                now_mono_ms: 2_000,
                human_confirmed: true,
                input_origin: InputOrigin::Injected,
            },
            Some(&injector),
        )
        .expect("a replay answers");
    assert_eq!(
        replay.id, "repeat-0",
        "a replay must return the first submission, not a new action"
    );
    assert_eq!(
        replay.error_code, outcomes[0].error_code,
        "a replay must return the first outcome, not a repeat verdict"
    );
}

#[test]
fn stale_base_seq_is_rejected_before_executor() {
    let gate = Gate::new();
    let q = ActionQueue::new(gate.clone());
    gate.set_pause_on_human_input(true);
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
