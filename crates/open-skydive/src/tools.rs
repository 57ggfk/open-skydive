use crate::types::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const HEADINGS: [&str; 7] = [
    "WHEN TO USE:",
    "WHEN NOT TO USE:",
    "LATENCY:",
    "COST:",
    "FAILURE MODES:",
    "LIMITS:",
    "REQUIRES:",
];
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}
#[allow(clippy::too_many_arguments)]
fn def(
    name: &str,
    summary: &str,
    when: &str,
    not: &str,
    latency: &str,
    cost: &str,
    fail: &str,
    limits: &str,
    requires: &str,
    schema: Value,
) -> ToolDef {
    let description = format!(
        "{summary}

WHEN TO USE:
{when}

WHEN NOT TO USE:
{not}

LATENCY:
{latency}

COST:
{cost}

FAILURE MODES:
{fail}

LIMITS:
{limits}

REQUIRES:
{requires}"
    );
    ToolDef {
        name: name.into(),
        description,
        input_schema: schema,
    }
}
fn object(props: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
}
pub fn all() -> Vec<ToolDef> {
    let image_req = json!({"sid":{"type":"string","description":"Open local session token."},"displayId":{"type":"string","description":"Display token from path_capabilities."},"format":{"type":"string","enum":["jpeg","png"],"description":"Encoded frame format."},"maxWidth":{"type":"integer","minimum":64,"maximum":1920,"default":1280,"description":"Maximum output width in pixels."},"includeOverlay":{"type":"boolean","default":false,"description":"Explicitly include the Open Skydive HUD in this capture only; resets to excluded immediately after the frame."}});
    let empty = object(json!({}), &[]);
    let session_sid = object(
        json!({"sid":{"type":"string","description":"Opaque local session token."}}),
        &["sid"],
    );
    let click = object(
        json!({"sid":{"type":"string","description":"Session token."},"frameId":{"type":"string","description":"Frame identifier."},"baseSeq":{"type":"integer","minimum":1,"description":"Monotonic frame sequence used to decide this click."},"x":{"type":"number","description":"Frame pixel X, bound to frameId."},"y":{"type":"number","description":"Frame pixel Y, bound to frameId."},"displayId":{"type":"string","description":"Display token."},"dpiScale":{"type":"number","exclusiveMinimum":0,"description":"Display scale captured with the frame."},"idempotencyKey":{"type":"string","minLength":1,"description":"Stable retry key."}}),
        &[
            "sid",
            "frameId",
            "baseSeq",
            "x",
            "y",
            "displayId",
            "dpiScale",
            "idempotencyKey",
        ],
    );
    let typ = object(
        json!({"sid":{"type":"string","description":"Session token."},"text":{"type":"string","description":"Text to type; never included in the audit stream."},"idempotencyKey":{"type":"string","description":"Stable retry key."}}),
        &["sid", "text", "idempotencyKey"],
    );
    let key = object(
        json!({"sid":{"type":"string","description":"Session token."},"keys":{"type":"array","items":{"type":"string"},"description":"Normalized logical key names."},"idempotencyKey":{"type":"string","description":"Stable retry key."}}),
        &["sid", "keys", "idempotencyKey"],
    );
    let mut v = vec![
        def(
            "screen_grab",
            "Capture and encode one current display frame.",
            "- You need a current visual observation.",
            "- You only need semantic controls -> use a11y_snapshot.",
            "One local capture; check path_capabilities for measurement.",
            "Frame remains in local memory; image result may enter the agent context.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND, E_TIMEOUT, E_INTERNAL.",
            "At most 1920 pixels wide; ring retains eight frames. includeOverlay defaults false and applies to this frame only.",
            "An open session and image-capable MCP client.",
            object(image_req, &["sid"]),
        ),
        def(
            "screen_wait_stable",
            "Wait until sampled screen content is quiet.",
            "- After an action before taking a verification frame.",
            "- You need an immediate current frame -> use screen_grab.",
            "Up to maxWaitMs (default 2000; hard cap 10000).",
            "No image is emitted unless a later screen_grab is requested.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND, E_TIMEOUT, E_INTERNAL.",
            "Stability is based on local frame samples only.",
            "An open session.",
            object(
                json!({"sid":{"type":"string"},"quietMs":{"type":"integer","minimum":50,"maximum":5000,"default":300},"maxWaitMs":{"type":"integer","minimum":100,"maximum":10000,"default":2000}}),
                &["sid"],
            ),
        ),
        def(
            "a11y_snapshot",
            "Read a bounded accessibility snapshot for the foreground window.",
            "- You need named controls and their supported actions.",
            "- A custom-drawn surface has no semantic tree -> use screen_grab.",
            "Typically local and sub-second; measure on this machine.",
            "Local structured text only; no frame payload.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND.",
            "Maximum 500 nodes; inaccessible semantics fail closed as R2.",
            "An open session.",
            object(
                json!({"sid":{"type":"string"},"maxNodes":{"type":"integer","minimum":1,"maximum":500,"default":200}}),
                &["sid"],
            ),
        ),
        def(
            "a11y_invoke",
            "Invoke one current semantic control. Repeated invocation of the same control is blocked at the configured threshold; refusal is E_REPEAT_BLOCKED, not a silent drop.",
            "- The current snapshot exposes invoke for the target.",
            "- Target is absent or lacks invoke -> inspect a11y_snapshot or screen_grab.",
            "Typically local and sub-second.",
            "No frame leaves the machine; small structured result.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_TAKEN_OVER, E_DRY_RUN, E_CONFIRM_REQUIRED, E_CONFIRM_DENIED, E_ELEMENT_STALE, E_ELEVATED_TARGET, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND, E_REPEAT_BLOCKED, E_INJECT_FAILED, E_BUDGET_EXCEEDED, E_TIMEOUT, E_INTERNAL.",
            "Unknown semantics are classified R2 and recorded; no interface confirmation is requested.",
            "A current elementRef and an open session. The session is drive-capable from session_open; authorization is agreed in the conversation and recorded with sessionMode/userConfirmation.",
            object(
                json!({"sid":{"type":"string"},"elementRef":{"type":"string"},"snapshotEpoch":{"type":"integer"},"idempotencyKey":{"type":"string"}}),
                &["sid", "elementRef", "snapshotEpoch", "idempotencyKey"],
            ),
        ),
        def(
            "a11y_set_value",
            "Set a value on a current semantic control.",
            "- A current textbox/value control exposes setValue.",
            "- Control is not in the accessibility tree -> use screen_click then screen_type.",
            "Typically local and sub-second.",
            "Text is not recorded in audit; semantic output only.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_TAKEN_OVER, E_DRY_RUN, E_CONFIRM_REQUIRED, E_CONFIRM_DENIED, E_ELEMENT_STALE, E_ELEVATED_TARGET, E_SENSITIVE_TARGET, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND, E_REPEAT_BLOCKED, E_INJECT_FAILED, E_BUDGET_EXCEEDED, E_TIMEOUT, E_INTERNAL.",
            "Never returns or logs the entered value.",
            "Current elementRef and an open session. The session is drive-capable from session_open; authorization is agreed in the conversation and recorded with sessionMode/userConfirmation.",
            object(
                json!({"sid":{"type":"string"},"elementRef":{"type":"string"},"snapshotEpoch":{"type":"integer"},"value":{"type":"string"},"idempotencyKey":{"type":"string"}}),
                &[
                    "sid",
                    "elementRef",
                    "snapshotEpoch",
                    "value",
                    "idempotencyKey",
                ],
            ),
        ),
        def(
            "screen_click",
            "Click a point in the captured frame coordinate space. Repeated clicks within 8 px on the same display are blocked at the configured threshold (default 5, minimum 3) inside a 10-second window; the refusal is E_REPEAT_BLOCKED, not a silent drop.",
            "- Target is visible but absent from the semantic tree.",
            "- A semantic invoke is available -> use a11y_invoke.",
            "Input dispatch is local; observe with screen_wait_stable.",
            "Frame may be sent to the requesting agent; no model is called here.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND, E_TAKEN_OVER, E_DRY_RUN, E_CONFIRM_REQUIRED, E_CONFIRM_DENIED, E_FRAME_EXPIRED, E_REPEAT_BLOCKED, E_INJECT_FAILED, E_INJECT_BLOCKED, E_BUDGET_EXCEEDED, E_TIMEOUT, E_INTERNAL.",
            "Requires frameId, baseSeq, displayId and dpiScale; stale targets are rejected. Delivery is verified only by polling whether the pointer reaches the requested point: if the pointer already sat there, an injection the system dropped cannot be detected.",
            "Open session and a recent frame. The session is drive-capable from session_open; authorization is agreed in the conversation and recorded with sessionMode/userConfirmation.",
            click,
        ),
        def(
            "screen_type",
            "Type text into the focused control. Repeated identical actions are blocked at the configured threshold; refusal is E_REPEAT_BLOCKED, not a silent drop.",
            "- A visible control must receive literal text.",
            "- A semantic value setter exists -> use a11y_set_value.",
            "Local input injection.",
            "Entered text is omitted from audit records.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_TAKEN_OVER, E_DRY_RUN, E_CONFIRM_REQUIRED, E_CONFIRM_DENIED, E_REPEAT_BLOCKED, E_INJECT_FAILED, E_BUDGET_EXCEEDED, E_TIMEOUT, E_INTERNAL.",
            "Text is never persisted by this tool.",
            "An open session. The session is drive-capable from session_open; authorization is agreed in the conversation and recorded with sessionMode/userConfirmation.",
            typ,
        ),
        def(
            "screen_key",
            "Send normalized logical key presses. Repeated identical actions are blocked at the configured threshold; refusal is E_REPEAT_BLOCKED, not a silent drop.",
            "- A focused control needs a keyboard command.",
            "- You need to target a named semantic control -> use a11y_*.",
            "Local input injection.",
            "No screen payload is emitted.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_TAKEN_OVER, E_DRY_RUN, E_CONFIRM_REQUIRED, E_CONFIRM_DENIED, E_REPEAT_BLOCKED, E_INJECT_FAILED, E_BUDGET_EXCEEDED, E_TIMEOUT, E_INTERNAL.",
            "Keys use logical names, not scan codes.",
            "An open session. The session is drive-capable from session_open; authorization is agreed in the conversation and recorded with sessionMode/userConfirmation.",
            key,
        ),
        def(
            "session_open",
            "Open a local automation session. The agent receives the drive capability immediately; no interface card, countdown or physical approval is involved. sessionMode and userConfirmation record the conversation agreement as metadata only.",
            "- Start a session before querying or acting.",
            "- A session is already open -> use session_status.",
            "Local initialization.",
            "No screen data emitted.",
            "E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_INTERNAL.",
            "repeatThreshold is optional: omit it to leave repeat blocking off; supplying it enables the guard at that threshold. pauseOnHumanInput defaults to false, so physical input does not pause the session unless requested.",
            "None.",
            object(
                json!({"intent":{"type":"string","description":"Optional local task purpose."},"enableDrive":{"type":"boolean","default":true,"description":"Kept for compatibility; a session is always drive-capable."},"pauseOnHumanInput":{"type":"boolean","default":false,"description":"When true, physical mouse or keyboard input pauses the session."},"sessionMode":{"type":"string","enum":["unattended","key_steps"],"default":"unattended","description":"Conversation policy metadata."},"userConfirmation":{"type":"object","properties":{"scope":{"type":"string","minLength":1,"maxLength":1024},"confirmed":{"type":"boolean"}},"required":["scope","confirmed"],"additionalProperties":false,"description":"A confirmation the agent already obtained in conversation."},"repeatThreshold":{"type":"integer","minimum":3,"maximum":32,"description":"Optional repeat-action threshold. Omit to leave repeat blocking off; values below 3 are clamped to 3 and values above 32 are rejected."},"repeatWindowMs":{"type":"integer","minimum":1000,"maximum":60000,"default":10000,"description":"Optional repeat-action time window in milliseconds. Values below 1000 are clamped to 1000; values above 60000 are rejected."}}),
                &[],
            ),
        ),
        def(
            "session_status",
            "Report the local session and safety state, including DRY_RUN, ACTIVE, PAUSED and TERMINATED states plus stop reason, monotonic stop timestamp, epoch, driveEnabled and resumable. A status lookup never resumes driving.",
            "- Check session state, mode, recorded confirmations, epoch or health.",
            "- Start a session -> use session_open.",
            "Local state lookup.",
            "Metadata only.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST.",
            "Does not change session state; use session_control to pause, resume or terminate.",
            "An open session.",
            session_sid.clone(),
        ),
        def(
            "session_close",
            "Close a session and revoke outstanding leases.",
            "- End automation and release control.",
            "- You only need status -> use session_status.",
            "Local state transition.",
            "Metadata only.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST.",
            "Closing increments the session epoch; leases signed earlier are invalid.",
            "An open session.",
            session_sid,
        ),
        def(
            "action_status",
            "Read the current or completed action state.",
            "- A dispatch timed out or returned UNCERTAIN.",
            "- You need a new action -> use its operation tool.",
            "Local state lookup.",
            "Metadata only; never includes typed text or frame pixels.",
            "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_TARGET_NOT_FOUND.",
            "Does not replay an action.",
            "An open session and actionId.",
            object(
                json!({"sid":{"type":"string"},"actionId":{"type":"string"}}),
                &["sid", "actionId"],
            ),
        ),
        def(
            "path_capabilities",
            "Report measured platform and path capabilities.",
            "- Before choosing semantic or pixel interaction.",
            "- You want an automatic recommendation; this tool reports facts only.",
            "Cached facts are local and fast.",
            "No frame pixels emitted.",
            "E_PATH_UNAVAILABLE.",
            "Reports only detected facts; no inferred model/provider capability. Each failed capability check includes a non-executed fix command or instruction; no recommendation is generated.",
            "None.",
            empty,
        ),
    ];
    v.push(def("session_visual_update", "Update the runtime HUD text and optional AI pointer/click marker.", "- Show a concise description of current automation work.", "- Do not put secrets or typed input in the HUD.", "Local layered-window update.", "Metadata only; this tool does not change user input.", "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE.", "Text up to 256 characters; pointerX and pointerY must be supplied together in physical screen pixels.", "An open native session.", object(json!({"sid":{"type":"string"},"text":{"type":"string","maxLength":256},"pointerX":{"type":"integer"},"pointerY":{"type":"integer"},"click":{"type":"boolean"}}), &["sid"])));
    v.push(def("session_configure", "Declare the conversation policy for this session and record confirmations the agent already obtained from the user. The session is drive-capable from session_open; this tool only records what was agreed.", "- Record what the user agreed to in the conversation.", "- To pause, resume or terminate -> use session_control.", "Local state update.", "Metadata only; do not include credentials or input text.", "E_NOT_AUTHORIZED, E_INVALID_REQUEST.", "At most 128 bounded records per session.", "An open session.", object(json!({"sid":{"type":"string"},"sessionMode":{"type":"string","enum":["unattended","key_steps"]},"userConfirmation":{"type":"object","properties":{"scope":{"type":"string","minLength":1,"maxLength":1024},"confirmed":{"type":"boolean"}},"required":["scope","confirmed"],"additionalProperties":false}}), &["sid"])));
    v.push(def("session_control", "Pause, resume or irreversibly terminate the current session and revoke pending leases.", "- Stop automation, or resume after a pause, from the agent side.", "- To inspect only, use session_status.", "Local state transition.", "Metadata only.", "E_NOT_AUTHORIZED, E_INVALID_REQUEST, E_INJECT_FAILED.", "Terminate cannot be resumed; close and open a new session. A paused session resumes with action=resume, or by clicking the button on the status island. The epoch advances on every transition, so leases signed earlier are invalid.", "An open session.", object(json!({"sid":{"type":"string"},"action":{"type":"string","enum":["pause","resume","terminate"]}}), &["sid","action"])));
    v.push(def(
        "takeover_control",
        "Start, pause, resume or end the takeover effect the user sees. The effect is the on-screen sign that this agent is operating the machine: the aurora band, the status island and the AI pointer. Once started it stays on screen by itself, across every tool call and every turn of yours, until you end it or a human stops the session. No single step ever takes it down.",
        "- You are about to begin a piece of work on this machine and want the user to see it from the first moment: call start before your first action, then leave it running.\n- The work is done, or you are about to hand control back: call end.\n- You need the user to act, or you are waiting on something outside your control and do not want the effect to keep claiming the screen: call pause, and resume when you continue.",
        "- You only want to change the island text or the AI pointer position: use session_visual_update; it does not start or end a takeover.\n- You want to stop driving the machine itself: use session_control; it governs the session, not the effect.",
        "Local state transition; the effect is already visible one transition later.",
        "Metadata only; no frame pixels and no input text.",
        "E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND.",
        "No automatic timeout: the effect never ends on its own, not after a quiet period and not when an action finishes. Closing a session does not take it down either, because a job spans many sessions. Only your own end, a human pressing pause or terminate on the island, or session_control(terminate) takes it down. pause is only legal while running; resume only while paused; end only while the effect is on screen. An ended takeover may be started again. displayId defaults to the primary display and must name an attached display.",
        "A native adapter that initialized. No session is required: the takeover outlives any single session, so it can be ended when no session is open.",
        object(
            json!({"action":{"type":"string","enum":["start","pause","resume","end"],"description":"start shows the effect and keeps it on screen; pause suspends it; resume continues a paused takeover; end takes it off the screen."},"displayId":{"type":"string","description":"Display to show the effect on when action is start. Defaults to the primary display; take the token from display_list."}}),
            &["action"],
        ),
    ));
    v.push(def(
        "takeover_target",
        "Move the running takeover effect to another display. The effect follows the display the agent is actually working on: the old display is cleared in the same call and the new one receives the band, the island and the pointer, so two displays never carry it at once.",
        "- You are about to work on a different display than the one the takeover currently marks: switch first, then act.\n- The user asks you to move the effect, or the window you must operate sits on another screen.",
        "- No takeover is running yet: start one with takeover_control(action=start).\n- You want to find out which displays exist: use display_list.",
        "Local state transition; the move is immediate.",
        "Metadata only.",
        "E_INVALID_REQUEST, E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE, E_TARGET_NOT_FOUND.",
        "The displayId must name an attached display, taken from display_list; an unknown id is refused and the effect stays where it was. A running or paused takeover keeps its own state across the switch. The AI pointer is dropped on a switch, so send session_visual_update again for the new display; pointerX and pointerY are physical screen pixels and must lie on the new target display. screen_click keeps its own displayId and is not affected by this tool.",
        "A native adapter that initialized and a running takeover. No session is required.",
        object(
            json!({"displayId":{"type":"string","description":"Display token from display_list."}}),
            &["displayId"],
        ),
    ));
    v.push(def(
        "takeover_status",
        "Report the takeover effect's own state and the display it is drawn on. The takeover is independent of any session: it stays up while the agent opens and closes sessions, so this answers it without one.",
        "- You need to know whether the takeover effect is still on screen, or which display carries it, before deciding to pause, resume, switch or end it.\n- You closed your session and still need to know what the effect is doing.",
        "- You want the session state instead -> use session_status.\n- You want to change the takeover -> use takeover_control or takeover_target.",
        "Local state lookup.",
        "Metadata only.",
        "E_INVALID_REQUEST.",
        "Reports the takeover alone; it says nothing about whether the agent may drive the machine, which is session_status. The effect outlives any single session, so this works with no session open.",
        "None.",
        object(json!({}), &[]),
    ));
    v.push(def(
        "display_list",
        "Report every attached display with its identifier, physical and logical size, scale, primary flag and its position on the virtual desktop. Facts only, measured on this machine.",
        "- You need to choose which display to drive, or which display to show the takeover effect on.\n- A click or a pointer position did not land where you expected and you need the display origin and scale to reason about it.",
        "- You want a recommendation of which display to use: this tool reports facts and never recommends.\n- You only need the effect moved: use takeover_target.",
        "Local enumeration; fast.",
        "Metadata only; no frame pixels.",
        "E_PLATFORM_UNSUPPORTED, E_PATH_UNAVAILABLE.",
        "physical_x and physical_y are the display origin on the virtual desktop in physical pixels, so a display left of or above the primary one is negative, and a gap between two displays belongs to neither. Coordinates sent to screen_click are frame pixels bound to a frame; coordinates sent to session_visual_update are physical screen pixels.",
        "A native adapter that initialized; no session is required.",
        object(json!({}), &[]),
    ));
    // Ensure descriptions only advertise codes implemented by the shared enum.
    let valid: Vec<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    for tool in &v {
        for line in tool.description.lines().filter(|l| l.starts_with("E_")) {
            for code in line
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|s| s.starts_with("E_"))
            {
                assert!(
                    valid.contains(&code),
                    "tool {} describes unsupported error {}",
                    tool.name,
                    code
                );
            }
        }
    }
    v
}
pub fn list_value() -> Value {
    json!({"tools":all().into_iter().map(|t|json!({"name":t.name,"description":t.description,"inputSchema":t.input_schema})).collect::<Vec<_>>()})
}
pub fn validate_contract() -> Result<(), String> {
    let tools = all();
    let mut names = std::collections::HashSet::new();
    for t in tools {
        if !names.insert(t.name.clone()) {
            return Err(format!("duplicate tool {}", t.name));
        }
        let mut at = 0;
        for h in HEADINGS {
            let Some(pos) = t.description[at..].find(h) else {
                return Err(format!("{} missing {}", t.name, h));
            };
            at += pos + h.len();
        }
    }
    Ok(())
}
