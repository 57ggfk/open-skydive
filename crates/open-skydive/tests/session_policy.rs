use open_skydive::session::SessionPolicy;
use serde_json::json;

#[test]
fn policy_records_conversation_confirmation_without_granting_drive() {
    let mut policy = SessionPolicy::from_args(
        &json!({"sessionMode":"key_steps","userConfirmation":{"scope":"demo","confirmed":true}}),
    )
    .unwrap();
    assert_eq!(policy.mode, "key_steps");
    assert_eq!(policy.confirmations.len(), 1);
    policy
        .record(&json!({"scope":"next-step","confirmed":true}))
        .unwrap();
    assert_eq!(policy.confirmations.len(), 2);
    assert_eq!(
        SessionPolicy::from_args(&json!({})).unwrap().mode,
        "unattended"
    );
}

#[test]
fn policy_rejects_unknown_modes_and_unbounded_records() {
    assert!(SessionPolicy::from_args(&json!({"sessionMode":"typo"})).is_err());
    let mut p = SessionPolicy::from_args(&json!({})).unwrap();
    assert!(p.record(&json!("not a confirmation object")).is_err());
    assert!(
        p.record(&json!({"scope":"x".repeat(1025),"confirmed":true}))
            .is_err()
    );
}
