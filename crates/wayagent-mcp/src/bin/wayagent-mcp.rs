use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use wayagent_mcp::mcp::{run_stdio, run_streamable_http, HttpMcpConfig};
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

    /// Bearer token required for Streamable HTTP requests (falls back to WAYAGENT_MCP_TOKEN env,
    /// or generates an ephemeral 256-bit token printed to stderr on loopback).
    #[arg(long)]
    auth_token: Option<String>,

    /// Allow binding Streamable HTTP to a non-loopback address (requires --auth-token).
    #[arg(long, default_value_t = false)]
    allow_remote: bool,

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
        Transport::Http => {
            let auth_token = args
                .auth_token
                .or_else(|| std::env::var("WAYAGENT_MCP_TOKEN").ok());
            run_streamable_http(
                client,
                HttpMcpConfig {
                    bind: args.bind,
                    auth_token,
                    allow_remote: args.allow_remote,
                },
            )
            .await
        }
    }
}
