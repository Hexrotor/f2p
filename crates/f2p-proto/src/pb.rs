//! Protobuf messages carried inside the length-prefixed frames.
//!
//! The field numbers and enum values are part of the wire format. Renumbering
//! a field is a protocol change, not a refactor.

use std::collections::HashMap;

use prost::Message;

/// Message kinds exchanged on the control and data streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum MessageType {
    PasswordRequired = 0,
    AuthRequest = 1,
    AuthResponse = 2,
    ServiceRequest = 3,
    ServiceResponse = 4,
    ServerShutdown = 5,
    ClientShutdown = 6,
    Heartbeat = 7,
}

/// Failure reasons reported in a service response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration)]
#[repr(i32)]
pub enum ErrorCode {
    NoError = 0,
    ServiceNotFound = 1,
    ProtocolNotSupported = 2,
    ServiceDisabled = 3,
    InvalidPassword = 4,
    PasswordRequiredError = 5,
    AuthFailed = 6,
}

#[derive(Clone, PartialEq, Message)]
pub struct UnifiedMessage {
    #[prost(enumeration = "MessageType", tag = "1")]
    pub r#type: i32,
    #[prost(string, tag = "2")]
    pub password: String,
    #[prost(bool, tag = "3")]
    pub success: bool,
    #[prost(bool, tag = "4")]
    pub require_password: bool,
    #[prost(string, tag = "5")]
    pub service_name: String,
    #[prost(string, tag = "6")]
    pub protocol: String,
    #[prost(string, tag = "7")]
    pub service_password: String,
    #[prost(string, tag = "8")]
    pub message: String,
    #[prost(enumeration = "ErrorCode", tag = "9")]
    pub error_code: i32,
    #[prost(map = "string, string", tag = "10")]
    pub data: HashMap<String, String>,
    #[prost(uint32, tag = "11")]
    pub ttl_ms: u32,
}

impl UnifiedMessage {
    pub fn message_type(&self) -> Option<MessageType> {
        MessageType::try_from(self.r#type).ok()
    }

    pub fn error_kind(&self) -> Option<ErrorCode> {
        ErrorCode::try_from(self.error_code).ok()
    }

    pub fn with_type(message_type: MessageType) -> Self {
        Self {
            r#type: message_type as i32,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes produced by the protobuf encoder with `type=1`, `password="pw"`
    /// and `ttl_ms=30000`. The exact byte sequence is pinned so a field
    /// renumbering or a switch from `uint32` to another varint width fails
    /// loudly.
    const AUTH_REQUEST_BYTES: &[u8] = &[
        0x08, 0x01, // field 1, type = AUTH_REQUEST
        0x12, 0x02, b'p', b'w', // field 2, password
        0x58, 0xb0, 0xea, 0x01, // field 11, ttl_ms = 30000
    ];

    #[test]
    fn decodes_a_message_with_fields_in_wire_order() {
        let msg = UnifiedMessage::decode(AUTH_REQUEST_BYTES).unwrap();
        assert_eq!(msg.message_type(), Some(MessageType::AuthRequest));
        assert_eq!(msg.password, "pw");
        assert_eq!(msg.ttl_ms, 30_000);
        assert!(msg.data.is_empty());
        assert_eq!(msg.error_kind(), Some(ErrorCode::NoError));
    }

    #[test]
    fn decodes_service_response_data() {
        // field 3 success=true, field 5 service_name="ssh",
        // field 9 error_code=SERVICE_NOT_FOUND, field 10 map{"zstd":"true"}
        let bytes = [
            0x18, 0x01, // success
            0x2a, 0x03, b's', b's', b'h', // service_name
            0x48, 0x01, // error_code
            0x52, 0x0c, // field 10, map entry length 12
            0x0a, 0x04, b'z', b's', b't', b'd', // key
            0x12, 0x04, b't', b'r', b'u', b'e', // value
        ];
        let msg = UnifiedMessage::decode(bytes.as_slice()).unwrap();
        assert!(msg.success);
        assert_eq!(msg.service_name, "ssh");
        assert_eq!(msg.error_kind(), Some(ErrorCode::ServiceNotFound));
        assert_eq!(msg.data.get("zstd").map(String::as_str), Some("true"));
    }

    #[test]
    fn encodes_fields_in_ascending_tag_order() {
        let msg = UnifiedMessage {
            r#type: MessageType::AuthRequest as i32,
            password: "pw".into(),
            ttl_ms: 30_000,
            ..UnifiedMessage::default()
        };
        assert_eq!(msg.encode_to_vec(), AUTH_REQUEST_BYTES);
    }
}
