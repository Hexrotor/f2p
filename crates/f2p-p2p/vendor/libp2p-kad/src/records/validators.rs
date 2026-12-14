//! go's default record validators, as far as they can be reproduced here.
//!
//! go's `Defaults` install an empty `record.NamespacedValidator`
//! (`go-libp2p-kad-dht/internal/config/config.go:149-150`), and
//! `ApplyFallbacks` fills in the two namespaces unless the caller replaced the
//! validator (`:125-142`):
//!
//! ```go
//! nsval["pk"] = record.PublicKeyValidator{}
//! nsval["ipns"] = ipns.Validator{KeyBook: h.Peerstore()}
//! ```
//!
//! A PUT_VALUE for a key in any **other** namespace is rejected:
//! `NamespacedValidator.Validate` returns `ErrInvalidRecordType` when the
//! namespace has no validator (`go-libp2p-record@v0.3.1/validator.go:53-60`),
//! and `NamespacedValidator.Select` does the same (`:62-72`). `SplitKey`
//! (`util.go:9-21`) is what decides the namespace: a key must start with `/`
//! and contain a second `/` after at least one character.
//!
//! Only `/pk` and `/ipns` are implemented. `/ipns` lives in `super::ipns`,
//! ported from `boxo@v0.43.0/ipns`: a protobuf whose `Data` field is DAG-CBOR,
//! with a V2 signature over the CBOR bytes and a validity/sequence comparison
//! for `Select` (`ipns/validation.go:33-83`, `:220-256`).
//!
//! A PUT_VALUE for a key in any namespace go does not register must be
//! rejected: accepting an unverified record lets a stranger poison the store.

use libp2p_core::multihash::Multihash;
use libp2p_identity::PeerId;

/// go: `ErrInvalidRecordType` (`go-libp2p-record@v0.3.1/validator.go:8-10`).
pub const ERR_INVALID_RECORD_TYPE: &str = "invalid record keytype";

/// go's `SplitKey` (`go-libp2p-record@v0.3.1/util.go:9-21`):
/// `(namespace, rest)` for a key shaped `/ns/...`.
pub fn split_key(key: &[u8]) -> Option<(&[u8], &[u8])> {
    if key.is_empty() || key[0] != b'/' {
        return None;
    }
    let rest = &key[1..];
    let i = rest.iter().position(|b| *b == b'/')?;
    // `if i <= 0 { return ErrInvalidRecordType }` — an empty namespace is
    // rejected, and so is a key with no separator at all.
    if i == 0 {
        return None;
    }
    Some((&rest[..i], &rest[i + 1..]))
}

/// go's `record.PublicKeyValidator.Validate`
/// (`go-libp2p-record@v0.3.1/pubkey.go:20-46`).
pub fn validate_public_key(key: &[u8], value: &[u8]) -> Result<(), String> {
    let (ns, hash) = split_key(key).ok_or_else(|| ERR_INVALID_RECORD_TYPE.to_string())?;
    if ns != b"pk" {
        return Err("namespace not 'pk'".to_string());
    }
    // `mh.Cast(keyhash)`: the remainder must itself be a valid multihash.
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

/// go's `NamespacedValidator.Validate` for the default namespaces
/// (`go-libp2p-record@v0.3.1/validator.go:53-60`, wired by
/// `internal/config/config.go:128-140`).
///
/// `None` is go's `ErrInvalidRecordType`: no validator is registered for the
/// namespace, so the record is not storable.
pub fn validate(key: &[u8], value: &[u8]) -> Result<(), String> {
    match split_key(key) {
        Some((b"pk", _)) => validate_public_key(key, value),
        Some((b"ipns", _)) => super::ipns::validate(key, value),
        _ => Err(ERR_INVALID_RECORD_TYPE.to_string()),
    }
}

/// go's `NamespacedValidator.Select` (`go-libp2p-record@v0.3.1/validator.go:62-72`).
///
/// Returns the index of the preferred value in `vals`, which go's
/// `ValueStore.Put` uses to reject a worse record (`records/value_store.go:145-152`).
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
    fn split_key_matches_go() {
        let cases: &[(&[u8], Option<(&[u8], &[u8])>)] = &[
            (b"/pk/abc", Some((b"pk", b"abc"))),
            (b"/ipns/xyz", Some((b"ipns", b"xyz"))),
            // No leading slash (`util.go:10-12`).
            (b"pk/abc", None),
            (b"", None),
            // No second separator (`util.go:16-19`).
            (b"/pk", None),
            (b"/", None),
            // `i <= 0`: an empty namespace is rejected (`util.go:17-19`).
            (b"//abc", None),
        ];
        for (i, (key, expected)) in cases.iter().enumerate() {
            assert_eq!(split_key(key), *expected, "case {i}");
        }
    }

    #[test]
    fn public_key_validator_matches_go() {
        let (key, value) = peer_key();

        // The correctly filed public key passes.
        assert!(validate(&key, &value).is_ok());

        // The value must decode as a libp2p public key (`pubkey.go:34-37`).
        assert!(validate(&key, b"not a key").is_err());

        // The key's multihash must equal `PeerIdFromPublicKey(pk)`
        // (`pubkey.go:38-44`). A different peer's hash fails.
        let other = libp2p_identity::Keypair::generate_ed25519();
        let other_id = PeerId::from_public_key(&other.public());
        let mut wrong = b"/pk/".to_vec();
        wrong.extend_from_slice(&other_id.to_bytes());
        assert!(validate(&wrong, &value).is_err());

        // The remainder must be a valid multihash (`pubkey.go:29-32`).
        assert!(validate(b"/pk/not-a-multihash", &value).is_err());

        // Default namespaces (`config.go:128-140`): any other namespace is
        // `ErrInvalidRecordType` (`validator.go:55-58`).
        let mut other_ns = b"/other/".to_vec();
        other_ns.extend_from_slice(&key[b"/pk/".len()..]);
        assert_eq!(
            validate(&other_ns, &value).unwrap_err(),
            ERR_INVALID_RECORD_TYPE
        );

        // `/ipns` is registered in go (`config.go:128-140`) and ported in
        // `super::ipns`; a `/ipns` key carrying a non-IPNS value must still be
        // rejected, not fall through to a different namespace's rule.
        let mut ipns = b"/ipns/".to_vec();
        ipns.extend_from_slice(&key[b"/pk/".len()..]);
        assert!(validate(&ipns, &value).is_err());
    }
}
