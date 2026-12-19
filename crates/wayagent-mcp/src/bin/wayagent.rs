use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use wayagent_mcp::WayagentClient;
use wayagent_proto::{Action, ClientMessage, PortalReply, SnapshotRegion, WaitCondition};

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
        #[arg(long, default_value = "full")]
        mode: String,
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
        /// JSON WaitCondition object
        condition_json: String,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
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
            let (region, grid_overlay) = match mode.as_str() {
                "dirty" => (SnapshotRegion::DirtyOnly, false),
                "grid" => (SnapshotRegion::Full, true),
                _ => (SnapshotRegion::Full, false),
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
            let condition: WaitCondition = serde_json::from_str(&condition_json)?;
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
    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}
