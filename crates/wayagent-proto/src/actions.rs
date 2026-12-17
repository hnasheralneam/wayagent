use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

pub const MAX_WAIT_MS: u64 = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl Default for MouseButton {
    fn default() -> Self {
        Self::Left
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Super,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    ClickRef {
        ref_id: String,
        #[serde(default)]
        button: MouseButton,
    },
    ClickPos {
        x: i32,
        y: i32,
        #[serde(default)]
        button: MouseButton,
    },
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[serde(default)]
        button: MouseButton,
    },
    TypeText {
        #[serde(default)]
        ref_id: Option<String>,
        text: String,
        #[serde(default)]
        replace: bool,
        #[serde(default)]
        submit: bool,
    },
    PressKey {
        keysym: String,
        #[serde(default)]
        modifiers: Vec<Modifier>,
    },
    Scroll {
        x: i32,
        y: i32,
        dx: f64,
        dy: f64,
    },
    WaitMs {
        ms: u64,
    },
}

impl Action {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Action::WaitMs { ms } if *ms > MAX_WAIT_MS => Err(ProtocolError::InvalidAction(
                format!("WaitMs({ms}) exceeds maximum allowed {MAX_WAIT_MS}ms"),
            )),
            Action::ClickRef { ref_id, .. } if ref_id.trim().is_empty() => Err(
                ProtocolError::InvalidAction("ClickRef ref_id cannot be empty".into()),
            ),
            Action::PressKey { keysym, .. } if keysym.trim().is_empty() => Err(
                ProtocolError::InvalidAction("PressKey keysym cannot be empty".into()),
            ),
            _ => Ok(()),
        }
    }
}
