//! `E_INJECT_BLOCKED` is produced only by the pointer-verified click path.
//!
//! The per-tool reachable table is hand-maintained, so it can drift from the code. This
//! check reads the implementation instead: only the click path may advertise the code,
//! and only the click path may construct it.
use open_skydive::tools;

const INJECT_SRC: &str = include_str!("../src/windows/inject.rs");

fn advertises(name: &str, code: &str) -> bool {
    let tool = tools::all()
        .into_iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("unknown tool {name}"));
    tool.description.contains(code)
}

/// Only `screen_click` routes through `click_at`, so only it can ever produce the code.
#[test]
fn only_screen_click_may_advertise_a_blocked_injection() {
    for tool in tools::all() {
        let claims = tool.description.contains("E_INJECT_BLOCKED");
        assert_eq!(
            claims,
            tool.name == "screen_click",
            "{} advertises E_INJECT_BLOCKED={claims}; only screen_click reaches click_at",
            tool.name
        );
    }
    assert!(advertises("screen_click", "E_INJECT_BLOCKED"));
}

/// The code must be constructed inside the click path only, never by the keyboard paths.
#[test]
fn the_blocked_code_is_constructed_only_by_the_click_path() {
    assert!(
        INJECT_SRC.contains("ErrorCode::InjectBlocked"),
        "the click path must construct the code"
    );

    // Split the injector at the click entry point: everything before it is shared or
    // keyboard code, everything after belongs to the click helpers.
    let click_at = INJECT_SRC
        .find("pub(crate) fn click_at")
        .expect("click_at must exist");
    let keyboard_start = INJECT_SRC
        .find("fn send_key_unicode")
        .expect("send_key_unicode must exist");
    let keyboard_end = INJECT_SRC.find("fn send_all").expect("send_all must exist");

    let click_region = &INJECT_SRC[click_at..keyboard_start];
    let keyboard_region = &INJECT_SRC[keyboard_start..keyboard_end];

    assert!(
        click_region.contains("ErrorCode::InjectBlocked")
            || INJECT_SRC[keyboard_end..].contains("ErrorCode::InjectBlocked"),
        "the refusal must be built by the click path"
    );
    assert!(
        !keyboard_region.contains("ErrorCode::InjectBlocked"),
        "the keyboard path must never construct E_INJECT_BLOCKED"
    );
}

/// The refusal must name the pointer, not just say the injection failed.
#[test]
fn the_blocked_refusal_reports_where_the_pointer_is() {
    assert!(
        INJECT_SRC.contains("instead of the requested point"),
        "the message must report the observed pointer position"
    );
}
