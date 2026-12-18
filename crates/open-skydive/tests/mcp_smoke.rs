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
        19,
        "the sixteen M0 tools plus takeover_control, takeover_target and display_list"
    );
    println!("tools/list=19; seven-part contract covered by unit assertion");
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
    let action = rpc(
        &mut input,
        &mut output,
        7,
        "tools/call",
        json!({"name":"screen_type","arguments":{"sid":sid,"text":"local smoke text not logged","idempotencyKey":"dry-run-smoke"}}),
    );
    println!(
        "dry-run screen_type refused={}",
        action["result"]["structuredContent"]["error"]["code"]
    );
    assert!(
        action["result"]["isError"].as_bool().unwrap_or(false),
        "dry-run must refuse input"
    );
    let close = rpc(
        &mut input,
        &mut output,
        8,
        "tools/call",
        json!({"name":"session_close","arguments":{"sid":sid}}),
    );
    println!(
        "session_close={}",
        close["result"]["structuredContent"]["closed"]
    );
}
