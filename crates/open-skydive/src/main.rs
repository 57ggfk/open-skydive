use serde_json::Value;
use std::io::{self, BufRead, Write};
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "daemon") {
        if let Err(e) = open_skydive::daemon::run() {
            eprintln!("daemon failed: {e}");
            std::process::exit(1)
        }
        return;
    }
    if let Err(e) = stdio_server() {
        eprintln!("stdio server failed: {e}");
        std::process::exit(1)
    }
}
fn stdio_server() -> io::Result<()> {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let response = serde_json::to_value(open_skydive::mcp::failure(
                    Value::Null,
                    open_skydive::types::SkydiveError::new(
                        open_skydive::types::ErrorCode::InvalidRequest,
                        e.to_string(),
                    ),
                ))
                .unwrap_or(Value::Null);
                serde_json::to_writer(&mut out, &response)?;
                out.write_all(b"\n")?;
                out.flush()?;
                continue;
            }
        };
        match open_skydive::transport::forward(&request) {
            Ok(Some(response)) => {
                serde_json::to_writer(&mut out, &response)?;
                out.write_all(b"\n")?;
                out.flush()?
            }
            Ok(None) => {}
            Err(e) => {
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                if id.is_null() {
                    continue;
                }
                let response = serde_json::to_value(open_skydive::mcp::failure(
                    id,
                    open_skydive::types::SkydiveError::new(
                        open_skydive::types::ErrorCode::PathUnavailable,
                        format!("daemon is unavailable: {e}"),
                    ),
                ))
                .unwrap_or(Value::Null);
                serde_json::to_writer(&mut out, &response)?;
                out.write_all(b"\n")?;
                out.flush()?
            }
        }
    }
    Ok(())
}
