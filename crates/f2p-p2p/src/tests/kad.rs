use std::time::Duration;

use libp2p::PeerId;

use crate::dht::refresh::{common_prefix_len, liveness_threshold};

// ---------------------------------------------------------------------------
// The liveness threshold:
//
//   log(1/K) / log(1 - alpha/K) * RefreshInterval   when alpha < K
//   RefreshInterval                                  otherwise
// ---------------------------------------------------------------------------

#[test]
fn liveness_threshold_matches_expected_formula() {
    let refresh = Duration::from_secs(600);
    // (alpha, K, refresh) → expected multiplier, computed from the formula.
    let cases: &[(usize, usize, f64)] = &[
        (10, 20, 4.321_928_1), // public DHT: 10/20 → 2593.2 s of a 600 s refresh
        (4, 10, 4.507_575_6),  // private network: 4/10 → 4056.8 s of a 900 s refresh
        (0, 20, 1.0),          // alpha == 0 → the formula is skipped (guard)
        (20, 20, 1.0),         // alpha == K → RefreshInterval
        (25, 20, 1.0),         // alpha > K  → RefreshInterval
        (1, 20, 58.403_974_8), // alpha == 1, the extreme end of the formula
    ];
    for &(alpha, k, expected) in cases {
        let got = liveness_threshold(alpha, k, refresh);
        let want = refresh.mul_f64(expected);
        let diff = got.abs_diff(want);
        assert!(
            diff <= Duration::from_millis(1),
            "alpha={alpha} K={k}: got {got:?}, want ~{want:?}"
        );
    }
}

#[test]
fn liveness_threshold_is_never_shorter_than_one_refresh() {
    // The `expected` column above is derived from the formula; this pins the
    // invariant every real configuration must satisfy, and catches a sign or
    // ratio flip in the log arithmetic (`alpha > 1` shrinks the multiplier).
    let refresh = Duration::from_secs(900);
    for alpha in 1..=30 {
        let got = liveness_threshold(alpha, 20, refresh);
        assert!(
            got >= refresh || alpha > 20,
            "alpha={alpha} produced {got:?}, shorter than the refresh interval"
        );
    }
}

// ---------------------------------------------------------------------------
// Zero-prefix-length semantics, reachable here through `CommonPrefixLen`.
// ---------------------------------------------------------------------------

#[test]
fn common_prefix_len_matches_expected() {
    // (a, b, expected CPL in bits)
    let cases: &[(Vec<u8>, Vec<u8>, usize)] = &[
        (vec![0x00], vec![0x00], 8),
        (vec![0x00], vec![0x80], 0),
        (vec![0x00], vec![0x40], 1),
        (vec![0x00], vec![0x01], 7),
        (vec![0xff], vec![0xff], 8),
        // 0xff ^ 0x7f == 0x80: the very first bit already differs.
        (vec![0xff], vec![0x7f], 0),
        // Crosses the byte boundary: the first byte matches, then 3 zeros.
        (vec![0x00, 0x00], vec![0x00, 0x10], 11),
        // Identical 32-byte keys: the whole key matches.
        (vec![0xab; 32], vec![0xab; 32], 256),
        // First byte differs in its last bit: 7 leading zeros.
        (vec![0x00; 4], vec![0x01, 0x00, 0x00, 0x00], 7),
    ];
    for (a, b, expected) in cases {
        assert_eq!(common_prefix_len(a, b), *expected, "CPL of {a:?} and {b:?}");
    }
}

#[test]
fn common_prefix_len_handles_unequal_lengths_as_expected() {
    // The function returns `len(id) * 8` after the shorter side runs out. The
    // caller always passes two SHA-256 digests, but a silent `zip` truncation
    // would report a CPL that ignores the tail, which is a different bucket
    // index.
    assert_eq!(common_prefix_len(&[0, 0], &[0, 0, 0]), 24);
    assert_eq!(common_prefix_len(&[0, 0, 0], &[0, 0]), 24);
    assert_eq!(common_prefix_len(&[], &[0, 0]), 16);
}

// ---------------------------------------------------------------------------
// The key generator behind `refreshCpl`.
//
// The returned value is a peer-ID *preimage*: both ends of a lookup hash it
// with SHA-256 (`ConvertKey`), so the CPL that matters is the one of
// `sha256(result)` against the local key. The preimage is
// `[0x12, 0x20, <4 random bytes>, 0 …]` with a prefix chosen from a 65 536-entry
// table; this pins the property that table exists to provide.
// ---------------------------------------------------------------------------

#[test]
fn gen_rand_peer_id_lands_in_the_target_cpl() {
    use sha2::{Digest, Sha256};

    // A fixed local key keeps the expected value computable from the formula:
    // the first `cpl` bits are the local key's, bit `cpl` is flipped, the rest
    // up to bit 15 is random.
    //
    // Each case costs a search of ~2^16 hashes (the table generator's own
    // average), so the test samples the range instead of enumerating it.
    let local: [u8; 32] = Sha256::digest(PeerId::random().to_bytes()).into();
    for target in [0usize, 1, 7, 8, 15] {
        let preimage = libp2p::kad::gen_rand_peer_id_with_cpl(&local, target, rand::rng())
            .expect("CPL within the cap must yield a preimage");
        assert_eq!(preimage.len(), 34, "32-byte multihash plus 2-byte length");
        assert_eq!(
            &preimage[..2],
            &[0x12, 32],
            "SHA2-256 multihash with length 32"
        );
        let hashed: [u8; 32] = Sha256::digest(&preimage).into();
        assert_eq!(
            crate::dht::refresh::common_prefix_len(&local, &hashed),
            target,
            "target CPL {target}"
        );
    }
    // Above the maximum representable prefix there is no preimage.
    assert!(libp2p::kad::gen_rand_peer_id_with_cpl(&local, 16, rand::rng()).is_none());
}

/// The key-prefix table is generated by scanning `i` upward from 0 and
/// recording the first `i` whose `SHA-256([0x12, 0x20, be32(i), 0…])` starts
/// with the 16-bit prefix. The vendored table must match that construction
/// exactly, or the refresh key differs byte for byte.
#[test]
fn key_prefix_map_is_generated_table() {
    use sha2::{Digest, Sha256};

    // The table maps every one of the 65 536 prefixes to the first suffix
    // that hashes to it. Two prefixes sharing a suffix would mean the
    // generator's `found` bookkeeping broke, and a missing prefix would leave
    // a CPL with no key at all.
    let mut seen = std::collections::HashSet::new();
    for (prefix, key) in libp2p::kad::key_prefix_map().iter().enumerate() {
        assert!(
            seen.insert(*key),
            "suffix {key} used twice; second time at prefix {prefix}"
        );
        // Each entry must actually hash to its own index.
        let mut preimage = [0u8; 34];
        preimage[0] = 0x12;
        preimage[1] = 32;
        preimage[2..6].copy_from_slice(&key.to_be_bytes());
        let digest = Sha256::digest(preimage);
        assert_eq!(
            u16::from_be_bytes([digest[0], digest[1]]) as usize,
            prefix,
            "table entry {prefix} = {key} does not hash to its own prefix"
        );
    }

    // Spot values: the first four entries (and the four suffixes checked
    // above), plus the largest suffix the scan ever needed.
    let expected: &[(usize, u32)] = &[
        (0, 77591),
        (1, 94053),
        (2, 60620),
        (3, 45849),
        (65535, 246200),
    ];
    for (prefix, key) in expected {
        assert_eq!(libp2p::kad::key_prefix_map()[*prefix], *key);
    }
}
