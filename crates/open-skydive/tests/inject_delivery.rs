//! An injected click that never reaches the desktop must not be reported as done.
//!
//! `SendInput` returns the number of events it accepted, and the system accepts them
//! even when it then drops them (for example when the foreground window belongs to a
//! more privileged process). The injector therefore has to verify delivery itself.
use open_skydive::types::ErrorCode;

#[test]
fn a_blocked_injection_has_its_own_error_code_and_explains_the_cause() {
    let code = ErrorCode::InjectBlocked;
    assert_eq!(code.as_str(), "E_INJECT_BLOCKED");
    assert_eq!(ErrorCode::parse("E_INJECT_BLOCKED"), Some(code));
    assert!(
        ErrorCode::ALL.contains(&code),
        "the code must be part of the shared enum"
    );
}

/// The refusal text must name the likely causes instead of leaving the agent guessing.
#[test]
fn the_blocked_message_names_the_likely_causes() {
    let error = open_skydive::windows::inject::blocked_message(0, 0, 100, 200);
    assert_eq!(error.code, ErrorCode::InjectBlocked);
    let text = error.message.to_ascii_lowercase();
    for expected in ["integrity", "privilege", "pointer", "sendinput"] {
        assert!(text.contains(expected), "missing {expected} in: {text}");
    }
    assert!(
        text.contains("100") && text.contains("200"),
        "the message must report where the pointer actually is: {text}"
    );
}

/// A click is only delivered when the pointer really moved to the requested point.
#[test]
fn a_click_is_delivered_only_when_the_pointer_reaches_the_target() {
    use open_skydive::windows::inject::click_delivered;

    // Pointer landed exactly on the target.
    assert!(click_delivered(0, 0, 300, 200, 300, 200));
    // One pixel off is still the same point for a 1px target tolerance.
    assert!(click_delivered(0, 0, 300, 200, 301, 200));
    // The pointer never moved: the event was dropped.
    assert!(!click_delivered(0, 0, 300, 200, 0, 0));
    // The pointer is somewhere else entirely.
    assert!(!click_delivered(0, 0, 300, 200, 900, 700));
}
