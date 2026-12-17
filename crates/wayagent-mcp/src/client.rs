use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{encode_frame, ClientMessage, ServerResponse};

#[derive(Debug, Clone)]
pub struct WayagentClient {
    socket_path: PathBuf,
}

impl WayagentClient {
    pub fn new(socket_path: impl AsRef<Path>) -> Self {
        Self {
            socket_path: socket_path.as_ref().to_path_buf(),
        }
    }

    pub fn from_env() -> Result<Self> {
        if let Ok(explicit) = std::env::var("WAYAGENT_SOCKET") {
            return Ok(Self::new(explicit));
        }
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
            .context("neither WAYAGENT_SOCKET nor XDG_RUNTIME_DIR is set")?;
        Ok(Self::new(PathBuf::from(runtime_dir).join("wayagent.sock")))
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Perform a single request/response RPC over wayagent.sock, returning any attached memfd image bytes.
    pub async fn call(&self, msg: ClientMessage) -> Result<(ServerResponse, Option<Vec<u8>>)> {
        let path = self.socket_path.clone();
        tokio::task::spawn_blocking(move || {
            let stream = UnixStream::connect(&path)
                .with_context(|| format!("connect to {}", path.display()))?;
            let frame = encode_frame(&msg)?;
            memfd_ipc::send_frame_with_fd(stream.as_raw_fd(), &frame, None)?;
            let (payload, fd) = memfd_ipc::recv_frame_with_fd(stream.as_raw_fd())?;
            let resp: ServerResponse = serde_json::from_slice(&payload)?;
            let img_bytes = match fd {
                Some(f) => Some(memfd_ipc::read_memfd(f, 0)?),
                None => None,
            };
            Ok((resp, img_bytes))
        })
        .await?
    }
}
