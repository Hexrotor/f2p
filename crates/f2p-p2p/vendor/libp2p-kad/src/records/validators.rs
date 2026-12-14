//! Default record validators.
//!
//! The default validator registers two namespaces — `/pk` (public key) and
//! `/ipns` — when the caller does not supply its own validator. The `/pk`
//! namespace validates a protobuf-encoded public key, and `/ipns` validates
//! an IPNS record.
//!
//! A PUT_VALUE for a key in any **other** namespace is rejected:
//! validation returns `ERR_INVALID_RECORD_TYPE` when the namespace has no
//! validator, and selection does the same. `split_key` decides the namespace:
//! a key must start with `/` and contain a second `/` after at least one
//! character.
//!
//! `/ipns` lives in `super::ipns`: a protobuf whose `Data` field is DAG-CBOR,
//! with a V2 signature over the CBOR bytes and a validity/sequence comparison
//! for `select`.
//!
//! A PUT_VALUE for a key in any unregistered namespace must be rejected:
//! accepting an unverified record lets a stranger poison the store.

use libp2p_core::multihash::Multihash;
use libp2p_identity::PeerId;

/// Error returned for a key whose namespace has no validator.
pub const ERR_INVALID_RECORD_TYPE: &str = "invalid record keytype";

/// Splits a key shaped `/ns/...` into `(namespace, rest)`.
pub fn split_key(key: &[u8]) -> Option<(&[u8], &[u8])> {
    if key.is_empty() || key[0] != b'/' {
        return None;
    }
    let rest = &key[1..];
    let i = rest.iter().position(|b| *b == b'/')?;
    // An empty namespace is rejected, and so is a key with no separator.
    if i == 0 {
        return None;
    }
    Some((&rest[..i], &rest[i + 1..]))
}

/// Validates a value against a `/pk/<peer-id-multihash>` key.
pub fn validate_public_key(key: &[u8], value: &[u8]) -> Result<(), String> {
    let (ns, hash) = split_key(key).ok_or_else(|| ERR_INVALID_RECORD_TYPE.to_string())?;
    if ns != b"pk" {
        return Err("namespace not 'pk'".to_string());
    }
    // The key remainder must itself be a valid multihash.
    if Multihash::<64>::from_bytes(hash).is_err() {
        return Err("key did not contain valid multihash".to_string());
    }
    let pk = libp2p_identity::PublicKey::try_decode_protobuf(value)
        .map_err(|e| format!("decoding public key: {e}"))?;
    let id = PeerId::from_public_key(&pk);
    if hash != id.to_bytes().as_slice() {
        return Err("public key does not match storage key".to_string());
    }
    Ok(())
}

/// Validates a record value using the validator for its namespace.
///
/// An unknown namespace fails with `ERR_INVALID_RECORD_TYPE`, so the record
/// is not storable.
pub fn validate(key: &[u8], value: &[u8]) -> Result<(), String> {
    match split_key(key) {
        Some((b"pk", _)) => validate_public_key(key, value),
        Some((b"ipns", _)) => super::ipns::validate(key, value),
        _ => Err(ERR_INVALID_RECORD_TYPE.to_string()),
    }
}

/// Selects the preferred value in `vals` for a key's namespace.
///
/// Returns the index of the preferred value, which the record store uses to
/// reject a worse record.
pub fn select(key: &[u8], vals: &[&[u8]]) -> Result<usize, String> {
    super::ipns::select(key, vals)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer_key() -> (Vec<u8>, Vec<u8>) {
        let kp = libp2p_identity::Keypair::generate_ed25519();
        let pk = kp.public();
        let id = PeerId::from_public_key(&pk);
        let protobuf = pk.encode_protobuf();
        let mut key = b"/pk/".to_vec();
        key.extend_from_slice(&id.to_bytes());
        (key, protobuf)
    }

    #[test]
    fn split_key_matches_expected() {
        let cases: &[(&[u8], Option<(&[u8], &[u8])>)] = &[
            (b"/pk/abc", Some((b"pk", b"abc"))),
            (b"/ipns/xyz", Some((b"ipns", b"xyz"))),
            // No leading slash.
            (b"pk/abc", None),
            (b"", None),
            // No second separator.
            (b"/pk", None),
            (b"/", None),
            // An empty namespace is rejected.
            (b"//abc", None),
        ];
        for (i, (key, expected)) in cases.iter().enumerate() {
            assert_eq!(split_key(key), *expected, "case {i}");
        }
    }

    #[test]
    fn public_key_validator_matches_expected() {
        let (key, value) = peer_key();

        // The correctly filed public key passes.
        assert!(validate(&key, &value).is_ok());

        // The value must decode as a libp2p public key.
        assert!(validate(&key, b"not a key").is_err());

        // The key's multihash must equal the peer ID derived from the public
        // key. A different peer's hash fails.
        let other = libp2p_identity::Keypair::generate_ed25519();
        let other_id = PeerId::from_public_key(&other.public());
        let mut wrong = b"/pk/".to_vec();
        wrong.extend_from_slice(&other_id.to_bytes());
        assert!(validate(&wrong, &value).is_err());

        // The remainder must be a valid multihash.
        assert!(validate(b"/pk/not-a-multihash", &value).is_err());

        // Only the default namespaces are accepted; any other namespace is
        // ERR_INVALID_RECORD_TYPE.
        let mut other_ns = b"/other/".to_vec();
        other_ns.extend_from_slice(&key[b"/pk/".len()..]);
        assert_eq!(
            validate(&other_ns, &value).unwrap_err(),
            ERR_INVALID_RECORD_TYPE
        );

        // `/ipns` is handled by `super::ipns`; a `/ipns` key carrying a
        // non-IPNS value must still be rejected, not fall through to a
        // different namespace's rule.
        let mut ipns = b"/ipns/".to_vec();
        ipns.extend_from_slice(&key[b"/pk/".len()..]);
        assert!(validate(&ipns, &value).is_err());
    }
}
