//! Explicit Windows smoke probe. No image payload or UI text is logged.
#![cfg(windows)]
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
struct Managed(Child);
impl Drop for Managed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn rpc(
    input: &mut impl Write,
    out: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let req = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    serde_json::to_writer(&mut *input, &req).unwrap();
    input
        .write_all(
            b"
",
        )
        .unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(
        out.read_line(&mut line).unwrap(),
        0,
        "shim exited without response"
    );
    serde_json::from_str(&line).unwrap()
}
#[test]
#[ignore = "starts local native daemon; run explicitly for machine acceptance"]
fn stdio_daemon_smoke_metadata_only() {
    let exe = env!("CARGO_BIN_EXE_open-skydive");
    let mut daemon = Managed(
        Command::new(exe)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        daemon.0.try_wait().unwrap().is_none(),
        "daemon exited during startup; possible existing pipe owner"
    );
    let mut shim = Managed(
        Command::new(exe)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = shim.0.stdin.take().unwrap();
    let mut output = BufReader::new(shim.0.stdout.take().unwrap());
    let init = rpc(
        &mut input,
        &mut output,
        1,
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"local-smoke","version":"1"}}),
    );
    assert!(init.get("result").is_some(), "initialize did not succeed");
    println!("initialize=ok");
    let list = rpc(&mut input, &mut output, 2, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tool list");
    assert_eq!(
        tools.len(),
        20,
        "the sixteen M0 tools plus the takeover tools and display_list"
    );
    println!("tools/list=20; seven-part contract covered by unit assertion");
    let open = rpc(
        &mut input,
        &mut output,
        3,
        "tools/call",
        json!({"name":"session_open","arguments":{}}),
    );
    let data = &open["result"]["structuredContent"];
    if let Some(err) = data.get("error") {
        panic!("session open failed: {}", err["code"])
    }
    let sid = data["sid"].as_str().expect("session id").to_owned();
    println!(
        "session_open: state={} driveEnabled={} nativeError={}",
        data["state"], data["driveEnabled"], data["nativeError"]
    );
    let caps = rpc(
        &mut input,
        &mut output,
        4,
        "tools/call",
        json!({"name":"path_capabilities","arguments":{}}),
    );
    println!(
        "path_capabilities metadata={}",
        caps["result"]["structuredContent"]
    );
    let frame = rpc(
        &mut input,
        &mut output,
        5,
        "tools/call",
        json!({"name":"screen_grab","arguments":{"sid":sid,"maxWidth":640,"format":"png"}}),
    );
    let f = &frame["result"]["structuredContent"];
    if f.get("error").is_some() {
        println!("screen_grab error={}", f["error"]);
    } else {
        println!(
            "screen_grab: seq={} width={} height={} bytes={} dpiScale={} (pixels held only in memory)",
            f["seq"], f["width"], f["height"], f["bytes"], f["dpi_scale"]
        );
    }
    let snap = rpc(
        &mut input,
        &mut output,
        6,
        "tools/call",
        json!({"name":"a11y_snapshot","arguments":{"sid":sid,"maxNodes":20}}),
    );
    let a = &snap["result"]["structuredContent"];
    if a.get("error").is_some() {
        println!("a11y_snapshot error={}", a["error"]);
    } else {
        println!(
            "a11y_snapshot: epoch={} nodes={} (no UI text logged)",
            a["epoch"],
            a["nodes"].as_array().map_or(0, |n| n.len())
        );
    }
    let takeover = rpc(
        &mut input,
        &mut output,
        9,
        "tools/call",
        json!({"name":"takeover_control","arguments":{"action":"start"}}),
    );
    let takeover_data = &takeover["result"]["structuredContent"];
    assert_eq!(takeover_data["takeover"], "active");
    println!("takeover_start_without_sid=active");
    // A shim is a stateless client. Restart it while the daemon-owned takeover is
    // active, then prove the new process can still observe that same takeover.
    drop(input);
    let _ = shim.0.wait();
    let mut shim_after_restart = Managed(
        Command::new(exe)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = shim_after_restart.0.stdin.take().unwrap();
    let mut output = BufReader::new(shim_after_restart.0.stdout.take().unwrap());
    let init_after_restart = rpc(
        &mut input,
        &mut output,
        20,
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"local-restarted-shim","version":"1"}}),
    );
    assert!(init_after_restart.get("result").is_some());
    let status_after_restart = rpc(
        &mut input,
        &mut output,
        21,
        "tools/call",
        json!({"name":"takeover_status","arguments":{}}),
    );
    assert_eq!(
        status_after_restart["result"]["structuredContent"]["takeover"],
        "active"
    );
    println!("shim_restart_during_takeover=active");
    let close = rpc(
        &mut input,
        &mut output,
        10,
        "tools/call",
        json!({"name":"session_close","arguments":{"sid":sid}}),
    );
    assert_eq!(close["result"]["structuredContent"]["closed"], true);
    let status = rpc(
        &mut input,
        &mut output,
        11,
        "tools/call",
        json!({"name":"takeover_status","arguments":{}}),
    );
    assert_eq!(status["result"]["structuredContent"]["takeover"], "active");
    println!("session_close_then_status_without_sid=active");
    std::thread::sleep(Duration::from_secs(2));
    let open_again = rpc(
        &mut input,
        &mut output,
        12,
        "tools/call",
        json!({"name":"session_open","arguments":{}}),
    );
    let next = &open_again["result"]["structuredContent"];
    assert!(next["error"].is_null(), "the next session must open");
    assert_eq!(next["state"], "ACTIVE");
    assert_eq!(next["visual"]["visible"], true);
    println!("session_reopen_after_idle: active; HUD visible");
    let sid2 = next["sid"].as_str().expect("new session id").to_owned();
    let close_again = rpc(
        &mut input,
        &mut output,
        13,
        "tools/call",
        json!({"name":"session_close","arguments":{"sid":sid2}}),
    );
    assert_eq!(close_again["result"]["structuredContent"]["closed"], true);
    let end = rpc(
        &mut input,
        &mut output,
        14,
        "tools/call",
        json!({"name":"takeover_control","arguments":{"action":"end"}}),
    );
    assert_eq!(end["result"]["structuredContent"]["takeover"], "ended");
    println!("takeover_end_without_session=ended");
}
