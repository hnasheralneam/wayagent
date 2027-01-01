use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use wayagent_mcp::WayagentClient;
use wayagent_proto::{
    Action, ClientMessage, PortalReply, ServerResponse, SnapshotRegion, WaitCondition,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliSnapshotMode {
    Full,
    Dirty,
    Grid,
}

#[derive(Debug, Parser)]
#[command(name = "wayagent", about = "WayAgent CLI")]
struct Cli {
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    cmd: TopCommand,
}

#[derive(Debug, Subcommand)]
enum TopCommand {
    /// Direct control commands over wayagent.sock
    Ctl {
        #[command(subcommand)]
        sub: CtlCommand,
    },
}

#[derive(Debug, Subcommand)]
enum CtlCommand {
    State {
        #[arg(long)]
        window_id: Option<String>,
        #[arg(long)]
        bboxes: bool,
    },
    Launch {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    Snapshot {
        window_id: String,
        #[arg(long, value_enum, default_value_t = CliSnapshotMode::Full)]
        mode: CliSnapshotMode,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    Act {
        window_id: String,
        expected_rev: u64,
        /// JSON array of Action objects
        actions_json: String,
        #[arg(long)]
        wait_settle_ms: Option<u64>,
        #[arg(long)]
        dirty_crop: bool,
    },
    Wait {
        /// JSON WaitCondition object; an optional "timeout_ms" sibling is accepted
        condition_json: String,
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    PortalRespond {
        request_id: String,
        #[arg(long)]
        cancel: bool,
        paths: Vec<String>,
    },
    Takeover {
        window_id: String,
        #[arg(long, default_value = "Human intervention requested")]
        reason: String,
        #[arg(long, default_value_t = 300)]
        timeout_s: u64,
    },
    CancelTakeover {
        session_id: String,
    },
}

fn parse_wait_condition(input: &str) -> Result<(WaitCondition, Option<u64>)> {
    const EXPECTED_SHAPE: &str = "flat {\"condition\":\"portal_request\"} or nested {\"condition\":{\"condition\":\"portal_request\"}} (an optional \"timeout_ms\" sibling is accepted)";

    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| anyhow::anyhow!("invalid wait condition JSON: {e}"))?;

    // An optional top-level "timeout_ms" sibling is accepted in both shapes; the
    // explicit --timeout-ms flag wins over it, and it wins over the 5000 ms default.
    let mut timeout_ms = None;
    let value = match value.as_object() {
        Some(obj) if obj.contains_key("timeout_ms") => {
            let mut obj = obj.clone();
            let raw = obj.remove("timeout_ms").unwrap();
            timeout_ms = Some(raw.as_u64().ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid wait condition: \"timeout_ms\" must be a non-negative integer"
                )
            })?);
            serde_json::Value::Object(obj)
        }
        _ => value,
    };

    let condition = match value.as_object() {
        Some(obj) if obj.len() == 1 && obj.get("condition").is_some_and(|v| v.is_object()) => {
            obj.get("condition").cloned().unwrap()
        }
        Some(obj) if obj.get("condition").is_some_and(|v| v.is_object()) => {
            return Err(anyhow::anyhow!(
                "invalid wait condition: unexpected sibling keys alongside nested 'condition' wrapper; expected {EXPECTED_SHAPE}"
            ));
        }
        _ => value,
    };

    let condition = serde_json::from_value(condition).map_err(|e| {
        anyhow::anyhow!("invalid wait condition; expected {EXPECTED_SHAPE}: {e}")
    })?;
    Ok((condition, timeout_ms))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let client = match cli.socket {
        Some(p) => WayagentClient::new(p),
        None => WayagentClient::from_env()?,
    };

    let TopCommand::Ctl { sub } = cli.cmd;
    let (msg, out_file) = match sub {
        CtlCommand::State { window_id, bboxes } => (
            ClientMessage::GetState {
                window_id,
                include_bboxes: bboxes,
            },
            None,
        ),
        CtlCommand::Launch { cmd } => (
            ClientMessage::LaunchApp {
                cmd,
                env: BTreeMap::new(),
            },
            None,
        ),
        CtlCommand::Snapshot {
            window_id,
            mode,
            out,
        } => {
            let (region, grid_overlay) = match mode {
                CliSnapshotMode::Dirty => (SnapshotRegion::DirtyOnly, false),
                CliSnapshotMode::Grid => (SnapshotRegion::Full, true),
                CliSnapshotMode::Full => (SnapshotRegion::Full, false),
            };
            (
                ClientMessage::Snapshot {
                    window_id,
                    region,
                    grid_overlay,
                },
                out,
            )
        }
        CtlCommand::Act {
            window_id,
            expected_rev,
            actions_json,
            wait_settle_ms,
            dirty_crop,
        } => {
            let actions: Vec<Action> = serde_json::from_str(&actions_json)?;
            (
                ClientMessage::ExecuteBatch {
                    expected_rev,
                    window_id,
                    actions,
                    wait_settle_ms,
                    return_dirty_crop: dirty_crop,
                },
                None,
            )
        }
        CtlCommand::Wait {
            condition_json,
            timeout_ms,
        } => {
            let (condition, json_timeout_ms) = parse_wait_condition(&condition_json)?;
            let timeout_ms = timeout_ms.or(json_timeout_ms).unwrap_or(5000);
            (
                ClientMessage::WaitFor {
                    condition,
                    timeout_ms,
                },
                None,
            )
        }
        CtlCommand::PortalRespond {
            request_id,
            cancel,
            paths,
        } => {
            if !cancel && paths.is_empty() {
                anyhow::bail!(
                    "portal-respond needs at least one path to accept the request, or --cancel to dismiss it"
                );
            }
            let result = if cancel {
                PortalReply::Cancel
            } else {
                PortalReply::Accept { paths }
            };
            (ClientMessage::RespondPortal { request_id, result }, None)
        }
        CtlCommand::Takeover {
            window_id,
            reason,
            timeout_s,
        } => (
            ClientMessage::RequestTakeover {
                window_id,
                reason,
                timeout_s,
            },
            None,
        ),
        CtlCommand::CancelTakeover { session_id } => (ClientMessage::CancelTakeover { session_id }, None),
    };

    let (resp, img_bytes) = client.call(msg).await?;
    if let (Some(path), Some(bytes)) = (out_file, img_bytes) {
        std::fs::write(&path, &bytes)?;
    }
    let rendered = serde_json::to_string_pretty(&resp)?;
    match &resp {
        // Server-side errors go to stderr with a non-zero exit so scripts and
        // `set -e` can detect them; successful answers stay on stdout.
        ServerResponse::Error { .. } => {
            eprintln!("{rendered}");
            std::process::exit(1);
        }
        _ => {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            if let Err(err) = writeln!(stdout, "{rendered}").and_then(|()| stdout.flush()) {
                if err.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(err.into());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_wait_condition;
    use wayagent_proto::WaitCondition;

    #[test]
    fn wait_condition_accepts_flat_shape() {
        assert_eq!(
            parse_wait_condition(r#"{"condition":"portal_request"}"#).unwrap(),
            (WaitCondition::PortalRequest, None)
        );
    }

    #[test]
    fn wait_condition_accepts_nested_shape() {
        assert_eq!(
            parse_wait_condition(r#"{"condition":{"condition":"portal_request"}}"#).unwrap(),
            (WaitCondition::PortalRequest, None)
        );
    }

    #[test]
    fn wait_condition_accepts_timeout_ms_sibling_in_both_shapes() {
        let settled = WaitCondition::Settled {
            window_id: "w1".to_string(),
            quiet_ms: None,
        };
        assert_eq!(
            parse_wait_condition(
                r#"{"condition":"settled","window_id":"w1","timeout_ms":3000}"#
            )
            .unwrap(),
            (settled.clone(), Some(3000))
        );
        assert_eq!(
            parse_wait_condition(
                r#"{"condition":{"condition":"settled","window_id":"w1"},"timeout_ms":3000}"#
            )
            .unwrap(),
            (settled, Some(3000))
        );
    }

    #[test]
    fn wait_condition_rejects_invalid_and_extra_wrapper_keys() {
        assert!(parse_wait_condition("not-json").is_err());
        assert!(parse_wait_condition(r#"{"condition":"unknown_variant"}"#).is_err());
        assert!(parse_wait_condition(r#"{"condition":"settled"}"#).is_err());
        assert!(
            parse_wait_condition(r#"{"condition":"portal_request","timeout_ms":"soon"}"#)
                .is_err()
        );
        assert!(
            parse_wait_condition(
                r#"{"condition":{"condition":"portal_request"},"timeout_ms":5000,"extra":1}"#
            )
            .is_err()
        );
    }
}
