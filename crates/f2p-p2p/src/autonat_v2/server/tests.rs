use super::*;

fn ma(s: &str) -> Multiaddr {
    s.parse().unwrap()
}

#[test]
fn amplification_policy_matches_expected() {
    // Same IP: no dial data needed.
    assert!(!amplification_attack_prevention(
        &ma("/ip4/1.2.3.4/tcp/4000"),
        &ma("/ip4/1.2.3.4/tcp/4001")
    ));
    // Different IP: dial data required.
    assert!(amplification_attack_prevention(
        &ma("/ip4/1.2.3.4/tcp/4000"),
        &ma("/ip4/5.6.7.8/tcp/4001")
    ));
    // A DNS dial address is not an IP, so data is always required.
    assert!(amplification_attack_prevention(
        &ma("/ip4/1.2.3.4/tcp/4000"),
        &ma("/dns4/example.com/tcp/4001")
    ));
}

#[test]
fn can_dial_matches_transport_support() {
    assert!(can_dial(&ma("/ip4/1.2.3.4/tcp/4001")));
    assert!(can_dial(&ma("/ip4/1.2.3.4/udp/4001/quic-v1")));
    assert!(can_dial(&ma("/dns4/example.com/tcp/4001")));
    assert!(!can_dial(&ma("/ip4/1.2.3.4/tcp/4001/ws")));
    assert!(!can_dial(&ma("/ip4/0.0.0.0/tcp/4001")));
    assert!(!can_dial(&ma("/ip6/fe80::1/tcp/4001")));
    assert!(!can_dial(&ma("/ip4/1.2.3.4/tcp/4001/p2p-circuit")));
    // The link-local filter covers link-local multicast too, and skips a
    // leading /ip6zone. Link-local multicast is `ff?2::`, so `ff02::` and
    // `ff12::` are link-local but `ff05::` (site-local scope) is not.
    assert!(!can_dial(&ma("/ip6/ff02::1/tcp/4001")));
    assert!(!can_dial(&ma("/ip6/ff12::1/tcp/4001")));
    assert!(can_dial(&ma("/ip6/ff05::1/tcp/4001")));
    assert!(!can_dial(&ma("/ip6zone/eth0/ip6/fe80::1/tcp/4001")));
    assert!(can_dial(&ma("/ip6zone/eth0/ip6/2001:db8::1/tcp/4001")));
    // QUIC dials only `/ip{4,6}/udp/quic-v1`; draft-29 `/quic` has no
    // transport on the dial-back swarm.
    assert!(!can_dial(&ma("/ip4/1.2.3.4/udp/4001/quic")));
    assert!(can_dial(&ma("/ip4/1.2.3.4/udp/4001/quic-v1")));
}

#[test]
fn to_ip_skips_ip6zone_as_expected() {
    // A leading `/ip6zone` is skipped and the first IP found is returned.
    assert_eq!(
        to_ip(&ma("/ip6zone/eth0/ip6/2001:db8::1/tcp/4001")),
        Some("2001:db8::1".parse().unwrap())
    );
    assert_eq!(
        to_ip(&ma("/ip4/1.2.3.4/tcp/4001")),
        Some("1.2.3.4".parse().unwrap())
    );
    // A non-IP first component yields `None`, even after a zone.
    assert_eq!(to_ip(&ma("/dns4/example.com/tcp/4001")), None);
    assert_eq!(to_ip(&ma("/ip6zone/eth0/dns4/example.com/tcp/4001")), None);
    // A zoned address of the same IP is no longer forced into dial data:
    // the comparison uses the extracted IP, which ignores the zone.
    assert!(!amplification_attack_prevention(
        &ma("/ip6zone/eth0/ip6/2001:db8::1/tcp/4000"),
        &ma("/ip6/2001:db8::1/tcp/4001")
    ));
}

#[test]
fn dial_data_byte_counting_matches_expected() {
    // A 4000-byte DialDataResponse frame, encoded exactly as the client
    // sends it.
    let msg = Message {
        msg: Some(proto::message::Msg::DialDataResponse(
            proto::DialDataResponse {
                data: vec![0u8; 4000],
            },
        )),
    };
    let body = prost::Message::encode_to_vec(&msg);
    let mut bytes_len = body.len() as i64;
    bytes_len -= 2;
    if bytes_len > 127 {
        bytes_len -= 1;
    }
    bytes_len -= 2;
    if bytes_len > 127 {
        bytes_len -= 1;
    }
    assert_eq!(bytes_len, 4000);
}
