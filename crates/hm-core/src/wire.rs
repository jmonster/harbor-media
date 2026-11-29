//! The peer wire protocol: BEP 3 messages, the BEP 10 extension protocol and
//! BEP 52 hash request, hashes and hash reject.

use crate::merkle::Hash;

pub const PROTOCOL: &[u8; 19] = b"BitTorrent protocol";
pub const HANDSHAKE_LEN: usize = 68;
/// Largest message accepted: a 16 KiB block plus headers, a bitfield for
/// 2^20 pieces, or a hashes message of 2^14 hashes.
pub const MAX_MESSAGE: usize = 1 << 19;

/// Reserved bits we set: BEP 10 extensions and the BEP 52 v2 upgrade.
pub fn reserved() -> [u8; 8] {
    let mut r = [0u8; 8];
    r[5] |= 0x10;
    r[7] |= 0x10;
    r
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handshake {
    pub reserved: [u8; 8],
    /// The first 20 bytes of the v2 infohash.
    pub infohash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub fn extensions(&self) -> bool {
        self.reserved[5] & 0x10 != 0
    }
    pub fn v2(&self) -> bool {
        self.reserved[7] & 0x10 != 0
    }
    pub fn encode(&self) -> [u8; HANDSHAKE_LEN] {
        let mut out = [0u8; HANDSHAKE_LEN];
        out[0] = 19;
        out[1..20].copy_from_slice(PROTOCOL);
        out[20..28].copy_from_slice(&self.reserved);
        out[28..48].copy_from_slice(&self.infohash);
        out[48..68].copy_from_slice(&self.peer_id);
        out
    }
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HANDSHAKE_LEN || bytes[0] != 19 || &bytes[1..20] != PROTOCOL {
            return None;
        }
        Some(Self {
            reserved: bytes[20..28].try_into().unwrap(),
            infohash: bytes[28..48].try_into().unwrap(),
            peer_id: bytes[48..68].try_into().unwrap(),
        })
    }
}

/// A hash request, hashes or reject header (BEP 52).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HashRange {
    pub root: Hash,
    pub base: u32,
    pub index: u32,
    pub length: u32,
    pub proof_layers: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message<'a> {
    KeepAlive,
    Choke,
    Unchoke,
    Interested,
    NotInterested,
    Have(u32),
    Bitfield(&'a [u8]),
    Request { piece: u32, begin: u32, len: u32 },
    Piece { piece: u32, begin: u32, data: &'a [u8] },
    Cancel { piece: u32, begin: u32, len: u32 },
    Port(u16),
    Extended { id: u8, payload: &'a [u8] },
    HashRequest(HashRange),
    Hashes { range: HashRange, hashes: &'a [u8] },
    HashReject(HashRange),
    /// A message id this implementation does not speak; ignored.
    Unknown(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    TooLarge,
    Malformed,
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn hash_range(b: &[u8]) -> Option<HashRange> {
    if b.len() < 48 {
        return None;
    }
    Some(HashRange {
        root: b[..32].try_into().unwrap(),
        base: u32_at(b, 32),
        index: u32_at(b, 36),
        length: u32_at(b, 40),
        proof_layers: u32_at(b, 44),
    })
}

impl<'a> Message<'a> {
    /// Parses one message body (after its 4-byte length prefix).
    pub fn parse(body: &'a [u8]) -> Result<Self, WireError> {
        let Some((&id, rest)) = body.split_first() else { return Ok(Self::KeepAlive) };
        let fixed = |n: usize| if rest.len() == n { Ok(()) } else { Err(WireError::Malformed) };
        Ok(match id {
            0 => fixed(0).map(|_| Self::Choke)?,
            1 => fixed(0).map(|_| Self::Unchoke)?,
            2 => fixed(0).map(|_| Self::Interested)?,
            3 => fixed(0).map(|_| Self::NotInterested)?,
            4 => fixed(4).map(|_| Self::Have(u32_at(rest, 0)))?,
            5 => Self::Bitfield(rest),
            6 => fixed(12).map(|_| Self::Request { piece: u32_at(rest, 0), begin: u32_at(rest, 4), len: u32_at(rest, 8) })?,
            7 if rest.len() >= 8 => Self::Piece { piece: u32_at(rest, 0), begin: u32_at(rest, 4), data: &rest[8..] },
            8 => fixed(12).map(|_| Self::Cancel { piece: u32_at(rest, 0), begin: u32_at(rest, 4), len: u32_at(rest, 8) })?,
            9 => fixed(2).map(|_| Self::Port(u16::from_be_bytes([rest[0], rest[1]])))?,
            20 if !rest.is_empty() => Self::Extended { id: rest[0], payload: &rest[1..] },
            21 => fixed(48).map(|_| Self::HashRequest(hash_range(rest).unwrap()))?,
            22 => {
                let range = hash_range(rest).ok_or(WireError::Malformed)?;
                let hashes = &rest[48..];
                if hashes.len() % 32 != 0 {
                    return Err(WireError::Malformed);
                }
                Self::Hashes { range, hashes }
            }
            23 => fixed(48).map(|_| Self::HashReject(hash_range(rest).unwrap()))?,
            7 | 20 => return Err(WireError::Malformed),
            other => Self::Unknown(other),
        })
    }

    /// Appends the message, length prefix included.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        match self {
            Self::KeepAlive => {}
            Self::Choke => out.push(0),
            Self::Unchoke => out.push(1),
            Self::Interested => out.push(2),
            Self::NotInterested => out.push(3),
            Self::Have(p) => {
                out.push(4);
                out.extend_from_slice(&p.to_be_bytes());
            }
            Self::Bitfield(b) => {
                out.push(5);
                out.extend_from_slice(b);
            }
            Self::Request { piece, begin, len } | Self::Cancel { piece, begin, len } => {
                out.push(if matches!(self, Self::Request { .. }) { 6 } else { 8 });
                for v in [piece, begin, len] {
                    out.extend_from_slice(&v.to_be_bytes());
                }
            }
            Self::Piece { piece, begin, data } => {
                out.push(7);
                out.extend_from_slice(&piece.to_be_bytes());
                out.extend_from_slice(&begin.to_be_bytes());
                out.extend_from_slice(data);
            }
            Self::Port(p) => {
                out.push(9);
                out.extend_from_slice(&p.to_be_bytes());
            }
            Self::Extended { id, payload } => {
                out.push(20);
                out.push(*id);
                out.extend_from_slice(payload);
            }
            Self::HashRequest(r) | Self::HashReject(r) | Self::Hashes { range: r, .. } => {
                out.push(match self {
                    Self::HashRequest(_) => 21,
                    Self::Hashes { .. } => 22,
                    _ => 23,
                });
                out.extend_from_slice(&r.root);
                for v in [r.base, r.index, r.length, r.proof_layers] {
                    out.extend_from_slice(&v.to_be_bytes());
                }
                if let Self::Hashes { hashes, .. } = self {
                    out.extend_from_slice(hashes);
                }
            }
            Self::Unknown(id) => out.push(*id),
        }
        let len = (out.len() - start - 4) as u32;
        out[start..start + 4].copy_from_slice(&len.to_be_bytes());
    }
}

/// Splits a byte stream into messages. Feed bytes with [`Framer::push`], then
/// take complete message bodies with [`Framer::next`].
#[derive(Default)]
pub struct Framer {
    buf: Vec<u8>,
    read: usize,
}

impl Framer {
    pub fn push(&mut self, bytes: &[u8]) {
        if self.read > 0 && self.read == self.buf.len() {
            self.buf.clear();
            self.read = 0;
        } else if self.read > 64 * 1024 && self.read * 2 > self.buf.len() {
            self.buf.drain(..self.read);
            self.read = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Takes `n` raw bytes (the handshake) once available.
    pub fn take_raw(&mut self, n: usize) -> Option<&[u8]> {
        if self.buf.len() - self.read < n {
            return None;
        }
        let out = &self.buf[self.read..self.read + n];
        self.read += n;
        Some(out)
    }

    /// The next complete message body, or an error for an oversized length.
    pub fn next(&mut self) -> Result<Option<&[u8]>, WireError> {
        let avail = &self.buf[self.read..];
        if avail.len() < 4 {
            return Ok(None);
        }
        let len = u32_at(avail, 0) as usize;
        if len > MAX_MESSAGE {
            return Err(WireError::TooLarge);
        }
        if avail.len() < 4 + len {
            return Ok(None);
        }
        let start = self.read + 4;
        self.read = start + len;
        Ok(Some(&self.buf[start..start + len]))
    }

    pub fn buffered(&self) -> usize {
        self.buf.len() - self.read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_through_the_framer() {
        let range = HashRange { root: [7; 32], base: 2, index: 4, length: 4, proof_layers: 3 };
        let hashes = [1u8; 64];
        let messages = [
            Message::KeepAlive,
            Message::Unchoke,
            Message::Have(9),
            Message::Bitfield(&[0xf0]),
            Message::Request { piece: 1, begin: 16384, len: 16384 },
            Message::Piece { piece: 1, begin: 0, data: b"abc" },
            Message::Extended { id: 3, payload: b"d1:ai1ee" },
            Message::HashRequest(range),
            Message::Hashes { range, hashes: &hashes },
            Message::HashReject(range),
        ];
        let mut wire = Vec::new();
        for m in &messages {
            m.encode(&mut wire);
        }
        let mut framer = Framer::default();
        let mut got = Vec::new();
        for chunk in wire.chunks(5) {
            framer.push(chunk);
            while let Some(body) = framer.next().unwrap() {
                got.push(Message::parse(body).unwrap().clone().encode_owned());
            }
        }
        let expected: Vec<Vec<u8>> = messages.iter().map(|m| m.encode_owned()).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn handshake_round_trips() {
        let h = Handshake { reserved: reserved(), infohash: [3; 20], peer_id: [4; 20] };
        let bytes = h.encode();
        let back = Handshake::decode(&bytes).unwrap();
        assert!(back.extensions() && back.v2());
        assert_eq!(back, h);
    }

    impl Message<'_> {
        fn encode_owned(&self) -> Vec<u8> {
            let mut v = Vec::new();
            self.encode(&mut v);
            v
        }
    }
}
