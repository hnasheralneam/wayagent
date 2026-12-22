use std::io::{Read, Write};

use base64::Engine;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::error::ProtocolError;

pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024; // 16 MiB
pub const MAX_MEMFD_LEN: usize = 64 * 1024 * 1024; // 64 MiB

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    Png,
    Webp,
}

impl ImageFormat {
    pub fn mime_type(&self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Webp => "image/webp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageTransfer {
    Memfd,
    Base64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePayload {
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    pub transfer: ImageTransfer,
    pub byte_len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_b64: Option<String>,
}

impl ImagePayload {
    pub fn from_bytes_base64(width: u32, height: u32, format: ImageFormat, bytes: &[u8]) -> Self {
        Self {
            width,
            height,
            format,
            transfer: ImageTransfer::Base64,
            byte_len: bytes.len(),
            data_b64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        }
    }

    pub fn memfd_header(width: u32, height: u32, format: ImageFormat, byte_len: usize) -> Self {
        Self {
            width,
            height,
            format,
            transfer: ImageTransfer::Memfd,
            byte_len,
            data_b64: None,
        }
    }

    pub fn decode_base64(&self) -> Result<Vec<u8>, ProtocolError> {
        let Some(ref b64) = self.data_b64 else {
            return Err(ProtocolError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "missing base64 image payload",
            )));
        };
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| ProtocolError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }
}

pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge(payload.len(), MAX_FRAME_LEN));
    }
    let len = payload.len() as u32;
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&payload);
    Ok(buf)
}

pub fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<(T, usize), ProtocolError> {
    if buf.len() < 4 {
        return Err(ProtocolError::TruncatedFrame {
            expected: 4,
            actual: buf.len(),
        });
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge(len, MAX_FRAME_LEN));
    }
    if buf.len() < 4 + len {
        return Err(ProtocolError::TruncatedFrame {
            expected: 4 + len,
            actual: buf.len(),
        });
    }
    let val = serde_json::from_slice(&buf[4..4 + len])?;
    Ok((val, 4 + len))
}

pub fn write_frame_sync<W: Write, T: Serialize>(w: &mut W, value: &T) -> Result<(), ProtocolError> {
    let frame = encode_frame(value)?;
    w.write_all(&frame)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame_sync<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<T, ProtocolError> {
    let mut hdr = [0u8; 4];
    r.read_exact(&mut hdr)?;
    let len = u32::from_be_bytes(hdr) as usize;
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge(len, MAX_FRAME_LEN));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(serde_json::from_slice(&payload)?)
}

#[cfg(target_os = "linux")]
pub mod memfd_ipc {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    use nix::fcntl::{fcntl, FcntlArg, SealFlag};
    use nix::sys::memfd::{memfd_create, MemFdCreateFlag};
    use nix::sys::socket::{
        recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags, UnixAddr,
    };

    use crate::error::ProtocolError;

    /// Create a sealed memfd containing `bytes`.
    pub fn create_sealed_memfd(name: &str, bytes: &[u8]) -> Result<OwnedFd, ProtocolError> {
        let cname = CString::new(name).unwrap_or_else(|_| CString::new("wayagent-img").unwrap());
        let fd = memfd_create(
            &cname,
            MemFdCreateFlag::MFD_CLOEXEC | MemFdCreateFlag::MFD_ALLOW_SEALING,
        )
        .map_err(|e| ProtocolError::Io(std::io::Error::from_raw_os_error(e as i32)))?;

        // Transfer ownership cleanly to File so error paths never double-close.
        let mut file = File::from(fd);
        file.write_all(bytes)?;
        file.seek(SeekFrom::Start(0))?;
        let fd: OwnedFd = file.into();

        let seals = SealFlag::F_SEAL_SHRINK
            | SealFlag::F_SEAL_GROW
            | SealFlag::F_SEAL_WRITE
            | SealFlag::F_SEAL_SEAL;
        fcntl(fd.as_raw_fd(), FcntlArg::F_ADD_SEALS(seals))
            .map_err(|e| ProtocolError::Io(std::io::Error::from_raw_os_error(e as i32)))?;
        Ok(fd)
    }

    /// Read bytes from a received memfd with a hard upper bound (`expected_len` if non-zero,
    /// otherwise `MAX_MEMFD_LEN`).
    pub fn read_memfd(fd: OwnedFd, expected_len: usize) -> Result<Vec<u8>, ProtocolError> {
        let max_len = if expected_len > 0 {
            if expected_len > super::MAX_MEMFD_LEN {
                return Err(ProtocolError::FrameTooLarge(
                    expected_len,
                    super::MAX_MEMFD_LEN,
                ));
            }
            expected_len
        } else {
            super::MAX_MEMFD_LEN
        };

        let mut file = File::from(fd);
        file.seek(SeekFrom::Start(0))?;
        let mut out = Vec::with_capacity(max_len.min(1024 * 1024));
        file.take((max_len as u64).saturating_add(1))
            .read_to_end(&mut out)?;
        if out.len() > max_len {
            return Err(ProtocolError::FrameTooLarge(out.len(), max_len));
        }
        Ok(out)
    }

    /// Perform a single `sendmsg` call with optional `SCM_RIGHTS` fd and `MSG_NOSIGNAL`.
    /// Suitable for both blocking and non-blocking sockets (preserves `WouldBlock`).
    pub fn send_chunk_with_fd(
        sock_fd: RawFd,
        buf: &[u8],
        attached_fd: Option<RawFd>,
    ) -> std::io::Result<usize> {
        let slice = [IoSlice::new(buf)];
        let res = if let Some(fd) = attached_fd {
            let fds = [fd];
            let cmsg = [ControlMessage::ScmRights(&fds)];
            sendmsg::<UnixAddr>(sock_fd, &slice, &cmsg, MsgFlags::MSG_NOSIGNAL, None)
        } else {
            sendmsg::<UnixAddr>(sock_fd, &slice, &[], MsgFlags::MSG_NOSIGNAL, None)
        };
        res.map_err(|e| std::io::Error::from_raw_os_error(e as i32))
    }

    /// Perform a single `recvmsg` call with `MSG_CMSG_CLOEXEC`, draining and closing any
    /// extra `SCM_RIGHTS` fds beyond the first captured into `received_fd`.
    /// Suitable for both blocking and non-blocking sockets (preserves `WouldBlock`).
    pub fn recv_chunk_with_fd(
        sock_fd: RawFd,
        buf: &mut [u8],
        received_fd: &mut Option<OwnedFd>,
    ) -> std::io::Result<usize> {
        let mut iov = [IoSliceMut::new(buf)];
        let mut cmsg_space = nix::cmsg_space!([RawFd; 4]);
        let msg = recvmsg::<UnixAddr>(
            sock_fd,
            &mut iov,
            Some(&mut cmsg_space),
            MsgFlags::MSG_CMSG_CLOEXEC,
        )
        .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;

        let cmsgs = msg
            .cmsgs()
            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
        for cmsg in cmsgs {
            if let ControlMessageOwned::ScmRights(fds) = cmsg {
                for fd in fds {
                    // Wrap every received fd immediately so extras are always closed on drop.
                    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                    if received_fd.is_none() {
                        *received_fd = Some(owned);
                    }
                }
            }
        }
        Ok(msg.bytes)
    }

    /// Send a single length-prefixed JSON frame along with an optional SCM_RIGHTS fd
    /// attached to the 4-byte length header.
    pub fn send_frame_with_fd(
        sock_fd: RawFd,
        frame: &[u8],
        attached_fd: Option<RawFd>,
    ) -> Result<(), ProtocolError> {
        if frame.len() < 4 {
            return Err(ProtocolError::TruncatedFrame {
                expected: 4,
                actual: frame.len(),
            });
        }
        let mut sent_header = 0usize;
        while sent_header < 4 {
            let fd_opt = if sent_header == 0 { attached_fd } else { None };
            let n = send_chunk_with_fd(sock_fd, &frame[sent_header..4], fd_opt)?;
            if n == 0 {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "socket closed during header send",
                )));
            }
            sent_header += n;
        }

        let mut offset = 4;
        while offset < frame.len() {
            let n = send_chunk_with_fd(sock_fd, &frame[offset..], None)?;
            if n == 0 {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "socket closed during payload send",
                )));
            }
            offset += n;
        }
        Ok(())
    }

    /// Receive a length-prefixed JSON frame and an optional SCM_RIGHTS fd attached
    /// to the 4-byte length header.
    pub fn recv_frame_with_fd(sock_fd: RawFd) -> Result<(Vec<u8>, Option<OwnedFd>), ProtocolError> {
        let mut hdr = [0u8; 4];
        let mut read_hdr = 0usize;
        let mut received_fd: Option<OwnedFd> = None;

        while read_hdr < 4 {
            let n = recv_chunk_with_fd(sock_fd, &mut hdr[read_hdr..], &mut received_fd)?;
            if n == 0 {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "peer closed socket",
                )));
            }
            read_hdr += n;
        }

        let len = u32::from_be_bytes(hdr) as usize;
        if len > super::MAX_FRAME_LEN {
            return Err(ProtocolError::FrameTooLarge(len, super::MAX_FRAME_LEN));
        }

        let mut payload = vec![0u8; len];
        let mut read_body = 0usize;
        while read_body < len {
            let n = recv_chunk_with_fd(sock_fd, &mut payload[read_body..], &mut received_fd)?;
            if n == 0 {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "peer closed socket mid-frame",
                )));
            }
            read_body += n;
        }
        Ok((payload, received_fd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{Action, MouseButton};
    use crate::error::WireError;
    use crate::messages::{ClientMessage, ServerResponse, SnapshotRegion};

    #[test]
    fn frame_round_trip() {
        let msg = ClientMessage::ExecuteBatch {
            expected_rev: 7,
            window_id: "w1".into(),
            actions: vec![
                Action::ClickPos {
                    x: 100,
                    y: 200,
                    button: MouseButton::Left,
                },
                Action::WaitMs { ms: 150 },
            ],
            wait_settle_ms: Some(100),
            return_dirty_crop: true,
        };
        let encoded = encode_frame(&msg).expect("encode");
        let (decoded, consumed): (ClientMessage, usize) = decode_frame(&encoded).expect("decode");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded, msg);
    }

    #[test]
    fn wait_ms_cap_enforced() {
        assert!(Action::WaitMs { ms: 10_000 }.validate().is_ok());
        assert!(Action::WaitMs { ms: 10_001 }.validate().is_err());
    }

    #[test]
    fn stale_state_error_serializes_cleanly() {
        let resp = ServerResponse::Error {
            error: WireError::stale_state(1, 2, Some("# rev=2".into())),
        };
        let raw = serde_json::to_string(&resp).unwrap();
        assert!(raw.contains("ERR_STALE_STATE"));
        let back: ServerResponse = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, resp);
    }

    #[test]
    fn snapshot_region_and_base64_payload() {
        let img = ImagePayload::from_bytes_base64(4, 4, ImageFormat::Png, b"hello-png");
        assert_eq!(img.decode_base64().unwrap(), b"hello-png");
        let msg = ClientMessage::Snapshot {
            window_id: "w1".into(),
            region: SnapshotRegion::DirtyOnly,
            grid_overlay: true,
        };
        let buf = encode_frame(&msg).unwrap();
        let (dec, _): (ClientMessage, usize) = decode_frame(&buf).unwrap();
        assert_eq!(dec, msg);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn memfd_scm_rights_round_trip() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (a, b) = UnixStream::pair().expect("socketpair");
        let raw_bytes = vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4, 5, 6];
        let memfd = memfd_ipc::create_sealed_memfd("test-img", &raw_bytes).expect("memfd");
        let resp = ServerResponse::SnapshotResult {
            state_rev: 9,
            window_id: "w1".into(),
            grid_applied: false,
            image: ImagePayload::memfd_header(2, 2, ImageFormat::Png, raw_bytes.len()),
        };
        let frame = encode_frame(&resp).expect("encode");
        memfd_ipc::send_frame_with_fd(a.as_raw_fd(), &frame, Some(memfd.as_raw_fd()))
            .expect("send");

        let (payload, fd) = memfd_ipc::recv_frame_with_fd(b.as_raw_fd()).expect("recv");
        let decoded: ServerResponse = serde_json::from_slice(&payload).expect("json");
        assert_eq!(decoded, resp);
        let rx_bytes = memfd_ipc::read_memfd(fd.expect("fd"), raw_bytes.len()).expect("read");
        assert_eq!(rx_bytes, raw_bytes);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_memfd_enforces_size_limit() {
        let data = vec![0xAB; 1024];
        let memfd = memfd_ipc::create_sealed_memfd("limit-test", &data).expect("memfd");
        let err = memfd_ipc::read_memfd(memfd, 512).unwrap_err();
        assert!(matches!(err, ProtocolError::FrameTooLarge(_, 512)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recv_frame_closes_extra_scm_rights_fds() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let count_fds = || std::fs::read_dir("/proc/self/fd").unwrap().count();
        let (a, b) = UnixStream::pair().expect("socketpair");
        let m1 = memfd_ipc::create_sealed_memfd("m1", b"one").unwrap();
        let m2 = memfd_ipc::create_sealed_memfd("m2", b"two").unwrap();
        let frame = encode_frame(&ServerResponse::Subscribed).unwrap();

        let before = count_fds();
        for _ in 0..32 {
            // Send split header where both chunks attach an SCM_RIGHTS fd.
            memfd_ipc::send_chunk_with_fd(a.as_raw_fd(), &frame[..2], Some(m1.as_raw_fd())).unwrap();
            memfd_ipc::send_chunk_with_fd(a.as_raw_fd(), &frame[2..4], Some(m2.as_raw_fd()))
                .unwrap();
            memfd_ipc::send_chunk_with_fd(a.as_raw_fd(), &frame[4..], None).unwrap();

            let (_payload, fd) = memfd_ipc::recv_frame_with_fd(b.as_raw_fd()).unwrap();
            assert!(fd.is_some());
        }
        let after = count_fds();
        assert!(
            after <= before + 4,
            "extra SCM_RIGHTS fds leaked: before={before}, after={after}"
        );
    }

    #[test]
    fn batch_validation_caps_count_and_wait() {
        use crate::actions::{validate_batch, MAX_BATCH_ACTIONS};

        let too_many = vec![
            Action::ClickPos {
                x: 1,
                y: 1,
                button: MouseButton::Left,
            };
            MAX_BATCH_ACTIONS + 1
        ];
        assert!(validate_batch(&too_many).is_err());

        let too_much_wait = vec![Action::WaitMs { ms: 2000 }; 16]; // 32_000 > 30_000
        assert!(validate_batch(&too_much_wait).is_err());

        let ok_wait = vec![Action::WaitMs { ms: 2000 }; 15]; // 30_000 == 30_000
        assert!(validate_batch(&ok_wait).is_ok());
    }
}
