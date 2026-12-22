pub mod a11y;
pub mod actions;
pub mod error;
pub mod events;
pub mod framing;
pub mod messages;

pub use a11y::{A11yNode, A11yTree, Rect, WindowInfo};
pub use actions::{parse_key, 
    validate_batch, Action, Modifier, MouseButton, MAX_BATCH_ACTIONS, MAX_BATCH_WAIT_MS,
    MAX_SETTLE_WAIT_MS, MAX_TAKEOVER_TIMEOUT_S, MAX_WAIT_FOR_MS, MAX_WAIT_MS,
};
pub use error::{ErrorCode, ProtocolError, WireError};
pub use events::{EventFilter, PortalRequestKind, ServerEvent};
pub use framing::{
    decode_frame, encode_frame, ImageFormat, ImagePayload, ImageTransfer, MAX_FRAME_LEN,
    MAX_MEMFD_LEN,
};
pub use messages::{
    ClientMessage, PortalReply, ServerResponse, SnapshotMode, SnapshotRegion, WaitCondition,
};
