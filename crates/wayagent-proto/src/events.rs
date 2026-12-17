use serde::{Deserialize, Serialize};

use crate::a11y::Rect;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortalRequestKind {
    OpenFile,
    SaveFile,
    OpenUri,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFilter {
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub event_types: Vec<String>,
}

impl EventFilter {
    pub fn matches(&self, event: &ServerEvent) -> bool {
        if let Some(ref filter_win) = self.window_id {
            if let Some(ev_win) = event.window_id() {
                if ev_win != filter_win {
                    return false;
                }
            }
        }
        if !self.event_types.is_empty() {
            let kind = event.event_type();
            if !self.event_types.iter().any(|t| t == kind) {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ServerEvent {
    WindowOpened {
        state_rev: u64,
        window_id: String,
        app_id: String,
        title: String,
    },
    WindowClosed {
        state_rev: u64,
        window_id: String,
    },
    PopupOpened {
        state_rev: u64,
        window_id: String,
        parent_window_id: String,
    },
    PopupClosed {
        state_rev: u64,
        window_id: String,
    },
    SurfaceSettled {
        state_rev: u64,
        window_id: String,
        dirty_rect: Option<Rect>,
    },
    TreeChanged {
        state_rev: u64,
        window_id: String,
        hash: String,
        compact_tree: String,
    },
    PortalRequest {
        request_id: String,
        kind: PortalRequestKind,
        title: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        filters: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggested_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
        #[serde(default)]
        multiple: bool,
    },
    HumanTakeoverCompleted {
        session_id: String,
        window_id: String,
        state_rev: u64,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact_tree: Option<String>,
    },
}

impl ServerEvent {
    pub fn event_type(&self) -> &'static str {
        match self {
            ServerEvent::WindowOpened { .. } => "window_opened",
            ServerEvent::WindowClosed { .. } => "window_closed",
            ServerEvent::PopupOpened { .. } => "popup_opened",
            ServerEvent::PopupClosed { .. } => "popup_closed",
            ServerEvent::SurfaceSettled { .. } => "surface_settled",
            ServerEvent::TreeChanged { .. } => "tree_changed",
            ServerEvent::PortalRequest { .. } => "portal_request",
            ServerEvent::HumanTakeoverCompleted { .. } => "human_takeover_completed",
        }
    }

    pub fn window_id(&self) -> Option<&str> {
        match self {
            ServerEvent::WindowOpened { window_id, .. }
            | ServerEvent::WindowClosed { window_id, .. }
            | ServerEvent::PopupOpened { window_id, .. }
            | ServerEvent::PopupClosed { window_id, .. }
            | ServerEvent::SurfaceSettled { window_id, .. }
            | ServerEvent::TreeChanged { window_id, .. }
            | ServerEvent::HumanTakeoverCompleted { window_id, .. } => Some(window_id.as_str()),
            ServerEvent::PortalRequest { .. } => None,
        }
    }
}
