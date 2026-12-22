use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::a11y::{A11yTree, Rect, WindowInfo};
use crate::actions::Action;
use crate::error::WireError;
use crate::events::{EventFilter, ServerEvent};
use crate::framing::ImagePayload;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SnapshotRegion {
    Full,
    DirtyOnly,
    Rect { x: i32, y: i32, w: i32, h: i32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMode {
    Dirty,
    Full,
    Grid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "condition", rename_all = "snake_case")]
pub enum WaitCondition {
    Settled {
        window_id: String,
        #[serde(default)]
        quiet_ms: Option<u64>,
    },
    WindowOpened {
        #[serde(default)]
        app_id: Option<String>,
    },
    TreeChanged {
        window_id: String,
        #[serde(default)]
        since_rev: Option<u64>,
    },
    PortalRequest,
    HumanTakeoverCompleted {
        session_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PortalReply {
    Accept { paths: Vec<String> },
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    GetState {
        #[serde(default)]
        window_id: Option<String>,
        #[serde(default)]
        include_bboxes: bool,
    },
    ExecuteBatch {
        expected_rev: u64,
        window_id: String,
        actions: Vec<Action>,
        #[serde(default)]
        wait_settle_ms: Option<u64>,
        #[serde(default)]
        return_dirty_crop: bool,
    },
    Snapshot {
        window_id: String,
        region: SnapshotRegion,
        #[serde(default)]
        grid_overlay: bool,
    },
    WaitFor {
        condition: WaitCondition,
        timeout_ms: u64,
    },
    Subscribe {
        #[serde(default)]
        filter: EventFilter,
    },
    LaunchApp {
        cmd: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    RespondPortal {
        request_id: String,
        result: PortalReply,
    },
    RequestTakeover {
        window_id: String,
        reason: String,
        timeout_s: u64,
    },
    CancelTakeover {
        session_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerResponse {
    State {
        state_rev: u64,
        windows: Vec<WindowInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trees: Vec<A11yTree>,
    },
    BatchResult {
        /// Revision the batch was validated against; safe as the next `expected_rev`.
        new_rev: u64,
        /// Set only when the desktop has already moved past `new_rev`: re-read state first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_rev: Option<u64>,
        executed_actions: usize,
        settled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact_tree: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dirty_rect: Option<Rect>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dirty_crop: Option<ImagePayload>,
    },
    SnapshotResult {
        state_rev: u64,
        window_id: String,
        grid_applied: bool,
        image: ImagePayload,
    },
    WaitResult {
        matched: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event: Option<ServerEvent>,
    },
    Subscribed,
    Event {
        event: ServerEvent,
    },
    AppLaunched {
        pid: u32,
    },
    PortalResponded {
        request_id: String,
    },
    TakeoverStarted {
        session_id: String,
        window_id: String,
        url: String,
        expires_in_s: u64,
    },
    TakeoverCancelled {
        session_id: String,
        state_rev: u64,
    },
    Error {
        error: WireError,
    },
}
