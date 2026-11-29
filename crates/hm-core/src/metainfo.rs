//! BitTorrent v2 metainfo (BEP 52): the info dictionary, `.torrent` files with
//! piece layers, and building both. v1 and hybrid torrents are refused.

use std::collections::BTreeMap;

use crate::bencode::{self, Dict, Encoder, Value};
use crate::merkle::{self, FileTree, Hash, BLOCK};

/// Largest info dictionary accepted (it travels in a Polycentric post).
pub const MAX_INFO_BYTES: usize = 1 << 20;
/// Largest torrent accepted.
pub const MAX_FILES: usize = 10_000;
/// Most pieces accepted. Every peer keeps state per piece (two Merkle nodes,
/// picker entries, a bit per remote peer), so a hostile post claiming a vast
/// torrent must not make viewers allocate for it. 2^20 pieces is 256 GiB at
/// 256 KiB pieces, and its bitfield (128 KiB) fits one wire message.
pub const MAX_PIECES: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Bencode(bencode::Error),
    Invalid(&'static str),
    PieceLayer,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bencode(e) => e.fmt(f),
            Self::Invalid(what) => write!(f, "metainfo: {what}"),
            Self::PieceLayer => f.write_str("metainfo: a piece layer does not match its file root"),
        }
    }
}

impl std::error::Error for Error {}

impl From<bencode::Error> for Error {
    fn from(e: bencode::Error) -> Self {
        Self::Bencode(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// The path a web seed and a player URL use: the torrent's name alone for a
    /// single-file torrent, else the name followed by the file's components.
    pub path: Vec<String>,
    pub len: u64,
    /// `pieces root`; absent for empty files.
    pub root: Option<Hash>,
    /// Index of the file's first piece in the torrent's piece space.
    pub first_piece: u32,
    pub pieces: u32,
}

impl FileEntry {
    pub fn path_string(&self) -> String {
        self.path.join("/")
    }
}

/// A parsed, validated v2 info dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub name: String,
    pub piece_len: u64,
    pub files: Vec<FileEntry>,
    pub infohash: Hash,
    /// The exact bencoded bytes.
    pub raw: Vec<u8>,
}

impl Info {
    pub fn parse(raw: &[u8]) -> Result<Self, Error> {
        if raw.len() > MAX_INFO_BYTES {
            return Err(Error::Invalid("info dictionary is too large"));
        }
        let value = bencode::decode(raw)?;
        let dict = value.as_dict().ok_or(Error::Invalid("info is not a dictionary"))?;
        Self::from_dict(dict)
    }

    fn from_dict(dict: &Dict<'_>) -> Result<Self, Error> {
        if dict.int(b"meta version") != Some(2) {
            return Err(Error::Invalid("only meta version 2 is supported"));
        }
        if dict.get(b"pieces").is_some() {
            return Err(Error::Invalid("hybrid torrents are not supported"));
        }
        let name = component(dict.bytes(b"name").ok_or(Error::Invalid("missing name"))?)?;
        let piece_len = dict.int(b"piece length").ok_or(Error::Invalid("missing piece length"))?;
        let piece_len = u64::try_from(piece_len).map_err(|_| Error::Invalid("bad piece length"))?;
        if piece_len < BLOCK as u64 || !piece_len.is_power_of_two() || piece_len > 1 << 30 {
            return Err(Error::Invalid("piece length must be a power of two from 16 KiB"));
        }
        let tree = dict.dict(b"file tree").ok_or(Error::Invalid("missing file tree"))?;
        let mut files = Vec::new();
        walk(tree, &mut Vec::new(), &mut files, 0)?;
        if files.is_empty() {
            return Err(Error::Invalid("no files"));
        }
        let single = files.len() == 1 && files[0].0.len() == 1;
        let mut next_piece: u64 = 0;
        let files = files
            .into_iter()
            .map(|(components, len, root)| {
                let pieces = len.div_ceil(piece_len);
                let first_piece = next_piece;
                next_piece = next_piece.saturating_add(pieces);
                if next_piece > MAX_PIECES {
                    return Err(Error::Invalid("too many pieces"));
                }
                let path = if single { components } else { std::iter::once(name.clone()).chain(components).collect() };
                Ok(FileEntry {
                    path,
                    len,
                    root,
                    first_piece: u32::try_from(first_piece).map_err(|_| Error::Invalid("too many pieces"))?,
                    pieces: u32::try_from(pieces).map_err(|_| Error::Invalid("too many pieces"))?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(Self { name, piece_len, files, infohash: merkle::infohash(dict.raw), raw: dict.raw.to_vec() })
    }

    pub fn total_pieces(&self) -> u32 {
        self.files.last().map_or(0, |f| f.first_piece + f.pieces)
    }

    pub fn total_len(&self) -> u64 {
        self.files.iter().map(|f| f.len).sum()
    }

    /// The file holding global piece `piece`, by binary search.
    pub fn file_of_piece(&self, piece: u32) -> Option<usize> {
        let i = self.files.partition_point(|f| f.first_piece + f.pieces <= piece);
        (i < self.files.len() && self.files[i].pieces > 0 && self.files[i].first_piece <= piece).then_some(i)
    }

    /// Length of piece `piece` (the last piece of each file may be short).
    pub fn piece_size(&self, piece: u32) -> u64 {
        let Some(f) = self.file_of_piece(piece).map(|i| &self.files[i]) else { return 0 };
        let local = u64::from(piece - f.first_piece);
        (f.len - local * self.piece_len).min(self.piece_len)
    }

    /// File index and byte offset in that file of the start of `piece`.
    pub fn piece_location(&self, piece: u32) -> Option<(usize, u64)> {
        let i = self.file_of_piece(piece)?;
        Some((i, u64::from(piece - self.files[i].first_piece) * self.piece_len))
    }

    pub fn file_by_path(&self, path: &str) -> Option<usize> {
        self.files.iter().position(|f| f.path_string() == path)
    }

    /// The v2 handshake and tracker form of the infohash: its first 20 bytes.
    pub fn short_infohash(&self) -> [u8; 20] {
        self.infohash[..20].try_into().unwrap()
    }
}

fn component(bytes: &[u8]) -> Result<String, Error> {
    let s = std::str::from_utf8(bytes).map_err(|_| Error::Invalid("path is not UTF-8"))?;
    if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\', '\0']) || s.len() > 255 {
        return Err(Error::Invalid("unsafe path component"));
    }
    Ok(s.to_owned())
}

type Walked = Vec<(Vec<String>, u64, Option<Hash>)>;

fn walk(tree: &Dict<'_>, prefix: &mut Vec<String>, out: &mut Walked, depth: usize) -> Result<(), Error> {
    if depth > 32 {
        return Err(Error::Invalid("file tree is too deep"));
    }
    for (key, value) in &tree.entries {
        let node = value.as_dict().ok_or(Error::Invalid("file tree node is not a dictionary"))?;
        if key.is_empty() {
            return Err(Error::Invalid("file entry without a name"));
        }
        let name = component(key)?;
        if let Some(Value::Dict(file)) = node.get(b"") {
            if node.entries.len() != 1 {
                return Err(Error::Invalid("a file node has siblings"));
            }
            let len = u64::try_from(file.int(b"length").ok_or(Error::Invalid("file without length"))?)
                .map_err(|_| Error::Invalid("negative file length"))?;
            let root = match file.bytes(b"pieces root") {
                Some(r) if r.len() == 32 => Some(<Hash>::try_from(r).unwrap()),
                Some(_) => return Err(Error::Invalid("pieces root is not 32 bytes")),
                None if len == 0 => None,
                None => return Err(Error::Invalid("file without pieces root")),
            };
            if len == 0 && root.is_some() {
                return Err(Error::Invalid("empty file with a pieces root"));
            }
            let mut path = prefix.clone();
            path.push(name);
            out.push((path, len, root));
            if out.len() > MAX_FILES {
                return Err(Error::Invalid("too many files"));
            }
        } else {
            prefix.push(name);
            walk(node, prefix, out, depth + 1)?;
            prefix.pop();
        }
    }
    Ok(())
}

/// A parsed `.torrent`: the info dictionary, verified piece layers, trackers and web seeds.
#[derive(Debug, Clone)]
pub struct Metainfo {
    pub info: Info,
    /// One tree per file (`None` for empty files), complete when the torrent carried its piece layers.
    pub trees: Vec<Option<FileTree>>,
    pub announce: Vec<String>,
    pub url_list: Vec<String>,
}

impl Metainfo {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let value = bencode::decode(bytes)?;
        let dict = value.as_dict().ok_or(Error::Invalid("torrent is not a dictionary"))?;
        let info = Info::from_dict(dict.dict(b"info").ok_or(Error::Invalid("missing info"))?)?;
        let layers = dict.dict(b"piece layers");
        let mut trees = Vec::with_capacity(info.files.len());
        for f in &info.files {
            let Some(root) = f.root else {
                trees.push(None);
                continue;
            };
            let tree = match layers.and_then(|l| l.bytes(&root)) {
                Some(raw) => {
                    if raw.len() % 32 != 0 {
                        return Err(Error::PieceLayer);
                    }
                    let hashes: Vec<Hash> = raw.chunks(32).map(|c| c.try_into().unwrap()).collect();
                    FileTree::with_piece_layer(root, f.len, info.piece_len, &hashes).map_err(|_| Error::PieceLayer)?
                }
                None => FileTree::new(root, f.len, info.piece_len),
            };
            trees.push(Some(tree));
        }
        let mut announce = Vec::new();
        if let Some(a) = dict.bytes(b"announce") {
            announce.push(String::from_utf8_lossy(a).into_owned());
        }
        let url_list = match dict.get(b"url-list") {
            Some(Value::Bytes(u)) => vec![String::from_utf8_lossy(u).into_owned()],
            Some(Value::List(l)) => l.iter().filter_map(Value::as_bytes).map(|u| String::from_utf8_lossy(u).into_owned()).collect(),
            _ => Vec::new(),
        };
        Ok(Self { info, trees, announce, url_list })
    }

    /// Trees for an info dictionary alone: roots only, filled later from peers' hashes.
    pub fn from_info(info: Info) -> Self {
        let trees = info.files.iter().map(|f| f.root.map(|r| FileTree::new(r, f.len, info.piece_len))).collect();
        Self { info, trees, announce: Vec::new(), url_list: Vec::new() }
    }

    /// The `.torrent` bytes: info, piece layers and the given trackers and web seeds.
    pub fn to_torrent(&self) -> Vec<u8> {
        torrent_bytes(&self.info.raw, &self.trees, &self.announce, &self.url_list)
    }
}

/// Encodes a `.torrent` from an info dictionary and its trees.
pub fn torrent_bytes(info: &[u8], trees: &[Option<FileTree>], announce: &[String], url_list: &[String]) -> Vec<u8> {
    let mut layers: Vec<(Hash, Vec<u8>)> = trees
        .iter()
        .flatten()
        .filter(|t| t.base_level() < t.height())
        .filter_map(|t| Some((t.root(), t.piece_layer()?.concat())))
        .collect();
    layers.sort_by(|a, b| a.0.cmp(&b.0));
    layers.dedup_by(|a, b| a.0 == b.0);
    let mut enc = Encoder::new();
    enc.dict(|d| {
        if let Some(first) = announce.first() {
            d.key(b"announce").bytes(first.as_bytes());
        }
        d.key(b"info").raw(info);
        d.key(b"piece layers").dict(|l| {
            for (root, hashes) in &layers {
                l.key(root).bytes(hashes);
            }
        });
        if !url_list.is_empty() {
            d.key(b"url-list").list(|l| {
                for u in url_list {
                    l.bytes(u.as_bytes());
                }
            });
        }
    });
    enc.finish()
}

/// The piece length for a torrent of `total` bytes: at most 8192 pieces, from
/// 64 KiB, so a 2 GB file uses 256 KiB pieces and a 256 KiB piece layer.
pub fn choose_piece_len(total: u64) -> u64 {
    total.div_ceil(8192).next_power_of_two().max(64 * 1024)
}

/// One file to put in a new torrent: its components below the torrent's
/// name (empty for a single-file torrent) and its hashed contents.
pub struct NewFile {
    pub components: Vec<String>,
    pub len: u64,
    pub root: Option<Hash>,
    pub piece_layer: Vec<Hash>,
}

/// Builds and parses a v2 info dictionary. A single file uses `name` as its
/// file name; several files sit under `name` as a directory.
pub fn build(name: &str, piece_len: u64, files: Vec<NewFile>) -> Result<Metainfo, Error> {
    #[derive(Default)]
    struct Node {
        children: BTreeMap<String, Node>,
        file: Option<(u64, Option<Hash>)>,
    }
    fn encode(node: &Node, enc: &mut Encoder) {
        enc.dict(|d| {
            for (name, child) in &node.children {
                let e = d.key(name.as_bytes());
                if let Some((len, root)) = child.file {
                    e.dict(|f| {
                        f.key(b"").dict(|attrs| {
                            attrs.key(b"length").int(len as i64);
                            if let Some(root) = root {
                                attrs.key(b"pieces root").bytes(&root);
                            }
                        });
                    });
                } else {
                    encode(child, e);
                }
            }
        });
    }
    component(name.as_bytes())?;
    let mut tree = Node::default();
    for f in &files {
        let components: Vec<String> = if f.components.is_empty() { vec![name.to_owned()] } else { f.components.clone() };
        let mut node = &mut tree;
        for c in &components {
            component(c.as_bytes())?;
            node = node.children.entry(c.clone()).or_default();
        }
        if node.file.is_some() || !node.children.is_empty() {
            return Err(Error::Invalid("duplicate path"));
        }
        node.file = Some((f.len, f.root));
    }
    let mut enc = Encoder::new();
    enc.dict(|d| {
        encode(&tree, d.key(b"file tree"));
        d.key(b"meta version").int(2);
        d.key(b"name").bytes(name.as_bytes());
        d.key(b"piece length").int(piece_len as i64);
    });
    let info = Info::parse(&enc.finish())?;
    let by_root: BTreeMap<Hash, &NewFile> = files.iter().filter_map(|f| Some((f.root?, f))).collect();
    let trees = info
        .files
        .iter()
        .map(|f| {
            let Some(root) = f.root else { return Ok(None) };
            let new = by_root[&root];
            FileTree::with_piece_layer(root, f.len, piece_len, &new.piece_layer).map(Some).map_err(|_| Error::PieceLayer)
        })
        .collect::<Result<_, _>>()?;
    Ok(Metainfo { info, trees, announce: Vec::new(), url_list: Vec::new() })
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merkle::FileHasher;

    fn hashed(components: &[&str], bytes: &[u8], piece_len: u64) -> NewFile {
        let mut h = FileHasher::new(piece_len);
        h.update(bytes);
        let (root, len, piece_layer) = h.finish();
        NewFile {
            components: components.iter().map(|s| s.to_string()).collect(),
            len,
            root: (len > 0).then_some(root),
            piece_layer,
        }
    }

    #[test]
    fn builds_parses_and_round_trips_a_multi_file_torrent() {
        let piece = 64 * 1024;
        let a: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let b: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
        let meta = build(
            "show",
            piece,
            vec![hashed(&["stream.mp4"], &a, piece), hashed(&["original.mkv"], &b, piece), hashed(&["empty"], &[], piece)],
        )
        .unwrap();
        let info = &meta.info;
        let paths: Vec<_> = info.files.iter().map(FileEntry::path_string).collect();
        assert_eq!(paths, ["show/empty", "show/original.mkv", "show/stream.mp4"]);
        assert_eq!(info.files[1].first_piece, 0);
        assert_eq!(info.files[2].first_piece, 1);
        assert_eq!(info.total_pieces(), 1 + 5);
        assert_eq!(info.piece_size(5), 300_000 - 4 * piece);
        assert_eq!(info.file_of_piece(0), Some(1));
        assert_eq!(info.file_of_piece(3), Some(2));
        let mut meta = meta;
        meta.url_list = vec!["http://x/media/".into()];
        let bytes = meta.to_torrent();
        let parsed = Metainfo::parse(&bytes).unwrap();
        assert_eq!(parsed.info, meta.info);
        assert_eq!(parsed.url_list, meta.url_list);
        assert!(parsed.trees[2].as_ref().unwrap().complete());
        assert_eq!(parsed.trees[2].as_ref().unwrap().verify_piece(1, &a[piece as usize..2 * piece as usize]), Some(true));
    }

    #[test]
    fn single_file_path_is_the_name() {
        let piece = 64 * 1024;
        let meta = build("clip.mp4", piece, vec![hashed(&[], &[1u8; 1000], piece)]).unwrap();
        assert_eq!(meta.info.files[0].path_string(), "clip.mp4");
        assert_eq!(meta.info.total_pieces(), 1);
    }

    #[test]
    fn refuses_v1_and_unsafe_paths() {
        assert!(Info::parse(b"d4:name1:a12:piece lengthi16384e6:pieces0:e").is_err());
        let bad = b"d9:file treed2:..d0:d6:lengthi1e11:pieces root32:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAeee12:meta versioni2e4:name1:a12:piece lengthi16384ee";
        assert!(Info::parse(bad).is_err());
    }

    #[test]
    fn refuses_torrents_with_more_pieces_than_peers_should_track() {
        let info = |len: u64| {
            format!("d9:file treed1:ad0:d6:lengthi{len}e11:pieces root32:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAeee12:meta versioni2e4:name1:a12:piece lengthi16384ee")
        };
        assert!(Info::parse(info(MAX_PIECES * 16384).as_bytes()).is_ok());
        assert_eq!(Info::parse(info(MAX_PIECES * 16384 + 1).as_bytes()), Err(Error::Invalid("too many pieces")));
        assert!(Info::parse(info(i64::MAX as u64).as_bytes()).is_err());
    }

    #[test]
    fn piece_length_rule() {
        assert_eq!(choose_piece_len(1000), 64 * 1024);
        assert_eq!(choose_piece_len(2_000_000_000), 256 * 1024);
    }
}
