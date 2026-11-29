//! Bencoding (BEP 3): a borrowing, canonical-only decoder and an encoder.
//!
//! The decoder rejects every non-canonical form (unsorted or repeated keys,
//! leading zeros, `-0`), so a decoded value re-encodes to the same bytes and a
//! dictionary's raw span is exactly what its signer or hasher saw.

use std::fmt;

/// Nesting deeper than this is refused; real metainfo nests file trees a few
/// levels per directory.
pub const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Truncated,
    Invalid(&'static str),
    TooDeep,
    Trailing,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("bencode: truncated"),
            Self::Invalid(what) => write!(f, "bencode: {what}"),
            Self::TooDeep => f.write_str("bencode: nested too deeply"),
            Self::Trailing => f.write_str("bencode: trailing bytes"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Dict(Dict<'a>),
}

/// A dictionary: its entries in key order and the exact bytes it was decoded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dict<'a> {
    pub entries: Vec<(&'a [u8], Value<'a>)>,
    pub raw: &'a [u8],
}

impl<'a> Dict<'a> {
    /// Looks a key up by binary search; entries are sorted.
    pub fn get(&self, key: &[u8]) -> Option<&Value<'a>> {
        self.entries
            .binary_search_by(|(k, _)| (*k).cmp(key))
            .ok()
            .map(|i| &self.entries[i].1)
    }
    pub fn int(&self, key: &[u8]) -> Option<i64> {
        self.get(key)?.as_int()
    }
    pub fn bytes(&self, key: &[u8]) -> Option<&'a [u8]> {
        self.get(key)?.as_bytes()
    }
    pub fn dict(&self, key: &[u8]) -> Option<&Dict<'a>> {
        self.get(key)?.as_dict()
    }
    pub fn list(&self, key: &[u8]) -> Option<&[Value<'a>]> {
        self.get(key)?.as_list()
    }
}

impl<'a> Value<'a> {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(v) => Some(v),
            _ => None,
        }
    }
    pub fn as_dict(&self) -> Option<&Dict<'a>> {
        match self {
            Self::Dict(v) => Some(v),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&[Value<'a>]> {
        match self {
            Self::List(v) => Some(v),
            _ => None,
        }
    }
}

/// Decodes exactly one value spanning all of `input`.
pub fn decode(input: &[u8]) -> Result<Value<'_>, Error> {
    let (value, used) = decode_prefix(input)?;
    if used != input.len() {
        return Err(Error::Trailing);
    }
    Ok(value)
}

/// Decodes one value from the start of `input`, returning it and its length.
/// BEP 9/10 messages put raw payload after a dictionary, so trailing bytes are allowed here.
pub fn decode_prefix(input: &[u8]) -> Result<(Value<'_>, usize), Error> {
    let mut parser = Parser { input, pos: 0 };
    let value = parser.value(0)?;
    Ok((value, parser.pos))
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Result<u8, Error> {
        self.input.get(self.pos).copied().ok_or(Error::Truncated)
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        match self.peek()? {
            b'i' => {
                self.pos += 1;
                let v = self.integer(b'e')?;
                Ok(Value::Int(v))
            }
            b'0'..=b'9' => Ok(Value::Bytes(self.string()?)),
            b'l' => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    items.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(items))
            }
            b'd' => {
                let start = self.pos;
                self.pos += 1;
                let mut entries: Vec<(&'a [u8], Value<'a>)> = Vec::new();
                while self.peek()? != b'e' {
                    let key = self.string()?;
                    if let Some((last, _)) = entries.last() {
                        if *last >= key {
                            return Err(Error::Invalid("dictionary keys are not sorted and unique"));
                        }
                    }
                    let value = self.value(depth + 1)?;
                    entries.push((key, value));
                }
                self.pos += 1;
                Ok(Value::Dict(Dict { entries, raw: &self.input[start..self.pos] }))
            }
            _ => Err(Error::Invalid("unexpected byte")),
        }
    }

    fn integer(&mut self, end: u8) -> Result<i64, Error> {
        let start = self.pos;
        let rest = &self.input[start..];
        let len = rest.iter().position(|&b| b == end).ok_or(Error::Truncated)?;
        let digits = &rest[..len];
        let (negative, body) = match digits {
            [b'-', body @ ..] => (true, body),
            body => (false, body),
        };
        if body.is_empty() || !body.iter().all(u8::is_ascii_digit) {
            return Err(Error::Invalid("integer is not decimal"));
        }
        if (body.len() > 1 && body[0] == b'0') || (negative && body == b"0") {
            return Err(Error::Invalid("integer is not canonical"));
        }
        let mut value: i64 = 0;
        for &d in body {
            value = value
                .checked_mul(10)
                .and_then(|v| {
                    if negative { v.checked_sub(i64::from(d - b'0')) } else { v.checked_add(i64::from(d - b'0')) }
                })
                .ok_or(Error::Invalid("integer overflows"))?;
        }
        self.pos = start + len + 1;
        Ok(value)
    }

    fn string(&mut self) -> Result<&'a [u8], Error> {
        let len = self.integer(b':')?;
        let len = usize::try_from(len).map_err(|_| Error::Invalid("negative length"))?;
        let end = self.pos.checked_add(len).ok_or(Error::Truncated)?;
        let bytes = self.input.get(self.pos..end).ok_or(Error::Truncated)?;
        self.pos = end;
        Ok(bytes)
    }
}

/// Appends bencoded values to a buffer. Callers write dictionary keys in
/// sorted order; [`Encoder::dict`] checks this in debug builds.
#[derive(Default)]
pub struct Encoder {
    pub buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn int(&mut self, v: i64) -> &mut Self {
        self.buf.push(b'i');
        self.buf.extend_from_slice(v.to_string().as_bytes());
        self.buf.push(b'e');
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(v.len().to_string().as_bytes());
        self.buf.push(b':');
        self.buf.extend_from_slice(v);
        self
    }
    /// Appends an already-encoded value.
    pub fn raw(&mut self, v: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(v);
        self
    }
    pub fn list(&mut self, f: impl FnOnce(&mut Self)) -> &mut Self {
        self.buf.push(b'l');
        f(self);
        self.buf.push(b'e');
        self
    }
    pub fn dict(&mut self, f: impl FnOnce(&mut DictEncoder<'_>)) -> &mut Self {
        self.buf.push(b'd');
        let mut d = DictEncoder { enc: self, last: None };
        f(&mut d);
        self.buf.push(b'e');
        self
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

pub struct DictEncoder<'e> {
    enc: &'e mut Encoder,
    last: Option<Vec<u8>>,
}

impl DictEncoder<'_> {
    /// Writes a key; the value must follow through the returned encoder.
    pub fn key(&mut self, key: &[u8]) -> &mut Encoder {
        debug_assert!(self.last.as_deref().is_none_or(|last| last < key), "bencode keys out of order");
        if cfg!(debug_assertions) {
            self.last = Some(key.to_vec());
        }
        self.enc.bytes(key);
        self.enc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_canonical_values() {
        let input = b"d3:bar4:spam3:fooi42e4:listli-3e0:ee";
        let value = decode(input).unwrap();
        let dict = value.as_dict().unwrap();
        assert_eq!(dict.raw, input);
        assert_eq!(dict.int(b"foo"), Some(42));
        assert_eq!(dict.bytes(b"bar"), Some(&b"spam"[..]));
        assert_eq!(dict.list(b"list").unwrap().len(), 2);
        let mut enc = Encoder::new();
        enc.dict(|d| {
            d.key(b"bar").bytes(b"spam");
            d.key(b"foo").int(42);
            d.key(b"list").list(|l| {
                l.int(-3).bytes(b"");
            });
        });
        assert_eq!(enc.finish(), input);
    }

    #[test]
    fn rejects_non_canonical_forms() {
        for bad in [&b"i03e"[..], b"i-0e", b"ie", b"d1:b0:1:a0:e", b"d1:a0:1:a0:e", b"4:abc", b"i1ei2e", b"02:ab"] {
            assert!(decode(bad).is_err(), "{:?}", std::str::from_utf8(bad));
        }
        let deep = "l".repeat(MAX_DEPTH + 2) + &"e".repeat(MAX_DEPTH + 2);
        assert_eq!(decode(deep.as_bytes()), Err(Error::TooDeep));
    }

    #[test]
    fn prefix_leaves_trailing_payload() {
        let (value, used) = decode_prefix(b"d1:ai1eeRAW").unwrap();
        assert_eq!(used, 8);
        assert_eq!(value.as_dict().unwrap().int(b"a"), Some(1));
    }
}
