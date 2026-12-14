//! Identity generation and decoding.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use libp2p_identity::{Keypair, PeerId};

use crate::error::{Error, Result};

/// A newly generated ed25519 identity in the file's representation.
#[derive(Clone, PartialEq, Eq)]
pub struct GeneratedIdentity {
    pub private_key: String,
    pub peer_id: String,
}

impl std::fmt::Debug for GeneratedIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedIdentity")
            .field("private_key", &"<redacted>")
            .field("peer_id", &self.peer_id)
            .finish()
    }
}

impl GeneratedIdentity {
    pub fn generate() -> Result<Self> {
        let keypair = Keypair::generate_ed25519();
        let encoded = keypair
            .to_protobuf_encoding()
            .map_err(|error| Error::PrivateKey(error.to_string()))?;
        Ok(Self {
            private_key: STANDARD.encode(encoded),
            peer_id: keypair.public().to_peer_id().to_string(),
        })
    }
}

/// Decodes the base64 private key stored in `identity.private_key`.
pub fn decode_keypair(encoded: &str) -> Result<Keypair> {
    if encoded.is_empty() {
        return Err(Error::MissingPrivateKey);
    }
    let bytes = STANDARD.decode(encoded)?;
    Keypair::from_protobuf_encoding(&bytes).map_err(|error| Error::PrivateKey(error.to_string()))
}

pub(crate) fn peer_id_of(keypair: &Keypair) -> PeerId {
    keypair.public().to_peer_id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_decodes_back_to_the_same_peer_id() {
        let generated = GeneratedIdentity::generate().unwrap();
        let keypair = decode_keypair(&generated.private_key).unwrap();
        assert_eq!(keypair.public().to_peer_id().to_string(), generated.peer_id);
        let parsed: PeerId = generated.peer_id.parse().unwrap();
        assert_eq!(parsed, keypair.public().to_peer_id());
    }

    #[test]
    fn rejects_missing_and_malformed_keys() {
        assert!(matches!(decode_keypair(""), Err(Error::MissingPrivateKey)));
        assert!(matches!(
            decode_keypair("not base64!"),
            Err(Error::Base64(_))
        ));
        let bytes = STANDARD.encode(b"not a protobuf key");
        assert!(matches!(decode_keypair(&bytes), Err(Error::PrivateKey(_))));
    }
}
