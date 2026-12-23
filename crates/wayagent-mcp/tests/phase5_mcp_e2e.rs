use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

struct McpSession {
    daemon: Child,
    mcp: Child,
    runtime_dir: PathBuf,
}

impl Drop for McpSession {
    fn drop(&mut self) {
        // SIGTERM first so wayagentd runs its isolated-session teardown (private
        // bus, AT-SPI, activated services); SIGKILL only as escalation. An instant
        // SIGKILL orphans the session bus: the SELinux domain transition on
        // dbus-daemon exec clears PR_SET_PDEATHSIG (see terminate_child_gracefully).
        wayagent_launcher::terminate_child_gracefully(&mut self.mcp, Duration::from_secs(5));
        wayagent_launcher::terminate_child_gracefully(&mut self.daemon, Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

fn send_rpc(
    stdin: &mut std::process::ChildStdin,
    stdout: &mut BufReader<std::process::ChildStdout>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    serde_json::from_str(&line).expect("parse jsonrpc response")
}

fn call_tool(
    stdin: &mut std::process::ChildStdin,
    stdout: &mut BufReader<std::process::ChildStdout>,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    send_rpc(
        stdin,
        stdout,
        id,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
}

fn parse_tool_text(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text content");
    serde_json::from_str(text).expect("tool JSON text")
}

#[tokio::test]
async fn phase5_full_mcp_stdio_e2e() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
    let wayagentd = workspace_root.join("target/debug/wayagentd");
    let fixture = workspace_root.join("tests/fixtures/gtk4-fixture/target/debug/gtk4-fixture");
    assert!(wayagentd.exists(), "wayagentd missing at {}", wayagentd.display());
    assert!(fixture.exists(), "gtk4-fixture missing at {}", fixture.display());

    let runtime_dir = PathBuf::from(format!("/tmp/wayagent-mcp-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&runtime_dir);
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let sock_path = runtime_dir.join("wayagent.sock");
    let out_file = PathBuf::from(format!("/tmp/wayagent-p5-out-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&out_file);

    let daemon = Command::new(&wayagentd)
        .args([
            "--runtime-dir",
            runtime_dir.to_str().unwrap(),
            "--wayland-display",
            "wayagent-0",
        ])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn wayagentd");

    let start = Instant::now();
    while !sock_path.exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mcp_bin = env!("CARGO_BIN_EXE_wayagent-mcp");
    let mut mcp = Command::new(mcp_bin)
        .args(["--transport", "stdio", "--socket", sock_path.to_str().unwrap()])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn wayagent-mcp");

    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap());
    let _guard = McpSession {
        daemon,
        mcp,
        runtime_dir,
    };

    // 1. initialize + tools/list (assert exactly 7 tools)
    let init = send_rpc(&mut stdin, &mut stdout, 1, "initialize", json!({}));
    assert_eq!(init["result"]["serverInfo"]["name"], "wayagent-mcp");

    let tools = send_rpc(&mut stdin, &mut stdout, 2, "tools/list", json!({}));
    let list = tools["result"]["tools"].as_array().expect("tools array");
    assert_eq!(list.len(), 7, "must expose exactly 7 MCP tools");

    // A malformed request must not poison the next call on the same stream.
    for tool in list {
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    let unknown = send_rpc(&mut stdin, &mut stdout, 1001, "missing", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);
    for (id, name, args) in [
        (1002, "missing", json!({})),
        (1003, "desktop_act", json!({"actions": []})),
        (1004, "desktop_launch", json!({"cmd": 123})),
        (1005, "desktop_wait", json!({"condition": {"condition": "bad"}})),
        (1006, "desktop_portal_respond", json!({"paths": []})),
    ] {
        let rejected = call_tool(&mut stdin, &mut stdout, id, name, args);
        assert_eq!(rejected["result"]["isError"], true, "{rejected}");
        assert_eq!(rejected["id"], id);
    }
    for id in 1010..1110 {
        let ping = send_rpc(&mut stdin, &mut stdout, id, "ping", json!({}));
        assert_eq!(ping["id"], id);
        assert_eq!(ping["result"], json!({}));
    }

    // 2. desktop_launch
    let launched = call_tool(
        &mut stdin,
        &mut stdout,
        3,
        "desktop_launch",
        json!({ "cmd": [fixture.to_string_lossy()] }),
    );
    assert_eq!(launched["result"]["isError"], false);
    let launched = parse_tool_text(&launched);
    assert!(launched["changes"].as_str().unwrap().contains("button \"Save\""), "{launched}");

    // 3. desktop_state until Save button appears in AT-SPI2 tree
    let (state_rev, window_id, save_ref) = {
        let start = Instant::now();
        loop {
            let st_raw = call_tool(
                &mut stdin,
                &mut stdout,
                4,
                "desktop_state",
                json!({ "include_bboxes": true }),
            );
            let st = parse_tool_text(&st_raw);
            if let Some(trees) = st["trees"].as_array() {
                if let Some(tree) = trees.first() {
                    let compact = tree["compact_text"].as_str().unwrap_or("");
                    if let Some(line) = compact.lines().find(|l| l.contains("button \"Save\"")) {
                        let ref_id = line
                            .trim()
                            .strip_prefix('[')
                            .and_then(|s| s.split(']').next())
                            .unwrap()
                            .to_string();
                        break (
                            st["state_rev"].as_u64().unwrap(),
                            st["windows"][0]["window_id"].as_str().unwrap().to_string(),
                            ref_id,
                        );
                    }
                }
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    };

    // 4. desktop_snapshot(mode: "grid") -> returns MCP image content with grid_applied = true
    let snap = call_tool(
        &mut stdin,
        &mut stdout,
        5,
        "desktop_snapshot",
        json!({ "window_id": window_id, "mode": "grid" }),
    );
    let snap_meta = parse_tool_text(&snap);
    assert_eq!(snap_meta["grid_applied"], true);
    assert_eq!(snap["result"]["content"][1]["type"], "image");
    assert_eq!(snap["result"]["content"][1]["mimeType"], "image/png");

    // 5. desktop_request_human -> simulated WS release
    let tk_raw = call_tool(
        &mut stdin,
        &mut stdout,
        6,
        "desktop_request_human",
        json!({ "window_id": window_id, "reason": "MCP E2E takeover", "timeout_s": 20 }),
    );
    let tk = parse_tool_text(&tk_raw);
    let url = tk["url"].as_str().expect("takeover url");
    let parsed = url::Url::parse(url).unwrap();
    let token = parsed
        .query_pairs()
        .find(|(k, _)| k == "token")
        .unwrap()
        .1
        .into_owned();
    let ws_url = format!(
        "ws://{}:{}/ws?token={token}",
        parsed.host_str().unwrap(),
        parsed.port().unwrap()
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let _tile = ws.next().await.unwrap().unwrap();
    ws.send(Message::Text(r#"{"type":"release"}"#.into()))
        .await
        .unwrap();
    // Wait until server closes WS after processing release
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Fetch refreshed rev + save_ref post-takeover
    let st_post = parse_tool_text(&call_tool(
        &mut stdin,
        &mut stdout,
        7,
        "desktop_state",
        json!({ "include_bboxes": true }),
    ));
    let new_rev = st_post["state_rev"].as_u64().unwrap();
    assert!(new_rev > state_rev);

    // 6. desktop_act (ClickRef Save) -> desktop_wait(portal_request) -> desktop_portal_respond
    let act_res = parse_tool_text(&call_tool(
        &mut stdin,
        &mut stdout,
        8,
        "desktop_act",
        json!({
            "window_id": window_id,
            "expected_rev": new_rev,
            "actions": [{ "op": "click_ref", "ref_id": save_ref, "button": "left" }]
        }),
    ));
    assert_eq!(act_res["executed_actions"], 1, "act_res={act_res}");

    let wait_res = parse_tool_text(&call_tool(
        &mut stdin,
        &mut stdout,
        9,
        "desktop_wait",
        json!({ "condition": { "condition": "portal_request" }, "timeout_ms": 5000 }),
    ));
    assert_eq!(wait_res["matched"], true);
    let req_id = wait_res["event"]["request_id"]
        .as_str()
        .expect("portal request_id");

    let portal_res = parse_tool_text(&call_tool(
        &mut stdin,
        &mut stdout,
        10,
        "desktop_portal_respond",
        json!({ "request_id": req_id, "paths": [out_file.to_string_lossy()] }),
    ));
    assert_eq!(portal_res["request_id"], req_id);

    // Verify file written to disk
    let start = Instant::now();
    // The file exists before its content does.
    while std::fs::read(&out_file).map_or(true, |b| b.is_empty()) {
        assert!(start.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "initial-content");
    let _ = std::fs::remove_file(&out_file);

    // 7. The short form: names instead of refs, no window or revision, and only the news back
    let acted = parse_tool_text(&call_tool(
        &mut stdin,
        &mut stdout,
        11,
        "desktop_act",
        json!({ "actions": [
            { "op": "type_text", "ref_id": "Document", "text": "Ada", "replace": true },
            { "op": "click", "ref": "Save" }
        ] }),
    ));
    let changes = acted["changes"].as_str().unwrap();
    assert!(changes.contains("value=\"Ada\"") && !changes.contains("whole tree"), "{acted}");
    let req_id = &acted["portal_request"]["request_id"];
    assert!(req_id.is_string(), "{acted}");
    call_tool(&mut stdin, &mut stdout, 12, "desktop_portal_respond", json!({ "request_id": req_id, "cancel": true }));

    // 8. A stale revision comes back with the current one, a wrong name with advice
    let act = |rev: Value, name: &str| {
        json!({ "expected_rev": rev, "actions": [{ "op": "click_ref", "ref_id": name }] })
    };
    let stale = call_tool(&mut stdin, &mut stdout, 13, "desktop_act", act(json!(1), "Save"));
    assert_eq!(stale["result"]["isError"], true);
    assert!(parse_tool_text(&stale)["state_rev"].as_u64().unwrap() > 1, "{stale}");
    let unknown = call_tool(&mut stdin, &mut stdout, 14, "desktop_act", act(Value::Null, "Nonsense"));
    assert!(unknown["result"]["content"][0]["text"].as_str().unwrap().contains("no element named"), "{unknown}");
}
