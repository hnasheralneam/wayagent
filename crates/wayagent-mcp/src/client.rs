use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use wayagent_proto::framing::memfd_ipc;
use wayagent_proto::{
    encode_frame, ClientMessage, ImagePayload, ImageTransfer, ServerResponse, MAX_MEMFD_LEN,
};

#[derive(Debug, Clone)]
pub struct WayagentClient {
    socket_path: PathBuf,
}

fn response_image_payload(resp: &ServerResponse) -> Option<&ImagePayload> {
    match resp {
        ServerResponse::SnapshotResult { image, .. } => Some(image),
        ServerResponse::BatchResult { dirty_crop, .. } => dirty_crop.as_ref(),
        _ => None,
    }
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

    /// Perform a single request/response RPC over wayagent.sock, returning any attached
    /// memfd or inline base64 image bytes.
    pub async fn call(&self, msg: ClientMessage) -> Result<(ServerResponse, Option<Vec<u8>>)> {
        let path = self.socket_path.clone();
        tokio::task::spawn_blocking(move || {
            let stream = UnixStream::connect(&path)
                .with_context(|| format!("connect to {}", path.display()))?;
            let frame = encode_frame(&msg)?;
            memfd_ipc::send_frame_with_fd(stream.as_raw_fd(), &frame, None)?;
            let (payload, fd) = memfd_ipc::recv_frame_with_fd(stream.as_raw_fd())?;
            let resp: ServerResponse = serde_json::from_slice(&payload)?;
            let img_bytes = match (response_image_payload(&resp), fd) {
                (Some(img), maybe_fd) => match img.transfer {
                    ImageTransfer::Memfd => {
                        let f = maybe_fd.ok_or_else(|| {
                            anyhow!("server specified memfd image transfer without attaching an fd")
                        })?;
                        Some(memfd_ipc::read_memfd(f, img.byte_len)?)
                    }
                    ImageTransfer::Base64 => {
                        let bytes = img.decode_base64()?;
                        if bytes.len() > MAX_MEMFD_LEN {
                            return Err(anyhow!(
                                "decoded base64 image ({} bytes) exceeds maximum {MAX_MEMFD_LEN}",
                                bytes.len()
                            ));
                        }
                        Some(bytes)
                    }
                },
                (None, Some(f)) => Some(memfd_ipc::read_memfd(f, 0)?),
                (None, None) => None,
            };
            Ok((resp, img_bytes))
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use wayagent_proto::{ImageFormat, SnapshotRegion};

    #[tokio::test]
    async fn client_decodes_base64_image_transfer() {
        let sock_path = PathBuf::from(format!(
            "/tmp/wayagent-b64-client-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let expected = b"\x89PNG\r\n\x1a\nfake-png-bytes".to_vec();
        let expected_clone = expected.clone();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let (_payload, _fd) = memfd_ipc::recv_frame_with_fd(stream.as_raw_fd()).unwrap();
            let resp = ServerResponse::SnapshotResult {
                state_rev: 2,
                window_id: "w1".into(),
                grid_applied: false,
                image: ImagePayload::from_bytes_base64(2, 2, ImageFormat::Png, &expected_clone),
            };
            let frame = encode_frame(&resp).unwrap();
            memfd_ipc::send_frame_with_fd(stream.as_raw_fd(), &frame, None).unwrap();
        });

        let client = WayagentClient::new(&sock_path);
        let (resp, img_bytes) = client
            .call(ClientMessage::Snapshot {
                window_id: "w1".into(),
                region: SnapshotRegion::Full,
                grid_overlay: false,
            })
            .await
            .unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);

        assert!(matches!(resp, ServerResponse::SnapshotResult { .. }));
        assert_eq!(img_bytes.as_deref(), Some(expected.as_slice()));
    }
}
