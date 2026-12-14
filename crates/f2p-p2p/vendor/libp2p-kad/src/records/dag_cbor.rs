//! The subset of DAG-CBOR the IPNS validator needs.
//!
//! go decodes IPNS `Data` with `dagcbor.Decode` into a generic IPLD node
//! (`boxo@v0.43.0/ipns/record.go:221-226`, `validation.go:91-94`). The
//! validator only ever looks up five named fields and reads them as
//! bytes/int, so this module implements exactly that: a strict decoder for a
//! single top-level map whose values are bytes, unsigned/negative integers,
//! strings, booleans or nested containers, plus a lookup by key.
//!
//! DAG-CBOR is stricter than CBOR: maps must be sorted by the byte-wise
//! lexicographic order of their encoded keys, duplicate keys are invalid, and
//! indefinite-length items are forbidden. go's decoder enforces those, so this
//! one does too — a record that go would reject must not validate here.

use std::collections::BTreeMap;

/// A decoded DAG-CBOR value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    Text(String),
    Bool(bool),
    Map(BTreeMap<Vec<u8>, Value>),
    List(Vec<Value>),
    Null,
}

impl Value {
    /// go's `node.AsBytes()`: only a byte string converts.
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// go's `node.AsInt()`: only an integer converts. IPLD also reports a
    /// float as `AsInt` failure, which this rejects by construction.
    pub(crate) fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }
}

/// Decodes one DAG-CBOR document. Any trailing byte is an error, as go's
/// decoder rejects a stream with more than one item.
pub(crate) fn decode(input: &[u8]) -> Result<Value, String> {
    let mut d = Decoder { input, pos: 0 };
    let v = d.item()?;
    if d.pos != input.len() {
        return Err("trailing bytes after one CBOR item".to_string());
    }
    Ok(v)
}

struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
}

impl Decoder<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "length overflow".to_string())?;
        if end > self.input.len() {
            return Err("unexpected end of CBOR input".to_string());
        }
        let s = &self.input[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    /// The CBOR head: major type in the top three bits and a 5-bit argument
    /// that selects a following length/value field.
    fn head(&mut self) -> Result<(u8, u64), String> {
        let b = self.byte()?;
        let major = b >> 5;
        let info = b & 0x1f;
        let arg = match info {
            0..=23 => u64::from(info),
            24 => u64::from(self.byte()?),
            25 => {
                let s = self.take(2)?;
                u64::from(u16::from_be_bytes([s[0], s[1]]))
            }
            26 => {
                let s = self.take(4)?;
                u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
            }
            27 => {
                let s = self.take(8)?;
                u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
            }
            // 28-30 are reserved; 31 is indefinite length, which DAG-CBOR
            // forbids (`dag-cbor` spec: "no indefinite-length items").
            _ => return Err("indefinite or reserved CBOR length".to_string()),
        };
        Ok((major, arg))
    }

    fn item(&mut self) -> Result<Value, String> {
        let (major, arg) = self.head()?;
        match major {
            0 => Ok(Value::Int(i64::try_from(arg).map_err(|_| "uint out of i64 range")?)),
            1 => {
                // Negative integers encode `-1 - n`.
                let n = i64::try_from(arg).map_err(|_| "negative int out of range")?;
                Ok(Value::Int(-1 - n))
            }
            2 => {
                let len = usize::try_from(arg).map_err(|_| "byte string too long")?;
                Ok(Value::Bytes(self.take(len)?.to_vec()))
            }
            3 => {
                let len = usize::try_from(arg).map_err(|_| "text string too long")?;
                let b = self.take(len)?;
                Ok(Value::Text(
                    std::str::from_utf8(b)
                        .map_err(|e| format!("invalid UTF-8 in text string: {e}"))?
                        .to_string(),
                ))
            }
            4 => {
                let len = usize::try_from(arg).map_err(|_| "list too long")?;
                let mut v = Vec::with_capacity(len.min(1024));
                for _ in 0..len {
                    v.push(self.item()?);
                }
                Ok(Value::List(v))
            }
            5 => {
                let len = usize::try_from(arg).map_err(|_| "map too long")?;
                let mut map = BTreeMap::new();
                let mut prev_key: Option<Vec<u8>> = None;
                for _ in 0..len {
                    let key_start = self.pos;
                    let key = self.item()?;
                    let key_bytes = self.input[key_start..self.pos].to_vec();
                    let key = match key {
                        Value::Text(s) if !s.contains('\0') => s.into_bytes(),
                        Value::Bytes(b) => b,
                        _ => {
                            return Err("DAG-CBOR map keys must be strings or bytes".to_string())
                        }
                    };
                    // DAG-CBOR requires byte-wise lexicographic order and
                    // rejects duplicates; checking the raw encoding covers
                    // both because equal keys encode equally.
                    if let Some(prev) = &prev_key
                        && key_bytes.as_slice() <= prev.as_slice()
                    {
                        return Err("CBOR map keys are not strictly sorted".to_string());
                    }
                    prev_key = Some(key_bytes);
                    if map.insert(key, self.item()?).is_some() {
                        return Err("duplicate CBOR map key".to_string());
                    }
                }
                Ok(Value::Map(map))
            }
            6 => {
                // A tag changes the meaning of the tagged item. DAG-CBOR only
                // allows the CID tag (42), which the validator never reads.
                Err("CBOR tags are not supported by this decoder".to_string())
            }
            7 => match arg {
                20 => Ok(Value::Bool(false)),
                21 => Ok(Value::Bool(true)),
                22 => Ok(Value::Null),
                _ => Err("unsupported CBOR simple value".to_string()),
            },
            _ => unreachable!("major type is three bits"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, Value)]) -> Value {
        let mut m = BTreeMap::new();
        for (k, v) in entries {
            m.insert(k.as_bytes().to_vec(), v.clone());
        }
        Value::Map(m)
    }

    #[test]
    fn decodes_the_shapes_ipns_uses() {
        // {"A": 1, "B": "x"} — keys already in byte order.
        let doc = [
            0xa2, // map(2)
            0x41, b'A', // "A"
            0x01, // 1
            0x41, b'B', // "B"
            0x61, b'x', // "x"
        ];
        assert_eq!(
            decode(&doc).unwrap(),
            map(&[("A", Value::Int(1)), ("B", Value::Text("x".into()))])
        );

        // Byte strings and a negative integer. DAG-CBOR requires keys in byte
        // order, so "n" comes before "v" on the wire.
        let doc = [0xa2, 0x41, b'n', 0x20, 0x41, b'v', 0x42, 0xff, 0x00];
        assert_eq!(
            decode(&doc).unwrap(),
            map(&[("v", Value::Bytes(vec![0xff, 0x00])), ("n", Value::Int(-1))])
        );
    }

    #[test]
    fn rejects_what_dag_cbor_forbids() {
        // Unsorted keys: "B" before "A".
        let unsorted = [0xa2, 0x41, b'B', 0x01, 0x41, b'A', 0x01];
        assert!(decode(&unsorted).is_err());

        // Duplicate key.
        let dup = [0xa2, 0x41, b'A', 0x01, 0x41, b'A', 0x02];
        assert!(decode(&dup).is_err());

        // Indefinite-length map (0xbf).
        let indefinite = [0xbf, 0x41, b'A', 0x01, 0xff];
        assert!(decode(&indefinite).is_err());

        // Trailing bytes.
        let trailing = [0xa0, 0x00];
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn accessors_match_ipld() {
        assert_eq!(Value::Int(7).as_int(), Some(7));
        assert_eq!(Value::Bytes(vec![1]).as_int(), None);
        assert_eq!(Value::Bytes(vec![1]).as_bytes(), Some(&[1u8][..]));
        assert_eq!(Value::Text("x".into()).as_bytes(), None);
    }
}
