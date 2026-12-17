use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::info;
use wayagent_launcher::{append_chromium_flags, IsolatedSession, SessionOptions};

#[derive(Debug, Parser)]
#[command(name = "wayagent-launcher", about = "Isolated session bootstrapper for wayagent")]
struct Args {
    /// Verify isolated D-Bus & AT-SPI2 startup and exit cleanly with zero orphans.
    #[arg(long)]
    dry_run: bool,

    /// Persistent profile directory for XDG_CONFIG_HOME and XDG_DATA_HOME.
    #[arg(long)]
    profile_dir: Option<PathBuf>,

    /// Explicit XDG_RUNTIME_DIR (otherwise a fresh 0700 directory is created).
    #[arg(long)]
    runtime_dir: Option<PathBuf>,

    /// Wayland display socket name.
    #[arg(long, default_value = "wayagent-0")]
    wayland_display: String,

    /// Enable XWayland support.
    #[arg(long)]
    enable_xwayland: bool,

    /// Command to run inside the isolated session (defaults to wayagentd when not --dry-run).
    #[arg(trailing_var_arg = true)]
    cmd: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let opts = SessionOptions {
        runtime_dir: args.runtime_dir,
        profile_dir: args.profile_dir,
        wayland_display: args.wayland_display,
        enable_xwayland: args.enable_xwayland,
        start_atspi: true,
    };

    let mut session = IsolatedSession::start(opts).await?;

    if args.dry_run {
        println!(
            "XDG_RUNTIME_DIR={}",
            session.env_config.xdg_runtime_dir.display()
        );
        println!(
            "DBUS_SESSION_BUS_ADDRESS={}",
            session.env_config.dbus_session_bus_address
        );
        if let Some(ref atspi) = session.env_config.at_spi_bus_address {
            println!("AT_SPI_BUS_ADDRESS={atspi}");
        }
        info!("dry-run verification succeeded; shutting down isolated session");
        session.shutdown();
        return Ok(());
    }

    let raw_cmd = if args.cmd.is_empty() {
        vec!["wayagentd".to_string()]
    } else {
        args.cmd
    };
    let final_cmd = append_chromium_flags(&raw_cmd);
    let mut command = Command::new(&final_cmd[0]);
    command.args(&final_cmd[1..]);
    command.env_remove("DISPLAY");
    for (k, v) in session.env_map() {
        command.env(k, v);
    }

    let mut child = command
        .spawn()
        .with_context(|| format!("spawn {}", final_cmd[0]))?;

    tokio::select! {
        status = tokio::task::spawn_blocking(move || child.wait()) => {
            let status = status??;
            session.shutdown();
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        _ = tokio::signal::ctrl_c() => {
            info!("received SIGINT; tearing down isolated session");
            session.shutdown();
        }
    }

    Ok(())
}
