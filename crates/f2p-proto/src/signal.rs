//! Hole-punch signaling exchanged over the `/holepunch` stream.
//!
//! The messages are fixed-size binary values. Signaling usually rides a relay
//! circuit, whose per-direction budget is small and charged per byte, so the
//! format deliberately avoids text encoding and length prefixes.
//!
//! All integers are big-endian:
//!
//! ```text
//! msg1 (initiator -> responder), 16 bytes
//!   0      type = 1
//!   1      initiator NAT type
//!   2..5   public IPv4
//!   6..7   public port
//!   8..9   socket-window base
//!   10..11 socket-window count
//!   12..15 transaction id
//!
//! msg2 (responder -> initiator), 30 bytes
//!   0      type = 2
//!   1      responder NAT type
//!   2..5   public IPv4
//!   6..7   public port
//!   8..9   socket-window base
//!   10..11 socket-window count
//!   12     punch method
//!   13..28 16-byte session token
//!   29     error flag
//!
//! msg3 (responder -> initiator), 3 bytes
//!   0      type = 3
//!   1      error flag
//!   2      error code
//! ```

use std::net::Ipv4Addr;

use crate::error::{Error, Result};

pub const MSG1_LEN: usize = 16;
pub const MSG2_LEN: usize = 30;
pub const MSG3_LEN: usize = 3;
pub const SESSION_TOKEN_LEN: usize = 16;

/// A peer may not advertise a window larger than this. Without the cap a
/// malicious peer could ask us to sweep tens of thousands of ports per round.
pub const MAX_SIGNAL_WINDOW: u16 = 4096;

const TYPE_NAT_INFO: u8 = 1;
const TYPE_SERVER_REPLY: u8 = 2;
const TYPE_PUNCH_READY: u8 = 3;

/// Error code carried by msg3.
pub const PUNCH_ERROR_NONE: u8 = 0;
pub const PUNCH_ERROR_START: u8 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NatType {
    #[default]
    Unknown = 0,
    Open = 1,
    Cone = 2,
    SymmetricEasyInc = 3,
    SymmetricEasyDec = 4,
    SymmetricHard = 5,
}

impl NatType {
    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Unknown),
            1 => Some(Self::Open),
            2 => Some(Self::Cone),
            3 => Some(Self::SymmetricEasyInc),
            4 => Some(Self::SymmetricEasyDec),
            5 => Some(Self::SymmetricHard),
            _ => None,
        }
    }

    pub fn is_cone(self) -> bool {
        matches!(self, Self::Open | Self::Cone)
    }

    pub fn is_symmetric(self) -> bool {
        matches!(
            self,
            Self::SymmetricEasyInc | Self::SymmetricEasyDec | Self::SymmetricHard
        )
    }

    pub fn is_easy_symmetric(self) -> bool {
        matches!(self, Self::SymmetricEasyInc | Self::SymmetricEasyDec)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PunchMethod {
    #[default]
    None = 0,
    ConeToCone = 1,
    SymToCone = 2,
    EasySymToEasySym = 3,
}

impl PunchMethod {
    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::ConeToCone),
            2 => Some(Self::SymToCone),
            3 => Some(Self::EasySymToEasySym),
            _ => None,
        }
    }
}

/// Chooses the strategy from the two NAT types. The first argument is the
/// initiator (the client), the second is the responder (the server).
pub fn determine_punch_method(initiator: NatType, responder: NatType) -> PunchMethod {
    if initiator == NatType::Unknown || responder == NatType::Unknown {
        return PunchMethod::None;
    }
    if initiator == NatType::Open || responder == NatType::Open {
        return PunchMethod::None;
    }
    if initiator.is_cone() && responder.is_cone() {
        return PunchMethod::ConeToCone;
    }
    if initiator.is_symmetric() && responder.is_cone() {
        return PunchMethod::SymToCone;
    }
    if initiator.is_cone() && responder.is_symmetric() {
        return PunchMethod::SymToCone;
    }
    if initiator.is_easy_symmetric() && responder.is_easy_symmetric() {
        return PunchMethod::EasySymToEasySym;
    }
    PunchMethod::None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortWindow {
    pub base: u16,
    pub count: u16,
}

impl PortWindow {
    pub const NONE: Self = Self { base: 0, count: 0 };

    pub fn is_none(self) -> bool {
        self.count == 0
    }

    fn is_valid(self) -> bool {
        self.count == 0
            || (self.base != 0 && self.base as u32 + self.count as u32 - 1 <= u16::MAX as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NatEndpoint {
    pub nat_type: NatType,
    pub public_ip: Ipv4Addr,
    pub public_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NatInfoMessage {
    pub endpoint: NatEndpoint,
    pub window: PortWindow,
    pub tid: u32,
}

impl NatInfoMessage {
    pub fn encode(&self) -> [u8; MSG1_LEN] {
        let mut out = [0u8; MSG1_LEN];
        out[0] = TYPE_NAT_INFO;
        out[1] = self.endpoint.nat_type as u8;
        out[2..6].copy_from_slice(&self.endpoint.public_ip.octets());
        out[6..8].copy_from_slice(&self.endpoint.public_port.to_be_bytes());
        out[8..10].copy_from_slice(&self.window.base.to_be_bytes());
        out[10..12].copy_from_slice(&self.window.count.to_be_bytes());
        out[12..16].copy_from_slice(&self.tid.to_be_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != MSG1_LEN {
            return Err(Error::InvalidSignal("msg1 must be 16 bytes"));
        }
        if bytes[0] != TYPE_NAT_INFO {
            return Err(Error::InvalidSignal("msg1 has the wrong type byte"));
        }
        let nat_type = NatType::from_byte(bytes[1])
            .ok_or(Error::InvalidSignal("msg1 has an unknown NAT type"))?;
        let window = PortWindow {
            base: u16::from_be_bytes([bytes[8], bytes[9]]),
            count: u16::from_be_bytes([bytes[10], bytes[11]]).min(MAX_SIGNAL_WINDOW),
        };
        if !window.is_valid() {
            return Err(Error::InvalidSignal("msg1 window is out of range"));
        }
        Ok(Self {
            endpoint: NatEndpoint {
                nat_type,
                public_ip: Ipv4Addr::new(bytes[2], bytes[3], bytes[4], bytes[5]),
                public_port: u16::from_be_bytes([bytes[6], bytes[7]]),
            },
            window,
            tid: u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerReply {
    pub endpoint: NatEndpoint,
    pub window: PortWindow,
    pub method: PunchMethod,
    pub token: [u8; SESSION_TOKEN_LEN],
    pub error: bool,
}

impl ServerReply {
    pub fn encode(&self) -> [u8; MSG2_LEN] {
        let mut out = [0u8; MSG2_LEN];
        out[0] = TYPE_SERVER_REPLY;
        out[1] = self.endpoint.nat_type as u8;
        out[2..6].copy_from_slice(&self.endpoint.public_ip.octets());
        out[6..8].copy_from_slice(&self.endpoint.public_port.to_be_bytes());
        out[8..10].copy_from_slice(&self.window.base.to_be_bytes());
        out[10..12].copy_from_slice(&self.window.count.to_be_bytes());
        out[12] = self.method as u8;
        out[13..29].copy_from_slice(&self.token);
        out[29] = u8::from(self.error);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != MSG2_LEN {
            return Err(Error::InvalidSignal("msg2 must be 30 bytes"));
        }
        if bytes[0] != TYPE_SERVER_REPLY {
            return Err(Error::InvalidSignal("msg2 has the wrong type byte"));
        }
        let nat_type = NatType::from_byte(bytes[1])
            .ok_or(Error::InvalidSignal("msg2 has an unknown NAT type"))?;
        let method = PunchMethod::from_byte(bytes[12])
            .ok_or(Error::InvalidSignal("msg2 has an unknown punch method"))?;
        let mut token = [0u8; SESSION_TOKEN_LEN];
        token.copy_from_slice(&bytes[13..29]);
        let window = PortWindow {
            base: u16::from_be_bytes([bytes[8], bytes[9]]),
            count: u16::from_be_bytes([bytes[10], bytes[11]]).min(MAX_SIGNAL_WINDOW),
        };
        if !window.is_valid() {
            return Err(Error::InvalidSignal("msg2 window is out of range"));
        }
        Ok(Self {
            endpoint: NatEndpoint {
                nat_type,
                public_ip: Ipv4Addr::new(bytes[2], bytes[3], bytes[4], bytes[5]),
                public_port: u16::from_be_bytes([bytes[6], bytes[7]]),
            },
            window,
            method,
            token,
            error: bytes[29] != 0,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PunchReady {
    pub error: bool,
    pub code: u8,
}

impl PunchReady {
    pub fn encode(&self) -> [u8; MSG3_LEN] {
        [
            TYPE_PUNCH_READY,
            u8::from(self.error),
            if self.error { self.code } else { 0 },
        ]
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != MSG3_LEN {
            return Err(Error::InvalidSignal("msg3 must be 3 bytes"));
        }
        if bytes[0] != TYPE_PUNCH_READY {
            return Err(Error::InvalidSignal("msg3 has the wrong type byte"));
        }
        Ok(Self {
            error: bytes[1] != 0,
            code: bytes[2],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg1_matches_the_wire_layout() {
        let message = NatInfoMessage {
            endpoint: NatEndpoint {
                nat_type: NatType::Cone,
                public_ip: Ipv4Addr::new(203, 0, 113, 9),
                public_port: 40_000,
            },
            window: PortWindow {
                base: 50_000,
                count: 25,
            },
            tid: 0x0102_0304,
        };
        let encoded = message.encode();
        assert_eq!(
            encoded,
            [
                0x01, 0x02, 0xcb, 0x00, 0x71, 0x09, 0x9c, 0x40, 0xc3, 0x50, 0x00, 0x19, 0x01, 0x02,
                0x03, 0x04,
            ]
        );
        assert_eq!(NatInfoMessage::decode(&encoded).unwrap(), message);
    }

    #[test]
    fn msg2_carries_the_method_and_token() {
        let mut token = [0u8; SESSION_TOKEN_LEN];
        for (index, byte) in token.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let message = ServerReply {
            endpoint: NatEndpoint {
                nat_type: NatType::SymmetricHard,
                public_ip: Ipv4Addr::new(198, 51, 100, 7),
                public_port: 12_345,
            },
            window: PortWindow::NONE,
            method: PunchMethod::SymToCone,
            token,
            error: false,
        };
        let encoded = message.encode();
        assert_eq!(encoded.len(), MSG2_LEN);
        assert_eq!(encoded[0], 2);
        assert_eq!(encoded[12], PunchMethod::SymToCone as u8);
        assert_eq!(encoded[29], 0);
        assert_eq!(ServerReply::decode(&encoded).unwrap(), message);
    }

    #[test]
    fn msg3_reports_start_failure() {
        let message = PunchReady {
            error: true,
            code: PUNCH_ERROR_START,
        };
        assert_eq!(message.encode(), [3, 1, 1]);
        assert_eq!(PunchReady::decode(&[3, 1, 1]).unwrap(), message);
    }

    #[test]
    fn a_peer_window_is_capped_on_decode() {
        let mut bytes = NatInfoMessage {
            endpoint: NatEndpoint {
                nat_type: NatType::SymmetricEasyInc,
                public_ip: Ipv4Addr::LOCALHOST,
                public_port: 1000,
            },
            window: PortWindow {
                base: 2000,
                count: 1,
            },
            tid: 7,
        }
        .encode();
        bytes[10..12].copy_from_slice(&60_000u16.to_be_bytes());
        assert_eq!(
            NatInfoMessage::decode(&bytes).unwrap().window.count,
            MAX_SIGNAL_WINDOW
        );
    }

    #[test]
    fn a_zero_base_window_is_rejected() {
        let mut bytes = NatInfoMessage {
            endpoint: NatEndpoint {
                nat_type: NatType::SymmetricEasyInc,
                public_ip: Ipv4Addr::LOCALHOST,
                public_port: 1000,
            },
            window: PortWindow {
                base: 2000,
                count: 1,
            },
            tid: 7,
        }
        .encode();
        bytes[8..10].copy_from_slice(&0u16.to_be_bytes());
        assert!(NatInfoMessage::decode(&bytes).is_err());
    }

    #[test]
    fn rejects_wrong_lengths_and_type_bytes() {
        assert!(NatInfoMessage::decode(&[1; 15]).is_err());
        let mut bytes = [0u8; MSG1_LEN];
        bytes[0] = 2;
        assert!(NatInfoMessage::decode(&bytes).is_err());

        let mut bytes = [0u8; MSG2_LEN];
        bytes[0] = 2;
        bytes[1] = 9; // unknown NAT type
        assert!(ServerReply::decode(&bytes).is_err());
        bytes[1] = 2;
        bytes[12] = 9; // unknown method
        assert!(ServerReply::decode(&bytes).is_err());
    }

    #[test]
    fn method_selection_covers_the_nat_combinations() {
        use NatType::*;
        assert_eq!(determine_punch_method(Cone, Cone), PunchMethod::ConeToCone);
        assert_eq!(
            determine_punch_method(SymmetricEasyInc, Cone),
            PunchMethod::SymToCone
        );
        assert_eq!(
            determine_punch_method(Cone, SymmetricHard),
            PunchMethod::SymToCone
        );
        assert_eq!(
            determine_punch_method(SymmetricEasyDec, SymmetricEasyInc),
            PunchMethod::EasySymToEasySym
        );
        assert_eq!(
            determine_punch_method(SymmetricHard, SymmetricHard),
            PunchMethod::None
        );
        assert_eq!(determine_punch_method(Open, Cone), PunchMethod::None);
        assert_eq!(determine_punch_method(Unknown, Cone), PunchMethod::None);
    }
}
