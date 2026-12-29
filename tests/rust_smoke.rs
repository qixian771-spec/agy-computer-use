use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};

fn binary_path() -> &'static str {
    env!("CARGO_BIN_EXE_agy-computer-use")
}

#[test]
fn cli_version_reports_5_0_0() {
    let out = Command::new(binary_path())
        .arg("--version")
        .output()
        .expect("spawn agy-computer-use --version");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.trim() == "agy-computer-use 5.0.0",
        "unexpected --version output: {stdout:?}"
    );
}

#[test]
fn public_crate_api_ril_and_installer_pure_rust() {
    let actions = agy_computer_use::ril::parse_ril_script(
        "open \"https://example.com\"; click @e3; fill \"搜索\" \"Rust\" clear enter; wait_for \"结果\" 1500",
    );
    assert_eq!(actions.len(), 4);

    let entry = agy_computer_use::installer::build_mcp_server_entry(std::path::Path::new(
        "/tmp/agy-computer-use",
    ));
    assert_eq!(entry["command"], "/tmp/agy-computer-use");
    assert_eq!(entry["args"], json!(["serve"]));
    assert!(!entry.to_string().to_ascii_lowercase().contains("python"));
}

#[test]
fn end_to_end_mcp_stdio_and_10_way_concurrent_burst() {
    let mut child = Command::new(binary_path())
        .arg("serve")
        .env("AGY_DISABLE_HUD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn agy-computer-use serve");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let send = |stdin: &mut std::process::ChildStdin, val: &Value| {
        let line = serde_json::to_string(val).unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    };

    let recv = |reader: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read_line");
        assert!(n > 0, "unexpected EOF from MCP server");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC response")
    };

    // 1. initialize (verify v5.0.0 & 2026-07-28 negotiation)
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2026-07-28",
                "capabilities": {},
                "clientInfo": {"name": "rust-smoke", "version": "1.0"}
            }
        }),
    );
    let init = recv(&mut reader);
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(init["result"]["serverInfo"]["name"], "agy-computer-use");
    assert_eq!(init["result"]["serverInfo"]["version"], "5.0.0");

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
    );

    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28"});

    // 2. tools/list (verify exact 22 tools + stateless 2026-07-28 decoration)
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {"_meta": meta}
        }),
    );
    let list_resp = recv(&mut reader);
    let tools = list_resp["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 22, "expected exact 22 MCP tools");
    assert_eq!(list_resp["result"]["resultType"], "complete");
    assert_eq!(
        list_resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
        "5.0.0"
    );

    // 3. computer_screen_info
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "computer_screen_info", "arguments": {}, "_meta": meta}
        }),
    );
    let si = recv(&mut reader);
    assert_eq!(si["result"]["isError"], false);
    assert_eq!(si["result"]["resultType"], "complete");
    let si_json: Value =
        serde_json::from_str(si["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let sc_access = si_json["permissions"]["sc_access"]
        .as_bool()
        .unwrap_or(false);

    // 4. computer_list_windows
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "computer_list_windows", "arguments": {}, "_meta": meta}
        }),
    );
    let lw = recv(&mut reader);
    assert_eq!(lw["result"]["isError"], false);
    let lw_json: Value =
        serde_json::from_str(lw["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let first_wid = lw_json["windows"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|w| w["window_id"].as_str())
        .map(str::to_string);

    // 5. computer_screenshot (opt-in via AGY_LIVE_SCREEN_TEST=1 so unsigned debug test binaries
    // never trigger macOS 15+/27 ScreenCaptureKit consent popups during routine `cargo test`)
    if sc_access && std::env::var("AGY_LIVE_SCREEN_TEST").as_deref() == Ok("1") {
        let mut sc_args = json!({"draw_grid": true});
        if let Some(ref wid) = first_wid {
            sc_args["window_id"] = json!(wid);
        }
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "computer_screenshot", "arguments": sc_args, "_meta": meta}
            }),
        );
        let sc = recv(&mut reader);
        assert_eq!(sc["result"]["isError"], false);
        let img_b64 = sc["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["type"] == "image")
            .and_then(|b| b["data"].as_str())
            .expect("image block in screenshot result");
        let jpg = base64::engine::general_purpose::STANDARD
            .decode(img_b64)
            .expect("valid base64");
        assert!(jpg.len() > 1024, "JPEG unexpectedly small: {}", jpg.len());
        assert_eq!(&jpg[..2], &[0xFF, 0xD8], "missing JPEG SOI marker");
        assert_eq!(
            &jpg[jpg.len() - 2..],
            &[0xFF, 0xD9],
            "missing JPEG EOI marker"
        );
    }

    // 6. Fire 10 concurrent tools/call JSON-RPC requests in one burst!
    let t_burst = Instant::now();
    for id in 100..110 {
        let tool_name = if id % 2 == 0 {
            "computer_list_windows"
        } else {
            "computer_screen_info"
        };
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": tool_name, "arguments": {}, "_meta": meta}
            }),
        );
    }

    let mut received = std::collections::HashSet::new();
    for _ in 0..10 {
        let resp = recv(&mut reader);
        let id = resp["id"].as_i64().expect("numeric id");
        assert!(resp.get("error").is_none(), "unexpected RPC error: {resp}");
        assert_eq!(resp["result"]["isError"], false, "tool error: {resp}");
        assert_eq!(resp["result"]["resultType"], "complete");
        received.insert(id);
    }
    assert_eq!(received.len(), 10);
    assert!(
        t_burst.elapsed() < Duration::from_secs(10),
        "10-way burst took too long: {:?}",
        t_burst.elapsed()
    );

    drop(stdin);
    let status = child.wait().expect("wait child");
    assert!(status.success());
}
