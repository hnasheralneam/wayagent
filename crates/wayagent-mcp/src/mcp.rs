use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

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
    Action, ClientMessage, ErrorCode, PortalReply, ServerResponse, SnapshotMode, SnapshotRegion, WaitCondition, MAX_WAIT_MS,
};

use crate::client::WayagentClient;
use crate::session::{without_effect, News, Pace, Session};

const PICTURE_NOTE: &str = "the whole window as it is now; its pixels are the x and y of click_pos and drag";
/// Browsers and office suites need several seconds on a slow machine.
const LAUNCH_LIMIT: Duration = Duration::from_secs(15);
const EMPTY_WINDOW_LIMIT: Duration = Duration::from_secs(3);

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
    let window = json!({ "type": "string", "description": "e.g. \"w1\". May be left out while only one window is open." });
    json!([
        {
            "name": "desktop_launch",
            "description": "Start an application, wait for its window and return it with its element tree. No need to call desktop_state afterwards; if the window has little to list, such as a canvas, a picture is attached. Example: {\"cmd\": [\"firefox-esr\", \"https://example.org\"]}",
            "inputSchema": {
                "type": "object",
                "required": ["cmd"],
                "properties": {
                    "cmd": { "type": "array", "items": { "type": "string" }, "description": "Program and arguments, one item each." },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } }
                }
            }
        },
        {
            "name": "desktop_act",
            "description": "Do one or more things in a window, in order, and return what changed: new or changed lines of the element trees, opened or closed windows, and a waiting file dialog as portal_request. The answer comes when the application has reacted and shows the current contents, so do not add waits, and there is no need to check with desktop_state or desktop_snapshot; if the tree shows nothing, a picture is attached. Put everything you can already foresee in one call. Example: {\"actions\": [{\"op\": \"type_text\", \"ref_id\": \"r4\", \"text\": \"Ada\", \"replace\": true}, {\"op\": \"click_ref\", \"ref_id\": \"r7\"}]}\nOps: click_ref (ref_id) | double_click (ref_id, or x, y) | type_text (text; ref_id, replace, submit = press Return after) | press_key (keysym) | drag_ref (from_ref, to_ref) | click_pos (x, y) | drag (x1, y1, x2, y2) | scroll (x, y, dx, dy)",
            "inputSchema": {
                "type": "object",
                "required": ["actions"],
                "properties": {
                    "window_id": window,
                    "actions": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": {
                                "op": { "type": "string", "enum": ["click_ref", "double_click", "type_text", "press_key", "drag_ref", "click_pos", "drag", "scroll"] },
                                "ref_id": { "type": "string", "description": "Element from the tree, e.g. \"r5\", or its exact name if that is unique. type_text without it goes to whatever has the focus." },
                                "text": { "type": "string", "description": "Without ref_id, tabs press Tab and line breaks Return: \"15\\t27\\n8\\t9\\n\" fills two spreadsheet rows from the selected cell." },
                                "replace": { "type": "boolean", "description": "Replace the field's contents (true) or append (false). Default: replace in a one-line field with submit, otherwise append." },
                                "submit": { "type": "boolean" },
                                "keysym": { "type": "string", "description": "Key or shortcut, e.g. \"Return\", \"Tab\", \"ctrl+s\"." },
                                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                "from_ref": { "type": "string" },
                                "to_ref": { "type": "string" },
                                "x": { "type": "integer", "description": "Pixels in the window, the same as in a snapshot." },
                                "y": { "type": "integer" },
                                "x1": { "type": "integer" },
                                "y1": { "type": "integer" },
                                "x2": { "type": "integer" },
                                "y2": { "type": "integer" },
                                "dx": { "type": "number" },
                                "dy": { "type": "number", "description": "Roughly pixels, positive is down; 600 is most of a screen." }
                            }
                        }
                    },
                    "expected_rev": { "type": "integer", "description": "Only to override: by default the state_rev of the last answer. If a window opened or the targeted elements changed since, nothing is done and the new state is returned." }
                }
            }
        },
        {
            "name": "desktop_state",
            "description": "List the windows and their element trees in full. Text fields show their contents as value=\"...\" (password fields only value_len). A window with parent_window_id is a dialog and usually blocks its parent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "description": "Only this window's tree." },
                    "include_bboxes": { "type": "boolean", "description": "Add positions. Rarely needed: refs work without." }
                }
            }
        },
        {
            "name": "desktop_snapshot",
            "description": "Take a picture of a window, for content that is missing from the tree (canvases, images, maps). Pixels in the picture are the x and y of click_pos and drag. A canvas has its place in the tree as bbox=x,y,width,height.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": window,
                    "mode": { "type": "string", "enum": ["full", "dirty"], "default": "full", "description": "dirty: only what was last redrawn." }
                }
            }
        },
        {
            "name": "desktop_wait",
            "description": "Wait for something slow, then return what changed. Example: {\"condition\": {\"condition\": \"tree_changed\", \"window_id\": \"w1\"}, \"timeout_ms\": 10000}. For portal_request, matched=false with a window_opened event means that the application shows its own file dialog: operate that window.",
            "inputSchema": {
                "type": "object",
                "required": ["condition"],
                "properties": {
                    "condition": {
                        "type": "object",
                        "required": ["condition"],
                        "properties": {
                            "condition": { "type": "string", "enum": ["tree_changed", "window_opened", "portal_request", "settled", "human_takeover_completed"] },
                            "window_id": { "type": "string", "description": "For tree_changed and settled." },
                            "app_id": { "type": "string", "description": "For window_opened, optional." },
                            "since_rev": { "type": "integer", "description": "For tree_changed, optional." },
                            "session_id": { "type": "string", "description": "For human_takeover_completed." }
                        }
                    },
                    "timeout_ms": { "type": "integer", "default": 5000 }
                }
            }
        },
        {
            "name": "desktop_portal_respond",
            "description": "Answer a file dialog that arrived as portal_request, and return what changed. Example: {\"request_id\": \"portal-...\", \"paths\": [\"/tmp/report.txt\"]}",
            "inputSchema": {
                "type": "object",
                "required": ["request_id"],
                "properties": {
                    "request_id": { "type": "string" },
                    "paths": { "type": "array", "items": { "type": "string" } },
                    "cancel": { "type": "boolean" }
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

/// Write an action the way the daemon expects it: names become refs, grid cells become
/// positions, and close spellings are accepted.
async fn to_action(mut action: Value, window_id: &str, session: &Session) -> Result<Action> {
    let shown = action.to_string();
    let fields = action.as_object_mut().ok_or_else(|| anyhow!("an action is an object with an \"op\", not {shown}"))?;
    for (other, name) in [("ref", "ref_id"), ("key", "keysym"), ("from", "from_ref"), ("to", "to_ref")] {
        if let Some(value) = fields.remove(other) {
            fields.entry(name).or_insert(value);
        }
    }
    let op = match fields.get("op").and_then(Value::as_str).unwrap_or("") {
        "click" if fields.contains_key("ref_id") => "click_ref",
        "click" => "click_pos",
        "drag" if fields.contains_key("from_ref") => "drag_ref",
        "dblclick" | "double_click_ref" => "double_click",
        "type" => "type_text",
        "key" | "press" => "press_key",
        "wait" => "wait_ms",
        other => other,
    }
    .to_string();
    if let Some(cell) = fields.remove("cell") {
        let (x, y) = cell
            .as_str()
            .and_then(wayagent_vision::grid_cell_center)
            .ok_or_else(|| anyhow!("no such grid cell: {cell}; cells look like \"N7\""))?;
        fields.insert("x".into(), json!(x));
        fields.insert("y".into(), json!(y));
    }
    if op == "scroll" {
        for (name, default) in [("dx", 0), ("dy", 0), ("x", 640), ("y", 360)] {
            fields.entry(name).or_insert(json!(default));
        }
    }
    for name in ["ref_id", "from_ref", "to_ref"] {
        if let Some(target) = fields.get(name).and_then(Value::as_str) {
            let found = session.ref_named(window_id, target, op == "type_text").await?;
            fields.insert(name.into(), json!(found));
        }
    }
    fields.insert("op".into(), json!(op));
    serde_json::from_value(action).map_err(|e| anyhow!("{e} in {shown}. Example: {}", example_of(&op)))
}

/// Tabs typed at the focus are meant as the Tab key, and line breaks between them as Return:
/// that fills the cells of a spreadsheet or the fields of a form.
fn with_tab_keys(action: Action) -> Vec<Action> {
    let Action::TypeText { ref_id: None, text, replace: None | Some(false), submit } = &action else {
        return vec![action];
    };
    if !text.contains('\t') {
        return vec![action];
    }
    let press = |key: &str| Action::PressKey { keysym: key.into(), modifiers: Vec::new() };
    let mut keys = Vec::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let end = rest.find(['\t', '\n']).unwrap_or(rest.len());
        if end > 0 {
            keys.push(Action::TypeText { ref_id: None, text: rest[..end].into(), replace: None, submit: false });
        }
        match rest[end..].chars().next() {
            Some('\t') => keys.push(press("Tab")),
            Some(_) => keys.push(press("Return")),
            None => break,
        }
        rest = &rest[end + 1..];
    }
    if *submit {
        keys.push(press("Return"));
    }
    keys
}

fn example_of(op: &str) -> &'static str {
    match op {
        "click_pos" => r#"{"op":"click_pos","x":640,"y":360}"#,
        "type_text" => r#"{"op":"type_text","ref_id":"r4","text":"Ada","replace":true}"#,
        "double_click" => r#"{"op":"double_click","ref_id":"r5"}"#,
        "press_key" => r#"{"op":"press_key","keysym":"ctrl+s"}"#,
        "drag" => r#"{"op":"drag","x1":100,"y1":100,"x2":300,"y2":100}"#,
        "drag_ref" => r#"{"op":"drag_ref","from_ref":"r8","to_ref":"r12"}"#,
        "scroll" => r#"{"op":"scroll","x":640,"y":360,"dx":0,"dy":600}"#,
        "wait_ms" => r#"{"op":"wait_ms","ms":500}"#,
        _ => r#"{"op":"click_ref","ref_id":"r5"}"#,
    }
}

/// Wait until the launched application shows a window with something in it.
async fn wait_for_window(session: &Session, before: &[String]) -> bool {
    let deadline = tokio::time::Instant::now() + LAUNCH_LIMIT;
    let mut opened = None;
    while tokio::time::Instant::now() < deadline {
        let all = ClientMessage::GetState { window_id: None, include_bboxes: false };
        if let Ok((ServerResponse::State { windows, .. }, _)) = session.client.call(all).await {
            let mut new = windows.iter().filter(|w| !before.contains(&w.window_id)).peekable();
            if new.peek().is_some() {
                let since = *opened.get_or_insert_with(tokio::time::Instant::now);
                // Applications without accessibility never fill their tree.
                if new.any(|w| w.a11y_node_count > 3) || since.elapsed() > EMPTY_WINDOW_LIMIT {
                    return true;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    opened.is_some()
}

/// The answer to an action, with what it changed.
async fn with_news(response: &ServerResponse, session: &Session, pace: Pace) -> (Value, News) {
    let mut answer = match serde_json::to_value(response) {
        Ok(Value::Object(answer)) => answer,
        _ => Default::default(),
    };
    // They describe drawing and an older revision, and only invite another look.
    for name in ["new_rev", "current_rev", "settled", "dirty_rect"] {
        answer.remove(name);
    }
    let news = session.add_news(&mut answer, pace).await;
    (Value::Object(answer), news)
}

/// What the tree cannot show, so that the agent need not ask for it.
async fn add_picture(result: &mut Value, client: &WayagentClient, window_id: String) {
    let snapshot = ClientMessage::Snapshot { window_id, region: SnapshotRegion::Full, grid_overlay: false };
    let (Ok((_, Some(bytes))), Some(content)) = (client.call(snapshot).await, result["content"].as_array_mut()) else {
        return;
    };
    if let Some(Ok(mut answer)) = content[0]["text"].as_str().map(serde_json::from_str::<Value>) {
        answer["picture"] = json!(PICTURE_NOTE);
        content[0]["text"] = json!(answer.to_string());
    }
    content.push(image_content(&bytes));
}

fn text_result(is_error: bool, answer: &Value) -> Value {
    json!({ "isError": is_error, "content": [{ "type": "text", "text": answer.to_string() }] })
}

pub async fn handle_jsonrpc(req: JsonRpcRequest, session: &Session) -> Option<JsonRpcResponse> {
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
            match call_tool(name, args, session).await {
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

async fn call_tool(name: &str, args: Value, session: &Session) -> Result<Value> {
    let client = &session.client;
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
            session.remember(&resp).await;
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
            let window_id = window_of(&args, session).await?;
            let expected_rev = match args.get("expected_rev").and_then(|v| v.as_u64()) {
                Some(rev) => rev,
                None => session.last_rev().await.ok_or_else(|| {
                    anyhow!("missing expected_rev; call desktop_state first and pass its state_rev")
                })?,
            };
            let mut actions: Vec<Action> = Vec::new();
            match args.get("actions") {
                Some(Value::Array(list)) => {
                    for action in list {
                        actions.extend(with_tab_keys(to_action(action.clone(), &window_id, session).await?));
                    }
                }
                Some(one @ Value::Object(_)) => {
                    actions.extend(with_tab_keys(to_action(one.clone(), &window_id, session).await?));
                }
                _ => return Err(anyhow!("missing actions. Example: {{\"actions\": [{}]}}", example_of(""))),
            }
            let wait_settle_ms = args.get("wait_settle_ms").and_then(|v| v.as_u64());
            let return_dirty_crop = args
                .get("return_dirty_crop")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // A wait at the end is for the result, which may be there sooner.
            let mut pace = Pace::QUICK;
            let mut waits = 0;
            while let (Some(Action::WaitMs { ms }), true) = (actions.last(), actions.len() > 1) {
                pace = Pace::patient(Duration::from_millis((*ms).min(MAX_WAIT_MS)));
                actions.pop();
                waits += 1;
            }
            let positional = actions.iter().any(|a| matches!(a, Action::ClickPos { .. } | Action::Drag { .. } | Action::DoubleClick { ref_id: None, .. }));
            let current = session.last_rev().await == Some(expected_rev);
            let done = actions.clone();
            let (mut rev, mut left, mut executed) = (expected_rev, actions, 0);
            let mut resp = loop {
                let batch = ClientMessage::ExecuteBatch {
                    expected_rev: rev,
                    window_id: window_id.clone(),
                    actions: left.clone(),
                    wait_settle_ms,
                    return_dirty_crop: false,
                };
                let (mut resp, _) = client.call(batch).await?;
                let ran = match &mut resp {
                    ServerResponse::Error { error } => error.executed_actions.unwrap_or(0),
                    ServerResponse::BatchResult { executed_actions, .. } => *executed_actions,
                    _ => 0,
                };
                executed += ran;
                let stale = matches!(&resp, ServerResponse::Error { error } if error.code == ErrorCode::ErrStaleState);
                if stale && current && ran < left.len() {
                    left.drain(..ran);
                    // Every round either gets further or meets a new revision.
                    if let Some(now) = session.unaffected(&window_id, &left, executed > 0).await {
                        if now != rev {
                            rev = now;
                            continue;
                        }
                    }
                }
                break resp;
            };
            match &mut resp {
                ServerResponse::Error { error } => error.executed_actions = Some(executed),
                ServerResponse::BatchResult { executed_actions, .. } => *executed_actions = executed + waits,
                _ => {}
            }
            let is_error = matches!(resp, ServerResponse::Error { .. });
            let labels = session.labels(&window_id).await;
            let (mut answer, news) = with_news(&resp, session, pace).await;
            let quiet = !is_error && answer.get("windows").is_none() && answer.get("portal_request").is_none();
            if let Some(changes) = answer["changes"].as_str().filter(|_| quiet) {
                let name = |id: &str| labels.get(id).cloned().unwrap_or_else(|| id.to_string());
                if let Some(note) = without_effect(&done, changes, name) {
                    answer["changes"] = json!(note);
                }
            }
            let mut result = text_result(is_error, &answer);
            // Asked for or needed, the picture is taken after the application has redrawn.
            let wanted = return_dirty_crop || (positional && news.nothing_new && !is_error);
            if let Some(window) = news.unlisted.or(wanted.then_some(window_id)) {
                add_picture(&mut result, client, window).await;
            }
            Ok(result)
        }
        "desktop_snapshot" => {
            let window_id = window_of(&args, session).await?;
            let mode: SnapshotMode = serde_json::from_value(
                args.get("mode")
                    .cloned()
                    .unwrap_or_else(|| json!("full")),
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
            let mut condition = args.get("condition").cloned().ok_or_else(|| anyhow!("missing condition"))?;
            if condition.is_string() {
                condition = json!({ "condition": condition });
            }
            if matches!(condition["condition"].as_str(), Some("tree_changed" | "settled")) {
                if condition.get("window_id").is_none() {
                    condition["window_id"] = json!(session.only_window().await?);
                }
                // What happened since the last answer counts as well.
                if condition.get("since_rev").is_none() {
                    condition["since_rev"] = json!(session.last_rev().await);
                }
            }
            let condition: WaitCondition = serde_json::from_value(condition)?;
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
            let is_error = matches!(resp, ServerResponse::Error { .. });
            Ok(text_result(is_error, &with_news(&resp, session, Pace::QUICK).await.0))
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
            let all = ClientMessage::GetState { window_id: None, include_bboxes: false };
            let before = match client.call(all).await? {
                (ServerResponse::State { windows, .. }, _) => windows.into_iter().map(|w| w.window_id).collect(),
                _ => Vec::new(),
            };
            let (resp, _) = client.call(ClientMessage::LaunchApp { cmd, env }).await?;
            if matches!(resp, ServerResponse::Error { .. }) {
                return Ok(format_text_result(&resp));
            }
            let opened = wait_for_window(session, &before).await;
            let (mut answer, news) = with_news(&resp, session, Pace::LAUNCH).await;
            if !opened {
                answer["note"] = json!("no window opened yet; use desktop_wait with window_opened, or check the command");
            }
            let mut result = text_result(false, &answer);
            if let Some(window) = news.unlisted {
                add_picture(&mut result, client, window).await;
            }
            Ok(result)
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
            let is_error = matches!(resp, ServerResponse::Error { .. });
            Ok(text_result(is_error, &with_news(&resp, session, Pace::QUICK).await.0))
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
        content.push(image_content(&bytes));
    }
    json!({
        "isError": is_err,
        "content": content
    })
}

fn image_content(bytes: &[u8]) -> Value {
    let mime = if bytes.starts_with(b"RIFF") { "image/webp" } else { "image/png" };
    json!({
        "type": "image",
        "mimeType": mime,
        "data": base64::engine::general_purpose::STANDARD.encode(bytes)
    })
}

async fn window_of(args: &Value, session: &Session) -> Result<String> {
    match args.get("window_id").and_then(Value::as_str) {
        Some(id) => Ok(id.to_string()),
        None => session.only_window().await,
    }
}

/// Run the MCP server over stdio (newline-delimited JSON-RPC 2.0).
pub async fn run_stdio(client: WayagentClient) -> Result<()> {
    let session = Session::remembering(client);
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
        if let Some(resp) = handle_jsonrpc(req, &session).await {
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
    session: Session,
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
        session: Session::stateless(client),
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

    match handle_jsonrpc(req, &state.session).await {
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
            session: Session::stateless(WayagentClient::new("/tmp/nonexistent-wayagent.sock")),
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
