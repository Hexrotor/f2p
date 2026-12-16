//! The f2p-forward wire format (protocol base version `0.3.0`).
//!
//! This crate is deliberately transport-free: it turns messages into bytes and
//! bytes into messages. The only async I/O it performs is on already-open
//! streams (`frame`), and the zstd helpers operate on byte slices.

pub mod consts;
pub mod error;
pub mod frame;
pub mod pb;
pub mod signal;
pub mod zstd_frame;

pub use consts::{
    DEFAULT_TTL_MS, MAX_MESSAGE_SIZE, MAX_TTL_MS, MIN_TTL_MS, PROTOCOL_BASE, USER_AGENT,
    control_protocol, data_protocol, data_zstd_protocol, nat_protocol, signaling_protocol,
};
pub use error::{Error, Result};
pub use frame::{
    decode_message, encode_message, read_message, read_message_limited, write_message,
};
pub use pb::{ErrorCode, MessageType, UnifiedMessage};
