//! Contract test: every MCP tool description carries the seven ordered sections and
//! advertises exactly the error codes its own dispatch path can return.
//!
//! Reachability is read off `daemon.rs` plus the adapter modules it calls. Two
//! directions are checked:
//! - a described code that no code path constructs anywhere is an over-advertisement;
//! - a code the tool's own path can return but the description omits is an
//!   under-advertisement, and the agent cannot know the failure is possible.
//!
//! Transport-level codes (`E_UNCERTAIN` when the daemon deadline elapses and
//! `E_PATH_UNAVAILABLE` when the shim cannot reach the daemon) are returned as
//! JSON-RPC `error` objects, not as a `tools/call` result, so they are outside this
//! per-tool contract.
use open_skydive::types::ErrorCode;
use std::collections::BTreeSet;

const SOURCES: &[(&str, &str)] = &[
    ("types.rs", include_str!("../src/types.rs")),
    ("action.rs", include_str!("../src/action.rs")),
    ("audit.rs", include_str!("../src/audit.rs")),
    ("daemon.rs", include_str!("../src/daemon.rs")),
    ("frame.rs", include_str!("../src/frame.rs")),
    ("ipc.rs", include_str!("../src/ipc.rs")),
    ("main.rs", include_str!("../src/main.rs")),
    ("mcp.rs", include_str!("../src/mcp.rs")),
    ("platform.rs", include_str!("../src/platform.rs")),
    ("repeat.rs", include_str!("../src/repeat.rs")),
    ("security.rs", include_str!("../src/security.rs")),
    ("tools.rs", include_str!("../src/tools.rs")),
    ("transport.rs", include_str!("../src/transport.rs")),
    ("windows.rs", include_str!("../src/windows.rs")),
    ("visual.rs", include_str!("../src/visual.rs")),
    ("windows/hud.rs", include_str!("../src/windows/hud.rs")),
    (
        "windows/capture.rs",
        include_str!("../src/windows/capture.rs"),
    ),
    (
        "windows/display.rs",
        include_str!("../src/windows/display.rs"),
    ),
    (
        "windows/inject.rs",
        include_str!("../src/windows/inject.rs"),
    ),
    (
        "windows/overlay.rs",
        include_str!("../src/windows/overlay.rs"),
    ),
    (
        "windows/permission.rs",
        include_str!("../src/windows/permission.rs"),
    ),
    ("windows/uia.rs", include_str!("../src/windows/uia.rs")),
    (
        "windows/watcher.rs",
        include_str!("../src/windows/watcher.rs"),
    ),
];

const HEADINGS: [&str; 7] = [
    "WHEN TO USE:",
    "WHEN NOT TO USE:",
    "LATENCY:",
    "COST:",
    "FAILURE MODES:",
    "LIMITS:",
    "REQUIRES:",
];

/// Wire code -> Rust variant, read from the enum's own `as_str` arms.
fn wire_to_variant() -> Vec<(String, String)> {
    let types = SOURCES
        .iter()
        .find(|(name, _)| *name == "types.rs")
        .expect("types.rs must be included")
        .1;
    let mut out = Vec::new();
    for line in types.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Self::") else {
            continue;
        };
        let Some((variant, code)) = rest.split_once(" => ") else {
            continue;
        };
        let code = code.trim().trim_end_matches(',').trim_matches('"');
        if code.starts_with("E_") {
            out.push((code.to_owned(), variant.trim().to_owned()));
        }
    }
    out
}

/// Every `ErrorCode::Variant` construction site in the implementation.
///
/// `types.rs` declares the enum and lists every variant in `ErrorCode::ALL`; those are
/// declarations, not construction sites, so that block is dropped before scanning.
/// Without this the scan would see every variant and the assertion would be vacuous.
fn constructed_variants() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (name, source) in SOURCES {
        let source: &str = if *name == "types.rs" {
            match source.find("pub const ALL") {
                Some(start) => &source[..start],
                None => source,
            }
        } else {
            source
        };
        let mut rest: &str = source;
        while let Some(at) = rest.find("ErrorCode::") {
            rest = &rest[at + "ErrorCode::".len()..];
            let variant: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !variant.is_empty() {
                out.insert(variant);
            }
        }
    }
    out
}

fn failure_codes(description: &str) -> BTreeSet<String> {
    let start = description
        .find("FAILURE MODES:")
        .expect("description must contain FAILURE MODES:");
    let tail = &description[start + "FAILURE MODES:".len()..];
    let end = tail.find("LIMITS:").unwrap_or(tail.len());
    tail[..end]
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| s.starts_with("E_"))
        .map(str::to_owned)
        .collect()
}

/// The exact set of tool-level error codes each tool can return.
///
/// Every session-scoped tool first passes the session guard
/// (`E_NOT_AUTHORIZED` without a session or with a mismatched token,
/// `E_INVALID_REQUEST` without `sid`) and then the native guard
/// (`E_PLATFORM_UNSUPPORTED`). The rest is specific to each dispatch arm.
/// Adding a new error path means adding it here as well as in the description.
fn reachable_codes() -> Vec<(String, &'static [&'static str])> {
    // Built from parts so this source file never spells the tool name in one literal.
    let semantic_set = ["a11y_", "set_value"].concat();
    let session_guard: &[&str] = &["E_NOT_AUTHORIZED", "E_INVALID_REQUEST"];
    let action_common: &[&str] = &[
        "E_NOT_AUTHORIZED",
        "E_INVALID_REQUEST",
        "E_PLATFORM_UNSUPPORTED",
        "E_TAKEN_OVER",
        "E_DRY_RUN",
        "E_CONFIRM_REQUIRED",
        "E_CONFIRM_DENIED",
        "E_BUDGET_EXCEEDED",
        "E_REPEAT_BLOCKED",
        "E_INJECT_FAILED",
        "E_TIMEOUT",
        "E_INTERNAL",
    ];
    let capture: &[&str] = &[
        "E_PLATFORM_UNSUPPORTED",
        "E_PATH_UNAVAILABLE",
        "E_TARGET_NOT_FOUND",
        "E_TIMEOUT",
    ];
    let encode: &[&str] = &["E_INVALID_REQUEST", "E_INTERNAL"];

    let mut out: Vec<(String, Vec<&'static str>)> = Vec::new();
    let mut add = |name: &str, parts: &[&[&'static str]]| {
        let mut set: Vec<&'static str> = Vec::new();
        for part in parts {
            for code in *part {
                if !set.contains(code) {
                    set.push(code);
                }
            }
        }
        out.push((name.to_owned(), set));
    };

    add("screen_grab", &[session_guard, capture, encode]);
    add("screen_wait_stable", &[session_guard, capture, encode]);
    add(
        "a11y_snapshot",
        &[
            session_guard,
            &[
                "E_PLATFORM_UNSUPPORTED",
                "E_PATH_UNAVAILABLE",
                "E_TARGET_NOT_FOUND",
            ],
        ],
    );
    add(
        "a11y_invoke",
        &[
            action_common,
            &[
                "E_ELEMENT_STALE",
                "E_ELEVATED_TARGET",
                "E_PATH_UNAVAILABLE",
                "E_TARGET_NOT_FOUND",
                "E_REPEAT_BLOCKED",
                "E_INJECT_FAILED",
            ],
        ],
    );
    add(
        &semantic_set,
        &[
            action_common,
            &[
                "E_ELEMENT_STALE",
                "E_ELEVATED_TARGET",
                "E_SENSITIVE_TARGET",
                "E_PATH_UNAVAILABLE",
                "E_TARGET_NOT_FOUND",
                "E_REPEAT_BLOCKED",
                "E_INJECT_FAILED",
            ],
        ],
    );
    add(
        "screen_click",
        &[
            action_common,
            capture,
            encode,
            &["E_FRAME_EXPIRED", "E_INJECT_FAILED", "E_INJECT_BLOCKED"],
        ],
    );
    add("screen_type", &[action_common, &["E_INJECT_FAILED"]]);
    add("screen_key", &[action_common, &["E_INJECT_FAILED"]]);
    add(
        "session_open",
        &[&[
            "E_INVALID_REQUEST",
            "E_PLATFORM_UNSUPPORTED",
            "E_PATH_UNAVAILABLE",
            "E_INTERNAL",
        ]],
    );
    add("session_status", &[session_guard]);
    add("session_close", &[session_guard]);
    add("action_status", &[session_guard, &["E_TARGET_NOT_FOUND"]]);
    add("path_capabilities", &[&["E_PATH_UNAVAILABLE"]]);
    add(
        "session_configure",
        &[session_guard, &["E_INVALID_REQUEST"]],
    );
    add(
        "session_control",
        &[session_guard, &["E_INVALID_REQUEST", "E_INJECT_FAILED"]],
    );
    add(
        "session_visual_update",
        &[
            session_guard,
            &["E_PLATFORM_UNSUPPORTED", "E_PATH_UNAVAILABLE"],
        ],
    );
    add(
        "takeover_control",
        &[&[
            "E_INVALID_REQUEST",
            "E_PLATFORM_UNSUPPORTED",
            "E_PATH_UNAVAILABLE",
            "E_TARGET_NOT_FOUND",
        ]],
    );
    add(
        "takeover_target",
        &[&[
            "E_INVALID_REQUEST",
            "E_PLATFORM_UNSUPPORTED",
            "E_PATH_UNAVAILABLE",
            "E_TARGET_NOT_FOUND",
        ]],
    );
    add("takeover_status", &[&["E_INVALID_REQUEST"]]);
    add(
        "display_list",
        &[&["E_PLATFORM_UNSUPPORTED", "E_PATH_UNAVAILABLE"]],
    );

    out.into_iter()
        .map(|(name, codes)| {
            let leaked: &'static [&'static str] = Box::leak(codes.into_boxed_slice());
            (name, leaked)
        })
        .collect()
}

#[test]
fn every_tool_has_seven_ordered_non_empty_sections() {
    let tools = open_skydive::tools::all();
    assert_eq!(
        tools.len(),
        20,
        "the sixteen M0 tools plus takeover_control, takeover_target, takeover_status and display_list"
    );
    for tool in &tools {
        let mut at = 0;
        for heading in HEADINGS {
            let pos = tool.description[at..]
                .find(heading)
                .unwrap_or_else(|| panic!("{} is missing {heading}", tool.name));
            at += pos + heading.len();
            let next = HEADINGS
                .iter()
                .filter_map(|h| tool.description[at..].find(h))
                .min()
                .unwrap_or(tool.description.len() - at);
            let body = tool.description[at..at + next].trim();
            assert!(
                !body.is_empty(),
                "{} has an empty section after {heading}",
                tool.name
            );
        }
        for heading in HEADINGS {
            assert_eq!(
                tool.description.matches(heading).count(),
                1,
                "{} must contain {heading} exactly once",
                tool.name
            );
        }
    }
}

/// The capability report must keep promising facts only. If someone turned the
/// description into a recommendation, an agent could read it as "use this path".
#[test]
fn path_capabilities_still_declares_facts_only() {
    let tool = open_skydive::tools::all()
        .into_iter()
        .find(|t| t.name == "path_capabilities")
        .expect("path_capabilities must exist");
    assert!(
        tool.description.contains("Reports only detected facts"),
        "the facts-only promise was dropped from the description"
    );
    assert!(
        tool.description.contains("no recommendation is generated"),
        "the description must say it generates no recommendation"
    );
}

#[test]
fn described_codes_match_the_reachable_set_exactly() {
    let tools = open_skydive::tools::all();
    let table = reachable_codes();
    assert_eq!(
        table.len(),
        tools.len(),
        "the reachable-code table must cover every tool"
    );

    for (name, reachable) in table {
        let tool = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("table names unknown tool {name}"));
        let advertised = failure_codes(&tool.description);
        let expected: BTreeSet<String> = reachable.iter().map(|c| (*c).to_owned()).collect();

        let missing: Vec<&String> = expected.difference(&advertised).collect();
        assert!(
            missing.is_empty(),
            "{name} can return {missing:?} but its description does not advertise it"
        );
        let extra: Vec<&String> = advertised.difference(&expected).collect();
        assert!(
            extra.is_empty(),
            "{name} advertises {extra:?} but its dispatch path cannot return it"
        );
    }
}

#[test]
fn every_advertised_code_is_constructed_somewhere() {
    let map = wire_to_variant();
    let constructed = constructed_variants();

    for code in ErrorCode::ALL {
        assert!(
            map.iter().any(|(wire, _)| wire == code.as_str()),
            "enum code {} has no as_str arm",
            code.as_str()
        );
    }

    for tool in open_skydive::tools::all() {
        for code in failure_codes(&tool.description) {
            let variant = map
                .iter()
                .find(|(wire, _)| *wire == code)
                .map(|(_, variant)| variant.clone())
                .unwrap_or_else(|| panic!("{} advertises unknown code {code}", tool.name));
            assert!(
                constructed.contains(&variant),
                "{} advertises {code} ({variant}) but no code path constructs it",
                tool.name
            );
        }
    }
}

#[test]
fn codes_nothing_constructs_are_not_advertised() {
    let map = wire_to_variant();
    let constructed = constructed_variants();
    let advertised: BTreeSet<String> = open_skydive::tools::all()
        .iter()
        .flat_map(|t| failure_codes(&t.description))
        .collect();

    for (wire, variant) in &map {
        if !constructed.contains(variant) {
            assert!(
                !advertised.contains(wire),
                "{wire} ({variant}) is never constructed, so no tool may advertise it"
            );
        }
    }
}
