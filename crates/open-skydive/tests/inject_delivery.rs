//! An injected click that never reaches the desktop must not be reported as done.
//!
//! `SendInput` reports how many events it accepted, and the system accepts them even when
//! it then drops them. The injector therefore verifies delivery itself, by polling the
//! pointer until it reaches the requested point or the budget runs out.
use open_skydive::types::ErrorCode;
use open_skydive::windows::inject::{DeliveryOutcome, PollStep, click_delivered, wait_for_pointer};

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

/// A pointer that cannot be read is a capability problem, not a blocked injection.
#[test]
fn an_unreadable_pointer_is_a_path_problem_not_a_blocked_injection() {
    let error = open_skydive::windows::inject::unreadable_pointer_message();
    assert_eq!(
        error.code,
        ErrorCode::PathUnavailable,
        "an unreadable pointer must not be reported as a blocked injection"
    );
}

/// The tolerance must absorb the rounding of the absolute-coordinate conversion.
///
/// `click_at` maps a pixel to the 0..65535 absolute range with integer division, which
/// floors and therefore loses up to one pixel per axis. The tolerance has to be strictly
/// wider than that error, otherwise a correctly delivered move can be judged undelivered.
#[test]
fn the_tolerance_is_wider_than_the_coordinate_rounding_error() {
    assert!(
        click_delivered(0, 0, 300, 200, 301, 201),
        "one pixel of rounding per axis must still count as delivered"
    );
    assert!(
        click_delivered(0, 0, 300, 200, 302, 202),
        "the tolerance must leave headroom beyond the rounding bound"
    );
    assert!(
        !click_delivered(0, 0, 300, 200, 0, 0),
        "a pointer that never moved is not delivered"
    );
    assert!(
        !click_delivered(0, 0, 300, 200, 900, 700),
        "a pointer somewhere else is not delivered"
    );
}

/// The wait is a pure function over a poll source, so all three outcomes are testable
/// without a real desktop.
#[test]
fn waiting_reports_delivered_never_arrived_and_timeout() {
    // Reaches the target on the third poll.
    let mut step = 0;
    let delivered = wait_for_pointer(300, 200, 20, 10, || {
        step += 1;
        match step {
            1 => PollStep::At(0, 0),
            2 => PollStep::At(120, 90),
            _ => PollStep::At(300, 200),
        }
    });
    assert_eq!(delivered, DeliveryOutcome::Delivered { polls: 3 });

    // Never reaches the target: every poll sees the same wrong place.
    let never = wait_for_pointer(300, 200, 20, 10, || PollStep::At(10, 10));
    assert_eq!(
        never,
        DeliveryOutcome::NeverArrived {
            polls: 20,
            pointer: (10, 10)
        }
    );

    // The pointer cannot be read at all.
    let unreadable = wait_for_pointer(300, 200, 20, 10, || PollStep::Unreadable);
    assert_eq!(unreadable, DeliveryOutcome::Unreadable);
}

/// The budget bounds the wait: a pointer that arrives only after the deadline is not
/// delivered, and the poll count never exceeds the budget.
#[test]
fn the_poll_budget_is_respected() {
    let mut polls = 0;
    let outcome = wait_for_pointer(300, 200, 5, 10, || {
        polls += 1;
        PollStep::At(0, 0)
    });
    assert_eq!(polls, 5, "the wait must stop at the budget");
    assert_eq!(
        outcome,
        DeliveryOutcome::NeverArrived {
            polls: 5,
            pointer: (0, 0)
        }
    );
}
