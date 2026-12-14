//! NAT-PMP protocol client.
//!
//! The wire format is RFC 6886: a 12-byte request to UDP port 5351 on the
//! default gateway, answered by a variable-length reply whose opcode is the
//! request's opcode with the high bit set.
//!
//! The retry schedule is not RFC 6886's: nine attempts with the deadline
//! doubling from 250 ms, capped at `250ms << 8`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

/// The NAT-PMP UDP port.
pub const PORT: u16 = 5351;
/// Number of send attempts.
const TRIES: u32 = 9;
/// Initial retry delay in milliseconds.
const INITIAL_MS: u64 = 250;

/// The reply to an external-address request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExternalAddress {
    pub seconds_since_start_of_epoch: u32,
    pub address: Ipv4Addr,
}

/// The reply to an add-port-mapping request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingResult {
    pub seconds_since_start_of_epoch: u32,
    pub internal_port: u16,
    pub mapped_external_port: u16,
    pub lifetime_seconds: u32,
}

/// Why an RPC failed. The caller only distinguishes "the router answered
/// with an error" from "the router never answered" for logging, so the
/// messages matter more than the shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The router never answered within the retry schedule.
    Timeout,
    /// The underlying socket failed.
    Io(String),
    /// The router answered with an unexpected size, version, result code, or
    /// opcode.
    Protocol(String),
    /// A protocol, port, or lifetime argument was out of range.
    Invalid(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Timeout => write!(f, "Timed out trying to contact gateway"),
            Error::Io(e) | Error::Protocol(e) | Error::Invalid(e) => write!(f, "{e}"),
        }
    }
}

/// Validate a reply's header and size, extracted so it can be tested without
/// a socket.
pub fn check_response(msg_opcode: u8, result_size: usize, result: &[u8]) -> Result<(), Error> {
    if result.len() < 4 {
        return Err(Error::Protocol(format!(
            "unexpected result size {}, expected {}",
            result.len(),
            result_size
        )));
    }
    if result[0] != 0 {
        if result[0] == 2 {
            return Err(Error::Protocol(
                "unknown protocol version 2 (server responded with PCP / Port Control Protocol)"
                    .to_string(),
            ));
        }
        return Err(Error::Protocol(format!(
            "unknown protocol version {}",
            result[0]
        )));
    }
    let result_code = u16::from_be_bytes([result[2], result[3]]);
    if result_code != 0 {
        let desc = match result_code {
            1 => "Unsupported Version",
            2 => "Not Authorized/Refused",
            3 => "Network Failure (box has no DHCP lease or external IP)",
            4 => "Out of resources",
            5 => "Unsupported opcode",
            _ => "",
        };
        return Err(Error::Protocol(if desc.is_empty() {
            format!("Non-zero result code {result_code}")
        } else {
            format!("Non-zero result code {result_code} ({desc})")
        }));
    }
    let expected_op = msg_opcode | 0x80;
    if result[1] != expected_op {
        return Err(Error::Protocol(format!(
            "Unexpected opcode {}. Expected {}",
            result[1], expected_op
        )));
    }
    if result.len() != result_size {
        return Err(Error::Protocol(format!(
            "unexpected result size {}, expected {}",
            result.len(),
            result_size
        )));
    }
    Ok(())
}

/// A gateway address plus the total timeout for one RPC. `None` means "use
/// the built-in try schedule to exhaustion".
#[derive(Debug, Clone)]
pub struct Client {
    gateway: IpAddr,
    timeout: Option<Duration>,
}

impl Client {
    /// Create a client.
    pub fn new(gateway: IpAddr, timeout: Option<Duration>) -> Self {
        Self { gateway, timeout }
    }

    /// Request the external address: a 2-byte request, a 12-byte reply.
    pub async fn get_external_address(&self) -> Result<ExternalAddress, Error> {
        let msg = [0u8, 0u8];
        let response = self.rpc(&msg, 12).await?;
        Ok(ExternalAddress {
            seconds_since_start_of_epoch: read_u32(&response[4..8]),
            address: Ipv4Addr::new(response[8], response[9], response[10], response[11]),
        })
    }

    /// Request a port mapping. `lifetime` is in seconds; `0` deletes the
    /// mapping.
    pub async fn add_port_mapping(
        &self,
        protocol: &str,
        internal_port: i32,
        requested_external_port: i32,
        lifetime: i32,
    ) -> Result<MappingResult, Error> {
        let opcode = match protocol {
            "udp" => 1u8,
            "tcp" => 2u8,
            other => return Err(Error::Invalid(format!("unknown protocol {other}"))),
        };
        if !(0..=65535).contains(&internal_port) {
            return Err(Error::Invalid(format!(
                "internalPort {internal_port} out of range (0-65535)"
            )));
        }
        if !(0..=65535).contains(&requested_external_port) {
            return Err(Error::Invalid(format!(
                "requestedExternalPort {requested_external_port} out of range (0-65535)"
            )));
        }
        if lifetime < 0 {
            return Err(Error::Invalid(format!(
                "lifetime {lifetime} out of range (0-4294967295 seconds)"
            )));
        }
        let mut msg = [0u8; 12];
        msg[0] = 0;
        msg[1] = opcode;
        msg[4..6].copy_from_slice(&(internal_port as u16).to_be_bytes());
        msg[6..8].copy_from_slice(&(requested_external_port as u16).to_be_bytes());
        msg[8..12].copy_from_slice(&(lifetime as u32).to_be_bytes());
        let response = self.rpc(&msg, 16).await?;
        Ok(MappingResult {
            seconds_since_start_of_epoch: read_u32(&response[4..8]),
            internal_port: u16::from_be_bytes([response[8], response[9]]),
            mapped_external_port: u16::from_be_bytes([response[10], response[11]]),
            lifetime_seconds: read_u32(&response[12..16]),
        })
    }

    /// One RPC: send, then validate the reply.
    async fn rpc(&self, msg: &[u8], result_size: usize) -> Result<Vec<u8>, Error> {
        let response = self.call(msg).await?;
        check_response(msg[1], result_size, &response)?;
        Ok(response)
    }

    /// One send per attempt, each with a deadline of `250ms << tries` capped
    /// at `250ms << 8`, all bounded by the client's total timeout when there
    /// is one. A reply from any other host is ignored without burning an
    /// attempt; `UdpSocket::connect` gives that filter at the socket level.
    async fn call(&self, msg: &[u8]) -> Result<Vec<u8>, Error> {
        let server = SocketAddr::new(self.gateway, PORT);
        let bind: SocketAddr = if self.gateway.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            "[::]:0".parse().expect("valid unspecified v6")
        };
        let socket = tokio::net::UdpSocket::bind(bind)
            .await
            .map_err(|e| Error::Io(e.to_string()))?;
        socket
            .connect(server)
            .await
            .map_err(|e| Error::Io(e.to_string()))?;

        let final_timeout = self.timeout.map(|t| Instant::now() + t);
        let mut tries: u32 = 0;
        let mut result = [0u8; 16];
        loop {
            // The loop runs until the total timeout (when set) or until the
            // try budget is spent.
            let keep_going = match final_timeout {
                Some(deadline) => Instant::now() < deadline,
                None => tries < TRIES,
            };
            if !keep_going {
                break;
            }
            let shift = tries.min(8);
            let mut next_deadline = Instant::now() + Duration::from_millis(INITIAL_MS << shift);
            if let Some(deadline) = final_timeout {
                next_deadline = next_deadline.min(deadline);
            }
            let wait = next_deadline.saturating_duration_since(Instant::now());
            socket
                .send(msg)
                .await
                .map_err(|e| Error::Io(e.to_string()))?;
            match tokio::time::timeout(wait, socket.recv(&mut result)).await {
                Ok(Ok(n)) => return Ok(result[..n].to_vec()),
                Ok(Err(e)) => return Err(Error::Io(e.to_string())),
                Err(_elapsed) => tries += 1,
            }
        }
        Err(Error::Timeout)
    }
}

fn read_u32(buf: &[u8]) -> u32 {
    u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_response_matches_expected() {
        // Table mirrors the reply-validation rules.
        struct Case {
            opcode: u8,
            size: usize,
            reply: Vec<u8>,
            ok: bool,
        }
        let ok_reply = |op: u8, len: usize| {
            let mut v = vec![0u8; len];
            v[1] = op | 0x80;
            v
        };
        let cases = vec![
            Case {
                opcode: 0,
                size: 12,
                reply: ok_reply(0, 12),
                ok: true,
            },
            Case {
                opcode: 2,
                size: 16,
                reply: ok_reply(2, 16),
                ok: true,
            },
            // shorter than the 4-byte header
            Case {
                opcode: 0,
                size: 12,
                reply: vec![0, 0, 0],
                ok: false,
            },
            // PCP version byte
            Case {
                opcode: 0,
                size: 12,
                reply: {
                    let mut v = ok_reply(0, 12);
                    v[0] = 2;
                    v
                },
                ok: false,
            },
            // unknown version
            Case {
                opcode: 0,
                size: 12,
                reply: {
                    let mut v = ok_reply(0, 12);
                    v[0] = 7;
                    v
                },
                ok: false,
            },
            // result code 2 "Not Authorized/Refused"
            Case {
                opcode: 0,
                size: 12,
                reply: {
                    let mut v = ok_reply(0, 12);
                    v[2..4].copy_from_slice(&2u16.to_be_bytes());
                    v
                },
                ok: false,
            },
            // result code 42, no description
            Case {
                opcode: 0,
                size: 12,
                reply: {
                    let mut v = ok_reply(0, 12);
                    v[2..4].copy_from_slice(&42u16.to_be_bytes());
                    v
                },
                ok: false,
            },
            // wrong opcode
            Case {
                opcode: 0,
                size: 12,
                reply: ok_reply(2, 12),
                ok: false,
            },
            // right opcode, wrong length
            Case {
                opcode: 0,
                size: 16,
                reply: ok_reply(0, 12),
                ok: false,
            },
        ];
        for c in cases {
            let got = check_response(c.opcode, c.size, &c.reply);
            assert_eq!(
                got.is_ok(),
                c.ok,
                "opcode={} size={} reply={:?} got={:?}",
                c.opcode,
                c.size,
                c.reply,
                got
            );
        }
    }

    #[test]
    fn check_response_error_texts_match_expected() {
        let mut v = vec![0u8; 12];
        v[1] = 0x80;
        v[2..4].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(
            check_response(0, 12, &v).unwrap_err(),
            Error::Protocol("Non-zero result code 1 (Unsupported Version)".into())
        );

        let mut v = vec![2u8; 12];
        v[0] = 2;
        assert_eq!(
            check_response(0, 12, &v).unwrap_err(),
            Error::Protocol(
                "unknown protocol version 2 (server responded with PCP / Port Control Protocol)"
                    .into()
            )
        );
    }

    #[test]
    fn add_port_mapping_rejects_out_of_range_arguments() {
        let c = Client::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)), None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (proto, internal, external, lifetime) in [
            ("sctp", 80, 80, 60),
            ("tcp", -1, 80, 60),
            ("tcp", 65536, 80, 60),
            ("tcp", 80, -1, 60),
            ("tcp", 80, 65536, 60),
            ("tcp", 80, 80, -1),
        ] {
            let err = rt
                .block_on(c.add_port_mapping(proto, internal, external, lifetime))
                .unwrap_err();
            assert!(
                matches!(err, Error::Invalid(_)),
                "{proto} {internal} {external} {lifetime}: {err:?}"
            );
        }
    }
}
