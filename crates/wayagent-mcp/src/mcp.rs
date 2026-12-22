use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::info;
use wayagent_proto::{
    Action, ClientMessage, PortalReply, ServerResponse, SnapshotMode, SnapshotRegion, WaitCondition,
};

use crate::client::WayagentClient;

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: Option<String>,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(json!({ "code": code, "message": message.into() })),
        }
    }
}

/// The exact 7 coarse-grained MCP tool definitions.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop_state",
            "description": "Return window list, monotonic state_rev, and compact AT-SPI2 semantic tree. Text fields show their contents as value=\"...\" (password fields only value_len). A window with parent_window_id is a dialog and usually blocks its parent until dismissed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Optional window ID (e.g. w1)." },
                    "include_bboxes": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "desktop_act",
            "description": "Execute a batched multi-step action macro with optimistic state_rev locking and optional settle wait.",
            "inputSchema": {
                "type": "object",
                "required": ["window_id", "expected_rev", "actions"],
                "properties": {
                    "window_id": { "type": "string", "description": "Window ID such as 'w1'." },
                    "expected_rev": { "type": "integer", "description": "Current state_rev from desktop_state." },
                    "actions": {
                        "type": "array",
                        "description": "Ordered list of actions to execute.",
                        "items": {
                            "oneOf": [
                                {
                                    "type": "object",
                                    "required": ["op", "ref_id"],
                                    "properties": {
                                        "op": { "const": "click_ref" },
                                        "ref_id": { "type": "string", "description": "Ref handle from desktop_state (e.g. 'r5')." },
                                        "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
                                    }
                                },
                                {
                                    "type": "object",
                                    "required": ["op", "x", "y"],
                                    "properties": {
                                        "op": { "const": "click_pos" },
                                        "x": { "type": "integer" },
                                        "y": { "type": "integer" },
                                        "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
                                    }
                                },
                                {
                                    "type": "object",
                                    "required": ["op", "x1", "y1", "x2", "y2"],
                                    "properties": {
                                        "op": { "const": "drag" },
                                        "x1": { "type": "integer" },
                                        "y1": { "type": "integer" },
                                        "x2": { "type": "integer" },
                                        "y2": { "type": "integer" },
                                        "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
                                    }
                                },
                                {
                                    "type": "object",
                                    "required": ["op", "text"],
                                    "properties": {
                                        "op": { "const": "type_text" },
                                        "ref_id": { "type": "string", "description": "Target text field (e.g. 'r2'). Without it, text goes to whatever has the focus." },
                                        "text": { "type": "string" },
                                        "replace": { "type": "boolean", "default": false, "description": "If true, selects all existing text and replaces it." },
                                        "submit": { "type": "boolean", "default": false }
                                    }
                                },
                                {
                                    "type": "object",
                                    "required": ["op", "keysym"],
                                    "properties": {
                                        "op": { "const": "press_key" },
                                        "keysym": { "type": "string", "description": "Key or shortcut, e.g. 'Return', 'Tab', 'Escape', 'a', 'ctrl+s'." },
                                        "modifiers": { "type": "array", "items": { "type": "string", "enum": ["ctrl", "alt", "shift", "super"] } }
                                    }
                                },
                                {
                                    "type": "object",
                                    "required": ["op", "x", "y", "dx", "dy"],
                                    "properties": {
                                        "op": { "const": "scroll" },
                                        "x": { "type": "integer" },
                                        "y": { "type": "integer" },
                                        "dx": { "type": "number" },
                                        "dy": { "type": "number", "description": "Roughly pixels, positive is down; 600 is most of a screen" }
                                    }
                                },
                                {
                                    "type": "object",
                                    "required": ["op", "ms"],
                                    "properties": {
                                        "op": { "const": "wait_ms" },
                                        "ms": { "type": "integer", "maximum": 10000 }
                                    }
                                }
                            ]
                        }
                    },
                    "wait_settle_ms": { "type": "integer" },
                    "return_dirty_crop": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "desktop_snapshot",
            "description": "Capture a visual snapshot of a window (dirty crop, full frame, or 64px Set-of-Mark grid overlay A1..T11).",
            "inputSchema": {
                "type": "object",
                "required": ["window_id", "mode"],
                "properties": {
                    "window_id": { "type": "string" },
                    "mode": { "type": "string", "enum": ["dirty", "full", "grid"] }
                }
            }
        },
        {
            "name": "desktop_wait",
            "description": "Wait for a compositor or accessibility event. portal_request returns early with matched=false and a window_opened event when the application shows its own file dialog instead: operate that window.",
            "inputSchema": {
                "type": "object",
                "required": ["condition", "timeout_ms"],
                "properties": {
                    "condition": {
                        "oneOf": [
                            { "type": "object", "required": ["condition"], "properties": { "condition": { "const": "portal_request" } } },
                            { "type": "object", "required": ["condition", "window_id"], "properties": { "condition": { "const": "settled" }, "window_id": { "type": "string" } } },
                            { "type": "object", "required": ["condition"], "properties": { "condition": { "const": "window_opened" }, "app_id": { "type": "string" } } },
                            { "type": "object", "required": ["condition", "window_id"], "properties": { "condition": { "const": "tree_changed" }, "window_id": { "type": "string" }, "since_rev": { "type": "integer" } } },
                            { "type": "object", "required": ["condition", "session_id"], "properties": { "condition": { "const": "human_takeover_completed" }, "session_id": { "type": "string" } } }
                        ]
                    },
                    "timeout_ms": { "type": "integer" }
                }
            }
        },
        {
            "name": "desktop_launch",
            "description": "Launch an application inside the isolated headless Wayland session.",
            "inputSchema": {
                "type": "object",
                "required": ["cmd"],
                "properties": {
                    "cmd": { "type": "array", "items": { "type": "string" } },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } }
                }
            }
        },
        {
            "name": "desktop_portal_respond",
            "description": "Satisfy an intercepted FileChooser or OpenURI D-Bus portal request.",
            "inputSchema": {
                "type": "object",
                "required": ["request_id"],
                "properties": {
                    "request_id": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "cancel": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "desktop_request_human",
            "description": "Activate the credential-blind privacy curtain and return a one-time human takeover URL.",
            "inputSchema": {
                "type": "object",
                "required": ["window_id", "reason", "timeout_s"],
                "properties": {
                    "window_id": { "type": "string" },
                    "reason": { "type": "string" },
                    "timeout_s": { "type": "integer" }
                }
            }
        }
    ])
}

pub async fn handle_jsonrpc(req: JsonRpcRequest, client: &WayagentClient) -> Option<JsonRpcResponse> {
    let Some(id) = req.id else {
        // Notification (e.g. notifications/initialized) -> no response
        return None;
    };

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "wayagent-mcp", "version": env!("CARGO_PKG_VERSION") }
            }),
        ),
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(name, args, client).await {
                Ok(result) => JsonRpcResponse::ok(id, result),
                Err(e) => JsonRpcResponse::ok(
                    id,
                    json!({
                        "isError": true,
                        "content": [{ "type": "text", "text": e.to_string() }]
                    }),
                ),
            }
        }
        other => JsonRpcResponse::err(id, -32601, format!("method not found: {other}")),
    };
    Some(resp)
}

async fn call_tool(name: &str, args: Value, client: &WayagentClient) -> Result<Value> {
    match name {
        "desktop_state" => {
            let window_id = args
                .get("window_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            let include_bboxes = args
                .get("include_bboxes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (mut resp, _) = client
                .call(ClientMessage::GetState {
                    window_id,
                    include_bboxes,
                })
                .await?;
            if let ServerResponse::State { ref mut trees, .. } = resp {
                // `compact_text` already carries the tree; the nested form costs several
                // times as many tokens.
                for tree in trees {
                    tree.nodes.clear();
                }
            }
            Ok(format_text_result(&resp))
        }
        "desktop_act" => {
            let window_id = args
                .get("window_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing window_id"))?
                .to_string();
            let expected_rev = args
                .get("expected_rev")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("missing expected_rev"))?;
            let actions: Vec<Action> = serde_json::from_value(
                args.get("actions")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing actions"))?,
            )?;
            let wait_settle_ms = args.get("wait_settle_ms").and_then(|v| v.as_u64());
            let return_dirty_crop = args
                .get("return_dirty_crop")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let (resp, img_bytes) = client
                .call(ClientMessage::ExecuteBatch {
                    expected_rev,
                    window_id,
                    actions,
                    wait_settle_ms,
                    return_dirty_crop,
                })
                .await?;
            Ok(format_response_with_optional_image(&resp, img_bytes))
        }
        "desktop_snapshot" => {
            let window_id = args
                .get("window_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing window_id"))?
                .to_string();
            let mode: SnapshotMode = serde_json::from_value(
                args.get("mode")
                    .cloned()
                    .unwrap_or_else(|| json!("dirty")),
            )?;
            let (region, grid_overlay) = match mode {
                SnapshotMode::Dirty => (SnapshotRegion::DirtyOnly, false),
                SnapshotMode::Full => (SnapshotRegion::Full, false),
                SnapshotMode::Grid => (SnapshotRegion::Full, true),
            };
            let (resp, img_bytes) = client
                .call(ClientMessage::Snapshot {
                    window_id,
                    region,
                    grid_overlay,
                })
                .await?;
            Ok(format_response_with_optional_image(&resp, img_bytes))
        }
        "desktop_wait" => {
            let condition: WaitCondition = serde_json::from_value(
                args.get("condition")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing condition"))?,
            )?;
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(5000);
            let (resp, _) = client
                .call(ClientMessage::WaitFor {
                    condition,
                    timeout_ms,
                })
                .await?;
            Ok(format_text_result(&resp))
        }
        "desktop_launch" => {
            let cmd: Vec<String> = serde_json::from_value(
                args.get("cmd")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing cmd"))?,
            )?;
            let env: BTreeMap<String, String> = args
                .get("env")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            let (resp, _) = client.call(ClientMessage::LaunchApp { cmd, env }).await?;
            Ok(format_text_result(&resp))
        }
        "desktop_portal_respond" => {
            let request_id = args
                .get("request_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing request_id"))?
                .to_string();
            let cancel = args.get("cancel").and_then(|v| v.as_bool()).unwrap_or(false);
            let result = if cancel {
                PortalReply::Cancel
            } else {
                let paths: Vec<String> = args
                    .get("paths")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                PortalReply::Accept { paths }
            };
            let (resp, _) = client
                .call(ClientMessage::RespondPortal { request_id, result })
                .await?;
            Ok(format_text_result(&resp))
        }
        "desktop_request_human" => {
            let window_id = args
                .get("window_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing window_id"))?
                .to_string();
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("Human intervention required")
                .to_string();
            let timeout_s = args
                .get("timeout_s")
                .and_then(|v| v.as_u64())
                .unwrap_or(300);
            let (resp, _) = client
                .call(ClientMessage::RequestTakeover {
                    window_id,
                    reason,
                    timeout_s,
                })
                .await?;
            Ok(format_text_result(&resp))
        }
        other => Err(anyhow::anyhow!("unknown tool: {other}")),
    }
}

fn format_text_result(resp: &ServerResponse) -> Value {
    let is_err = matches!(resp, ServerResponse::Error { .. });
    let text = serde_json::to_string(resp).unwrap_or_else(|_| format!("{resp:?}"));
    json!({
        "isError": is_err,
        "content": [{ "type": "text", "text": text }]
    })
}

fn format_response_with_optional_image(resp: &ServerResponse, img_bytes: Option<Vec<u8>>) -> Value {
    let is_err = matches!(resp, ServerResponse::Error { .. });
    let mut content = vec![json!({
        "type": "text",
        "text": serde_json::to_string(resp).unwrap_or_else(|_| format!("{resp:?}"))
    })];
    if let Some(bytes) = img_bytes {
        let mime = if bytes.starts_with(b"RIFF") {
            "image/webp"
        } else {
            "image/png"
        };
        content.push(json!({
            "type": "image",
            "mimeType": mime,
            "data": base64::engine::general_purpose::STANDARD.encode(&bytes)
        }));
    }
    json!({
        "isError": is_err,
        "content": content
    })
}

/// Run the MCP server over stdio (newline-delimited JSON-RPC 2.0).
pub async fn run_stdio(client: WayagentClient) -> Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let mut lines = stdin.lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let err = JsonRpcResponse::err(Value::Null, -32700, format!("parse error: {e}"));
                let out = serde_json::to_string(&err)?;
                stdout.write_all(out.as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
                continue;
            }
        };
        if let Some(resp) = handle_jsonrpc(req, &client).await {
            let out = serde_json::to_string(&resp)?;
            stdout.write_all(out.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct HttpMcpConfig {
    pub bind: SocketAddr,
    pub auth_token: Option<String>,
    pub allow_remote: bool,
}

struct HttpMcpState {
    client: WayagentClient,
    token_bytes: Vec<u8>,
    bind_port: u16,
    loopback_only: bool,
}

fn generate_256bit_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

fn is_valid_loopback_host(host_header: &str, expected_port: u16) -> bool {
    let lower = host_header.trim().to_ascii_lowercase();
    let allowed = [
        format!("127.0.0.1:{expected_port}"),
        format!("localhost:{expected_port}"),
        format!("[::1]:{expected_port}"),
    ];
    if allowed.iter().any(|a| a == &lower) {
        return true;
    }
    (expected_port == 80 || expected_port == 443)
        && matches!(lower.as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

fn is_loopback_origin(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Run the MCP server over Streamable HTTP (`POST /mcp`) with Bearer auth and
/// Host/Origin validation.
pub async fn run_streamable_http(client: WayagentClient, cfg: HttpMcpConfig) -> Result<()> {
    let loopback_only = cfg.bind.ip().is_loopback();
    if !loopback_only {
        if !cfg.allow_remote {
            return Err(anyhow!(
                "refusing to bind Streamable HTTP MCP on non-loopback address {} without --allow-remote",
                cfg.bind
            ));
        }
        if cfg
            .auth_token
            .as_deref()
            .map(|t| t.trim().is_empty())
            .unwrap_or(true)
        {
            return Err(anyhow!(
                "--allow-remote requires an explicit non-empty --auth-token or WAYAGENT_MCP_TOKEN"
            ));
        }
    }

    let token = match cfg.auth_token.filter(|t| !t.trim().is_empty()) {
        Some(t) => t,
        None => {
            let generated = generate_256bit_token();
            eprintln!("wayagent-mcp HTTP bearer token: {generated}");
            generated
        }
    };

    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    let local_addr = listener.local_addr()?;
    let shared = Arc::new(HttpMcpState {
        client,
        token_bytes: token.into_bytes(),
        bind_port: local_addr.port(),
        loopback_only,
    });
    let app = Router::new()
        .route("/mcp", post(http_mcp_handler))
        .with_state(shared);

    info!(%local_addr, loopback_only, "wayagent-mcp Streamable HTTP listening on /mcp");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn http_mcp_handler(
    State(state): State<Arc<HttpMcpState>>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Response {
    if state.loopback_only {
        let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
            return (StatusCode::FORBIDDEN, "Missing Host header").into_response();
        };
        if !is_valid_loopback_host(host, state.bind_port) {
            return (StatusCode::FORBIDDEN, "Forbidden Host header").into_response();
        }
        if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            if !is_loopback_origin(origin) {
                return (StatusCode::FORBIDDEN, "Forbidden Origin header").into_response();
            }
        }
    }

    let auth_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|provided| {
            let pb = provided.as_bytes();
            pb.len() == state.token_bytes.len() && bool::from(pb.ct_eq(&state.token_bytes))
        })
        .unwrap_or(false);

    if !auth_ok {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    match handle_jsonrpc(req, &state.client).await {
        Some(resp) => Json(serde_json::to_value(resp).unwrap_or_else(|_| json!({}))).into_response(),
        None => Json(json!({})).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn send_http_post(
        addr: SocketAddr,
        host: &str,
        origin: Option<&str>,
        auth: Option<&str>,
        body: &str,
    ) -> u16 {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(o) = origin {
            req.push_str(&format!("Origin: {o}\r\n"));
        }
        if let Some(a) = auth {
            req.push_str(&format!("Authorization: {a}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp)
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn http_mcp_enforces_bearer_auth_and_host_origin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "test-secret-token-1234";
        let state = Arc::new(HttpMcpState {
            client: WayagentClient::new("/tmp/nonexistent-wayagent.sock"),
            token_bytes: token.as_bytes().to_vec(),
            bind_port: addr.port(),
            loopback_only: true,
        });
        let app = Router::new()
            .route("/mcp", post(http_mcp_handler))
            .with_state(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#;
        let good_host = format!("127.0.0.1:{}", addr.port());

        // Missing auth -> 401
        assert_eq!(send_http_post(addr, &good_host, None, None, body).await, 401);
        // Wrong auth -> 401
        assert_eq!(
            send_http_post(addr, &good_host, None, Some("Bearer wrong"), body).await,
            401
        );
        // Evil Host (DNS rebinding) -> 403
        assert_eq!(
            send_http_post(addr, "evil.example:8787", None, Some(&format!("Bearer {token}")), body)
                .await,
            403
        );
        // Evil Origin -> 403
        assert_eq!(
            send_http_post(
                addr,
                &good_host,
                Some("https://evil.example"),
                Some(&format!("Bearer {token}")),
                body,
            )
            .await,
            403
        );
        // Valid Host, loopback Origin, valid Bearer -> 200
        assert_eq!(
            send_http_post(
                addr,
                &good_host,
                Some("http://localhost:3000"),
                Some(&format!("Bearer {token}")),
                body,
            )
            .await,
            200
        );

        server.abort();
    }
}
