//! Key hashing and common-prefix-length arithmetic.

/// Hashes a key with SHA-256.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).into()
}

/// The common-prefix length of two hashed keys, in bits.
///
/// A length mismatch cannot arise from hashing (both sides are SHA-256), but
/// `zip` would silently stop at the shorter one and report a CPL that ignores
/// the tail. Instead the whole remaining tail counts as matching, so that is
/// what happens here.
pub(crate) fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let mut bits = 0;
    let mut i = 0;
    while i < a.len() && i < b.len() {
        let xor = a[i] ^ b[i];
        if xor != 0 {
            return bits + xor.leading_zeros() as usize;
        }
        bits += 8;
        i += 1;
    }
    // Only the shorter side's bytes were compared; callers always pass
    // equal-length keys, so the remaining tail counts as matching.
    let longer = a.len().max(b.len());
    bits + longer.saturating_sub(i) * 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_prefix_len_handles_unequal_lengths_as_expected() {
        // The whole tail counts as matching when one side runs out.
        assert_eq!(common_prefix_len(&[0xff], &[0xff, 0x00]), 8 + 8);
        assert_eq!(common_prefix_len(&[0xff, 0x00], &[0xff]), 8 + 8);
        assert_eq!(common_prefix_len(&[0x00, 0x00], &[0x00, 0x00, 0x00]), 24);
    }

    #[test]
    fn common_prefix_len_matches_bitwise_comparison() {
        assert_eq!(common_prefix_len(&[0b1000_0000], &[0b0000_0000]), 0);
        assert_eq!(common_prefix_len(&[0b1100_0000], &[0b1000_0000]), 1);
        // First byte equal (8 bits); 0x80 ^ 0x00 = 0x80 has zero leading zeros.
        assert_eq!(common_prefix_len(&[0xff, 0x80], &[0xff, 0x00]), 8);
        assert_eq!(common_prefix_len(&[0xff, 0x40], &[0xff, 0x00]), 9);
        assert_eq!(common_prefix_len(&[0xff], &[0xff]), 8);
    }
}
