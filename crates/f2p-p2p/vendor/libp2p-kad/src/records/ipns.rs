//! The default `/ipns` record validator.
//!
//! Validation parses the routing key into a name, unmarshals the protobuf
//! record, obtains the public key (embedded in the record, or extracted from
//! the name), and verifies the record against it.
//!
//! There is no peerstore-backed key book to supply a public key when the
//! record does not embed one. Ed25519 is the case that matters for IPNS: its
//! key is inlined in the IPNS name itself, so extraction from the name
//! succeeds without a key book. Keys that are *not* inlined (RSA, ECDSA)
//! require the key book; without one, extraction fails as a missing public
//! key.
//!
//! Verification order is: size, then SignatureV2, then Data, then the
//! signature over `ipns-signature:||Data`, then (only when a V1 field is
//! present) the protobuf/CBOR cross-check, then EOL, then the TTL sign.

use libp2p_identity::PeerId;

use super::dag_cbor;

/// Maximum record size, 10 KiB.
pub(crate) const MAX_RECORD_SIZE: usize = 10 << (10 * 1);

/// The protobuf fields of an IPNS record.
#[derive(Debug, Default, Clone)]
pub(crate) struct IpnsRecord {
    pub value: Option<Vec<u8>>,
    pub signature_v1: Option<Vec<u8>>,
    pub validity_type: Option<u64>,
    pub validity: Option<Vec<u8>>,
    pub sequence: Option<u64>,
    pub ttl: Option<u64>,
    pub pub_key: Option<Vec<u8>>,
    pub signature_v2: Option<Vec<u8>>,
    pub data: Option<Vec<u8>>,
}

impl IpnsRecord {
    /// The encoded length: for proto3 that is the length of the numbers plus
    /// their tags. Computing it as `len(encode())` is equivalent and avoids a
    /// second walk.
    fn size_bytes(&self) -> usize {
        self.encode().len()
    }

    /// Minimal proto3 serialization, for the size limit only.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        fn bytes_field(out: &mut Vec<u8>, tag: u8, v: &Option<Vec<u8>>) {
            if let Some(b) = v
                && !b.is_empty()
            {
                out.push(tag);
                varint(out, b.len() as u64);
                out.extend_from_slice(b);
            }
        }
        fn uint_field(out: &mut Vec<u8>, tag: u8, v: Option<u64>) {
            if let Some(n) = v
                && n != 0
            {
                out.push(tag);
                varint(out, n);
            }
        }
        bytes_field(&mut out, (1 << 3) | 2, &self.value);
        bytes_field(&mut out, (2 << 3) | 2, &self.signature_v1);
        uint_field(&mut out, (3 << 3) | 0, self.validity_type);
        bytes_field(&mut out, (4 << 3) | 2, &self.validity);
        uint_field(&mut out, (5 << 3) | 0, self.sequence);
        uint_field(&mut out, (6 << 3) | 0, self.ttl);
        bytes_field(&mut out, (7 << 3) | 2, &self.pub_key);
        bytes_field(&mut out, (8 << 3) | 2, &self.signature_v2);
        bytes_field(&mut out, (9 << 3) | 2, &self.data);
        out
    }
}

fn varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push((n as u8) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Minimal proto3 parse of `IpnsRecord`.
pub(crate) fn unmarshal_record(data: &[u8]) -> Result<IpnsRecord, String> {
    let mut rec = IpnsRecord::default();
    let mut cur = 0;
    while cur < data.len() {
        let (tag, next) = read_varint(data, cur).ok_or("truncated field tag")?;
        cur = next;
        let field = tag >> 3;
        let wire = tag & 7;
        match (field, wire) {
            (1..=9, 2) => {
                let (len, next) = read_varint(data, cur).ok_or("truncated length")?;
                cur = next;
                let len = usize::try_from(len).map_err(|_| "length out of range")?;
                let end = cur.checked_add(len).ok_or("length overflow")?;
                if end > data.len() {
                    return Err("truncated field".to_string());
                }
                let v = data[cur..end].to_vec();
                cur = end;
                match field {
                    1 => rec.value = Some(v),
                    2 => rec.signature_v1 = Some(v),
                    4 => rec.validity = Some(v),
                    7 => rec.pub_key = Some(v),
                    8 => rec.signature_v2 = Some(v),
                    9 => rec.data = Some(v),
                    _ => return Err("unexpected wire type for field".to_string()),
                }
            }
            (3 | 5 | 6, 0) => {
                let (n, next) = read_varint(data, cur).ok_or("truncated integer")?;
                cur = next;
                match field {
                    3 => rec.validity_type = Some(n),
                    5 => rec.sequence = Some(n),
                    6 => rec.ttl = Some(n),
                    _ => unreachable!("matched above"),
                }
            }
            _ => return Err(format!("unexpected field {field} wire type {wire}")),
        }
    }
    Ok(rec)
}

fn read_varint(data: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut n = 0u64;
    for shift in 0..10 {
        let b = *data.get(pos)?;
        pos += 1;
        n |= u64::from(b & 0x7f) << (shift * 7);
        if b & 0x80 == 0 {
            return Some((n, pos));
        }
    }
    None
}

/// The five CBOR field names of an IPNS record.
const KEY_VALIDITY: &[u8] = b"Validity";
const KEY_VALIDITY_TYPE: &[u8] = b"ValidityType";
const KEY_VALUE: &[u8] = b"Value";
const KEY_SEQUENCE: &[u8] = b"Sequence";
const KEY_TTL: &[u8] = b"TTL";

/// Error message for an invalid IPNS name.
pub(crate) const ERR_INVALID_NAME: &str = "name is invalid";

/// Extracts the peer name from a `/ipns/<peer-id-bytes>` routing key.
pub(crate) fn name_from_routing_key(key: &[u8]) -> Result<PeerId, String> {
    let rest = key
        .strip_prefix(b"/ipns/".as_slice())
        .ok_or_else(|| ERR_INVALID_NAME.to_string())?;
    PeerId::from_bytes(rest).map_err(|e| format!("{ERR_INVALID_NAME}: {e}"))
}

/// Parses the record and verifies it against the name in `key`.
pub(crate) fn validate(key: &[u8], value: &[u8]) -> Result<(), String> {
    let name = name_from_routing_key(key)?;
    let rec = unmarshal_record(value)?;
    // The record must contain the CBOR data field before anything else is
    // checked.
    let data = rec
        .data
        .as_ref()
        .filter(|d| !d.is_empty())
        .ok_or("record is missing the dag-cbor data field")?;
    let node = dag_cbor::decode(data)?;

    // The embedded public key wins; otherwise the name must inline one.
    let pk = match rec.pub_key.as_ref().filter(|k| !k.is_empty()) {
        Some(raw) => {
            let pk = libp2p_identity::PublicKey::try_decode_protobuf(raw)
                .map_err(|e| format!("public key invalid: {e}"))?;
            if PeerId::from_public_key(&pk) != name {
                return Err("record public key does not match the expected public key".to_string());
            }
            pk
        }
        None => peer_id_public_key(&name)?,
    };

    validate_with(&rec, &node, &pk)
}

/// Fallback when the record embeds no public key: the name must inline it.
/// Peer IDs derived from an inlined key carry the protobuf-encoded key as
/// their multihash digest, so the digest *is* the public key. Anything that
/// cannot be inlined without a key book fails as a missing public key.
fn peer_id_public_key(peer: &PeerId) -> Result<libp2p_identity::PublicKey, String> {
    let mh = peer.as_ref();
    libp2p_identity::PublicKey::try_decode_protobuf(&mh.digest()[..])
        .map_err(|_| "public key not found".to_string())
}

/// Validates the parsed record and its CBOR data against `pk`.
fn validate_with(
    rec: &IpnsRecord,
    node: &dag_cbor::Value,
    pk: &libp2p_identity::PublicKey,
) -> Result<(), String> {
    // (1) `proto.Size(rec.pb) > MaxRecordSize`.
    if rec.size_bytes() > MAX_RECORD_SIZE {
        return Err("record exceeds allowed size limit".to_string());
    }

    // (2) SignatureV2 and Data present and non-empty.
    let sig2 = rec
        .signature_v2
        .as_ref()
        .filter(|s| !s.is_empty())
        .ok_or("signature verification failed")?;
    let data = rec
        .data
        .as_ref()
        .filter(|d| !d.is_empty())
        .ok_or("record is malformed")?;

    // (4)+(6) Verify the signature over `ipns-signature:` ++ Data.
    let mut signed = b"ipns-signature:".to_vec();
    signed.extend_from_slice(data);
    if !pk.verify(&signed, sig2) {
        return Err("signature verification failed".to_string());
    }

    // (5) The CBOR document must agree with the legacy protobuf fields when
    // either of them is present.
    let has_v1 = rec.signature_v1.as_ref().is_some_and(|s| !s.is_empty());
    let has_value = rec.value.as_ref().is_some_and(|v| !v.is_empty());
    if has_v1 || has_value {
        validate_cbor_matches_protobuf(rec, node)?;
    }

    // EOL: parse the CBOR `Validity` as RFC3339 and reject any validity type
    // other than EOL.
    let validity_type = int_field(node, KEY_VALIDITY_TYPE)?;
    if validity_type != 0 {
        return Err("record contains an unrecognized validity type".to_string());
    }
    let validity = bytes_field(node, KEY_VALIDITY)?;
    let eol = parse_rfc3339(
        std::str::from_utf8(&validity).map_err(|_| "record contains an invalid validity")?,
    )
    .map_err(|_| "record contains an invalid validity".to_string())?;
    if web_time::SystemTime::now() > eol {
        return Err("record is expired".to_string());
    }

    // A negative TTL is rejected.
    let ttl = int_field(node, KEY_TTL)?;
    if ttl < 0 {
        return Err("record is malformed: negative TTL".to_string());
    }

    Ok(())
}

/// Checks that the legacy protobuf fields match the CBOR data.
fn validate_cbor_matches_protobuf(rec: &IpnsRecord, node: &dag_cbor::Value) -> Result<(), String> {
    let value = bytes_field(node, KEY_VALUE)?;
    if rec.value.as_deref().unwrap_or_default() != value.as_slice() {
        return Err("field \"Value\" did not match between protobuf and CBOR".to_string());
    }
    let validity = bytes_field(node, KEY_VALIDITY)?;
    if rec.validity.as_deref().unwrap_or_default() != validity.as_slice() {
        return Err("field \"Validity\" did not match between protobuf and CBOR".to_string());
    }
    let vt = int_field(node, KEY_VALIDITY_TYPE)?;
    if rec.validity_type.unwrap_or(0) as i64 != vt {
        return Err("field \"ValidityType\" did not match between protobuf and CBOR".to_string());
    }
    let seq = int_field(node, KEY_SEQUENCE)?;
    if rec.sequence.unwrap_or(0) as i64 != seq {
        return Err("field \"Sequence\" did not match between protobuf and CBOR".to_string());
    }
    let ttl = int_field(node, KEY_TTL)?;
    if rec.ttl.unwrap_or(0) as i64 != ttl {
        return Err("field \"TTL\" did not match between protobuf and CBOR".to_string());
    }
    Ok(())
}

fn lookup<'a>(node: &'a dag_cbor::Value, key: &[u8]) -> Result<&'a dag_cbor::Value, String> {
    match node {
        dag_cbor::Value::Map(m) => m
            .get(key)
            .ok_or_else(|| format!("record is malformed: missing {}", String::from_utf8_lossy(key))),
        _ => Err("record is malformed: data is not a map".to_string()),
    }
}

fn bytes_field(node: &dag_cbor::Value, key: &[u8]) -> Result<Vec<u8>, String> {
    lookup(node, key)?
        .as_bytes()
        .map(<[u8]>::to_vec)
        .ok_or_else(|| "record is malformed: field is not bytes".to_string())
}

fn int_field(node: &dag_cbor::Value, key: &[u8]) -> Result<i64, String> {
    lookup(node, key)?
        .as_int()
        .ok_or_else(|| "record is malformed: field is not an integer".to_string())
}

/// Selects the preferred value for a key in the default namespaces.
pub(crate) fn select(key: &[u8], vals: &[&[u8]]) -> Result<usize, String> {
    if vals.is_empty() {
        return Err("can't select from no values".to_string());
    }
    let (ns, _) = super::validators::split_key(key)
        .ok_or_else(|| "invalid record keytype".to_string())?;
    match ns {
        // `/pk` selection always returns the first value.
        b"pk" => Ok(0),
        b"ipns" => {
            let mut recs = Vec::with_capacity(vals.len());
            for v in vals {
                recs.push(unmarshal_record(v)?);
            }
            select_record(&recs, vals)
        }
        _ => Err("invalid record keytype".to_string()),
    }
}

/// Selects the preferred record: highest sequence, then latest validity, then
/// the byte-wise larger value when the two are unordered.
fn select_record(recs: &[IpnsRecord], vals: &[&[u8]]) -> Result<usize, String> {
    match recs.len() {
        0 => return Err("no usable records in given set".to_string()),
        1 => return Ok(0),
        _ => {}
    }
    let mut best = 0;
    for j in 1..recs.len() {
        let cmp = match compare(&recs[best], &recs[j])? {
            std::cmp::Ordering::Equal => vals[best].cmp(vals[j]),
            c => c,
        };
        if cmp == std::cmp::Ordering::Less {
            best = j;
        }
    }
    Ok(best)
}

/// Orders records: V2 beats V1, then sequence, then validity. `Equal` means
/// the records could not be ordered.
fn compare(a: &IpnsRecord, b: &IpnsRecord) -> Result<std::cmp::Ordering, String> {
    use std::cmp::Ordering;
    let a_v2 = a.signature_v2.is_some();
    let b_v2 = b.signature_v2.is_some();
    match (a_v2, b_v2) {
        (true, false) => return Ok(Ordering::Greater),
        (false, true) => return Ok(Ordering::Less),
        _ => {}
    }
    let a_seq = cbor_int(&a.data, KEY_SEQUENCE)?;
    let b_seq = cbor_int(&b.data, KEY_SEQUENCE)?;
    match a_seq.cmp(&b_seq) {
        Ordering::Equal => {}
        other => return Ok(other),
    }
    let a_eol = cbor_eol(&a.data)?;
    let b_eol = cbor_eol(&b.data)?;
    Ok(a_eol.cmp(&b_eol))
}

fn cbor_int(data: &Option<Vec<u8>>, key: &[u8]) -> Result<i64, String> {
    let d = data.as_deref().ok_or("record is malformed")?;
    int_field(&dag_cbor::decode(d)?, key)
}

fn cbor_eol(data: &Option<Vec<u8>>) -> Result<std::time::SystemTime, String> {
    let d = data.as_deref().ok_or("record is malformed")?;
    let node = dag_cbor::decode(d)?;
    let vt = int_field(&node, KEY_VALIDITY_TYPE)?;
    if vt != 0 {
        return Err("record contains an unrecognized validity type".to_string());
    }
    let v = bytes_field(&node, KEY_VALIDITY)?;
    parse_rfc3339(std::str::from_utf8(&v).map_err(|_| "record contains an invalid validity")?)
        .map_err(|_| "record contains an invalid validity".to_string())
}

/// Parses RFC3339 with optional fractional seconds as UTC.
pub(crate) fn parse_rfc3339(s: &str) -> Result<web_time::SystemTime, ()> {
    let b = s.as_bytes();
    // YYYY-MM-DDTHH:MM:SS
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return Err(());
    }
    let num = |r: std::ops::Range<usize>| -> Result<i64, ()> {
        let s = s.get(r.clone()).ok_or(())?;
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(());
        }
        s.parse::<i64>().map_err(|_| ())
    };
    let year = num(0..4)?;
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let min = num(14..16)?;
    let sec = num(17..19)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return Err(());
    }
    let mut i = 19;
    let mut nanos: u64 = 0;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start || i - start > 9 {
            return Err(());
        }
        let frac = &s[start..i];
        let mut n = frac.parse::<u64>().map_err(|_| ())?;
        for _ in frac.len()..9 {
            n *= 10;
        }
        nanos = n;
    }
    let offset_secs = match b.get(i).copied() {
        Some(b'Z') if i + 1 == b.len() => 0,
        Some(b'+') | Some(b'-') => {
            let sign = if b[i] == b'-' { -1 } else { 1 };
            let h = num(i + 1..i + 3).map_err(|_| ())?;
            if b.get(i + 3) != Some(&b':') {
                return Err(());
            }
            let m = num(i + 4..i + 6).map_err(|_| ())?;
            if i + 6 != b.len() || h > 23 || m > 59 {
                return Err(());
            }
            sign * (h * 3600 + m * 60)
        }
        _ => return Err(()),
    };

    let days = days_from_civil(year, month, day);
    let secs = days * 86400 + hour * 3600 + min * 60 + sec - offset_secs;
    if secs < 0 {
        return Err(());
    }
    Ok(web_time::UNIX_EPOCH + std::time::Duration::new(secs as u64, nanos as u32))
}

/// Days since 1970-01-01, Howard Hinnant's `days_from_civil`.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}
