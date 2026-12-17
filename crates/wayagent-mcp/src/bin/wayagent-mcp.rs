use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use wayagent_mcp::mcp::{run_stdio, run_streamable_http};
use wayagent_mcp::WayagentClient;

#[derive(Debug, Clone, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

#[derive(Debug, Parser)]
#[command(name = "wayagent-mcp", about = "Thin 7-tool MCP adapter for wayagentd")]
struct Args {
    #[arg(long, value_enum, default_value = "stdio")]
    transport: Transport,

    #[arg(long, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,

    #[arg(long)]
    socket: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    let args = Args::parse();
    let client = match args.socket {
        Some(path) => WayagentClient::new(path),
        None => WayagentClient::from_env()?,
    };

    match args.transport {
        Transport::Stdio => run_stdio(client).await,
        Transport::Http => run_streamable_http(client, args.bind).await,
    }
}
