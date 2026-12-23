use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

pub const MAX_WAIT_MS: u64 = 10_000;
pub const MAX_BATCH_ACTIONS: usize = 256;
pub const MAX_BATCH_WAIT_MS: u64 = 30_000;
pub const MAX_SETTLE_WAIT_MS: u64 = 30_000;
pub const MAX_WAIT_FOR_MS: u64 = 300_000;
pub const MAX_TAKEOVER_TIMEOUT_S: u64 = 3_600;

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
    // Agents use the spellings of other tools as well.
    #[serde(alias = "Ctrl", alias = "CTRL", alias = "control", alias = "Control")]
    Ctrl,
    #[serde(alias = "Alt", alias = "ALT")]
    Alt,
    #[serde(alias = "Shift", alias = "SHIFT")]
    Shift,
    #[serde(alias = "Super", alias = "SUPER", alias = "meta", alias = "Meta")]
    Super,
}

impl Modifier {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Some(Self::Ctrl),
            "alt" => Some(Self::Alt),
            "shift" => Some(Self::Shift),
            "super" | "meta" => Some(Self::Super),
            _ => None,
        }
    }
}

/// Split a combination such as "ctrl+shift+s" into its key and modifiers, and turn
/// everyday key names into XKB ones. Other names are returned unchanged.
pub fn parse_key(name: &str) -> (String, Vec<Modifier>) {
    let mut key = name;
    let mut modifiers = Vec::new();
    while let Some((first, rest)) = key.split_once('+').filter(|(_, rest)| !rest.is_empty()) {
        let Some(modifier) = Modifier::from_name(first) else {
            break;
        };
        modifiers.push(modifier);
        key = rest;
    }
    let xkb = match key.to_ascii_lowercase().as_str() {
        "enter" => "Return",
        "esc" => "Escape",
        "del" => "Delete",
        "pageup" => "Prior",
        "pagedown" => "Next",
        "arrowup" => "Up",
        "arrowdown" => "Down",
        "arrowleft" => "Left",
        "arrowright" => "Right",
        _ => key,
    };
    (xkb.to_string(), modifiers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_understood_in_the_spellings_agents_use() {
        use Modifier::*;
        for (name, key, modifiers) in [
            ("s", "s", vec![]),
            ("Ctrl+Shift+S", "S", vec![Ctrl, Shift]),
            ("ctrl+Enter", "Return", vec![Ctrl]),
            ("ctrl++", "+", vec![Ctrl]),
            ("+", "+", vec![]),
            ("Page_Up", "Page_Up", vec![]),
        ] {
            assert_eq!(parse_key(name), (key.to_string(), modifiers), "{name}");
        }
        let parsed: Vec<Modifier> = serde_json::from_str(r#"["Ctrl", "control", "SHIFT"]"#).unwrap();
        assert_eq!(parsed, [Ctrl, Ctrl, Shift]);
    }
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
    /// Double click an element, or a position when there is no `ref_id`.
    DoubleClick {
        #[serde(default)]
        ref_id: Option<String>,
        #[serde(default)]
        x: i32,
        #[serde(default)]
        y: i32,
    },
    /// Drag one element onto another.
    DragRef {
        from_ref: String,
        to_ref: String,
        #[serde(default)]
        button: MouseButton,
    },
    TypeText {
        #[serde(default)]
        ref_id: Option<String>,
        text: String,
        /// Whether to overwrite the contents. Without a choice, text that is submitted from a
        /// one-line field overwrites them and any other text is appended.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replace: Option<bool>,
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

pub fn validate_batch(actions: &[Action]) -> Result<(), ProtocolError> {
    if actions.len() > MAX_BATCH_ACTIONS {
        return Err(ProtocolError::InvalidAction(format!(
            "batch has {} actions, exceeding maximum {MAX_BATCH_ACTIONS}",
            actions.len()
        )));
    }
    let mut total_wait_ms: u64 = 0;
    for action in actions {
        action.validate()?;
        if let Action::WaitMs { ms } = action {
            total_wait_ms = total_wait_ms.saturating_add(*ms);
            if total_wait_ms > MAX_BATCH_WAIT_MS {
                return Err(ProtocolError::InvalidAction(format!(
                    "cumulative WaitMs ({total_wait_ms}ms) exceeds maximum {MAX_BATCH_WAIT_MS}ms"
                )));
            }
        }
    }
    Ok(())
}
