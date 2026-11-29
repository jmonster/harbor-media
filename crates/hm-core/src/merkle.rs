//! BEP 52 Merkle trees: 16 KiB leaves, power-of-two padding, piece layers,
//! proofs for hash requests, and the infohash.
//!
//! A [`FileTree`] keeps only the layers from the piece layer up to the root:
//! two hashes per piece. Nodes it has not verified yet are all-zero (a real
//! SHA-256 output is never all-zero in practice, and padding below the piece
//! layer never enters the tree). Hashes received from peers are accepted only
//! when they chain to a node already verified, so the root in the signed info
//! dictionary authenticates every byte.

use sha2::{Digest, Sha256};

/// Leaf size: every file is hashed in 16 KiB blocks.
pub const BLOCK: usize = 16 * 1024;
pub type Hash = [u8; 32];
pub const ZERO: Hash = [0; 32];
/// Most hashes one BEP 52 request may ask for: the reply (256 KiB) fits
/// [`crate::wire::MAX_MESSAGE`], and a 48-byte request cannot make a peer
/// queue megabytes.
pub const MAX_HASHES: u64 = 8192;

/// SHA-256 of the bencoded info dictionary.
pub fn infohash(info: &[u8]) -> Hash {
    Sha256::digest(info).into()
}

/// The hash of one leaf block (the last block of a file may be short).
pub fn leaf(block: &[u8]) -> Hash {
    debug_assert!(block.len() <= BLOCK);
    Sha256::digest(block).into()
}

pub fn parent(left: &Hash, right: &Hash) -> Hash {
    let mut h = Sha256::new();
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// The hash of an all-padding subtree `level` layers above the leaves: padding
/// leaves are zero, padding nodes above are hashed normally.
pub fn pad(level: u32) -> Hash {
    static TABLE: std::sync::OnceLock<[Hash; 64]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [ZERO; 64];
        for l in 1..64 {
            table[l] = parent(&table[l - 1], &table[l - 1]);
        }
        table
    })[level as usize]
}

/// Reduces a layer of hashes at `level`, padded to `2^width` entries, to its
/// root. Runs in place, O(len).
pub fn reduce(mut layer: Vec<Hash>, level: u32, width: u32) -> Hash {
    debug_assert!(layer.len() as u64 <= 1u64 << width);
    if layer.is_empty() {
        return pad(level + width);
    }
    for step in 0..width {
        let n = layer.len().div_ceil(2);
        for i in 0..n {
            let left = layer[2 * i];
            let right = layer.get(2 * i + 1).copied().unwrap_or_else(|| pad(level + step));
            layer[i] = parent(&left, &right);
        }
        layer.truncate(n);
    }
    layer[0]
}

/// Number of 16 KiB blocks in `len` bytes.
pub fn blocks(len: u64) -> u64 {
    len.div_ceil(BLOCK as u64)
}

/// log2 of the smallest power of two ≥ n (0 for n ≤ 1).
pub fn ceil_log2(n: u64) -> u32 {
    if n <= 1 { 0 } else { 64 - (n - 1).leading_zeros() }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MerkleError {
    /// The piece layer or proof does not chain to a verified node.
    Mismatch,
    /// The request's shape is not one BEP 52 allows for this file.
    BadRequest,
}

/// The verified part of one file's tree, from the piece layer to the root.
#[derive(Debug, Clone)]
pub struct FileTree {
    len: u64,
    /// Tree height in layers above the leaves (leaves padded to `2^height`).
    height: u32,
    /// Level of `layers[0]`: the piece layer, or the root's level when the
    /// whole file fits in one piece.
    base: u32,
    /// `layers[k]` holds the unpadded nodes at level `base + k`.
    layers: Vec<Vec<Hash>>,
}

impl FileTree {
    /// A tree that knows only its root. `piece_len` is a power of two ≥ [`BLOCK`].
    pub fn new(root: Hash, len: u64, piece_len: u64) -> Self {
        let height = ceil_log2(blocks(len));
        let piece_level = ceil_log2(piece_len / BLOCK as u64);
        let base = piece_level.min(height);
        let mut layers = Vec::with_capacity((height - base + 1) as usize);
        let mut count = len.div_ceil((BLOCK as u64) << base).max(1);
        for _ in base..=height {
            layers.push(vec![ZERO; count as usize]);
            count = count.div_ceil(2);
        }
        *layers.last_mut().unwrap() = vec![root];
        Self { len, height, base, layers }
    }

    /// A tree from a complete piece layer, checked against the root.
    pub fn with_piece_layer(root: Hash, len: u64, piece_len: u64, pieces: &[Hash]) -> Result<Self, MerkleError> {
        let mut tree = Self::new(root, len, piece_len);
        if tree.base == tree.height {
            // Files of at most one piece have no piece layer.
            return if pieces.is_empty() || pieces == [root] { Ok(tree) } else { Err(MerkleError::Mismatch) };
        }
        if pieces.len() != tree.layers[0].len() {
            return Err(MerkleError::Mismatch);
        }
        let mut layer = pieces.to_vec();
        let mut level = tree.base;
        tree.layers[0].copy_from_slice(pieces);
        for k in 1..tree.layers.len() {
            let n = layer.len().div_ceil(2);
            for i in 0..n {
                let right = layer.get(2 * i + 1).copied().unwrap_or_else(|| pad(level));
                layer[i] = parent(&layer[2 * i], &right);
            }
            layer.truncate(n);
            level += 1;
            if k + 1 < tree.layers.len() {
                tree.layers[k].copy_from_slice(&layer);
            }
        }
        if layer[0] != root {
            return Err(MerkleError::Mismatch);
        }
        Ok(tree)
    }

    pub fn root(&self) -> Hash {
        self.layers.last().unwrap()[0]
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    /// Level of the piece layer (or of the root for one-piece files).
    pub fn base_level(&self) -> u32 {
        self.base
    }
    pub fn pieces(&self) -> usize {
        self.layers[0].len()
    }

    /// The verified hash of piece `i`, if known.
    pub fn piece_hash(&self, i: usize) -> Option<Hash> {
        self.layers[0].get(i).copied().filter(|h| *h != ZERO)
    }

    /// The piece layer, if every piece hash is known.
    pub fn piece_layer(&self) -> Option<&[Hash]> {
        let layer = &self.layers[0];
        layer.iter().all(|h| *h != ZERO).then_some(layer.as_slice())
    }

    /// True once every piece hash is verified.
    pub fn complete(&self) -> bool {
        self.layers[0].iter().all(|h| *h != ZERO)
    }

    /// Checks piece `i`'s data against its verified hash: the subtree of its
    /// blocks, padded to a full piece (or to the file's tree for one-piece
    /// files). Returns `None` while the piece hash is unknown.
    pub fn verify_piece(&self, i: usize, data: &[u8]) -> Option<bool> {
        let expected = self.piece_hash(i)?;
        let leaves: Vec<Hash> = data.chunks(BLOCK).map(leaf).collect();
        Some(reduce(leaves, 0, self.base) == expected)
    }

    fn node(&self, level: u32, index: u64) -> Option<Hash> {
        let layer = self.layers.get(level.checked_sub(self.base)? as usize)?;
        match layer.get(index as usize) {
            Some(h) if *h != ZERO => Some(*h),
            Some(_) => None,
            // Beyond the file: padding.
            None if index < (1u64 << (self.height - level)) => Some(pad(level)),
            None => None,
        }
    }

    fn set(&mut self, level: u32, index: u64, hash: Hash) {
        if let Some(layer) = level.checked_sub(self.base).and_then(|k| self.layers.get_mut(k as usize)) {
            if let Some(slot) = layer.get_mut(index as usize) {
                *slot = hash;
            }
        }
    }

    /// Shape check shared by requests and responses: `length` hashes from
    /// `base` at `index`, `length` a power of two, `index` aligned to it.
    fn check_shape(&self, base: u32, index: u64, length: u64, proof_layers: u32) -> Result<u32, MerkleError> {
        if length == 0 || !length.is_power_of_two() || index % length != 0 || base > self.height || length > MAX_HASHES {
            return Err(MerkleError::BadRequest);
        }
        let top = base + ceil_log2(length);
        if top > self.height || top + proof_layers > self.height || index >= 1u64 << (self.height - base) {
            return Err(MerkleError::BadRequest);
        }
        Ok(top)
    }

    /// Answers a BEP 52 hash request: `length` hashes of layer `base` from
    /// `index`, then one uncle per layer for `proof_layers` layers above their
    /// subtree. Only layers this tree holds can be served.
    pub fn proof(&self, base: u32, index: u64, length: u64, proof_layers: u32) -> Result<Vec<Hash>, MerkleError> {
        let top = self.check_shape(base, index, length, proof_layers)?;
        let mut out = Vec::with_capacity(length as usize + proof_layers as usize);
        for i in index..index + length {
            out.push(self.node(base, i).ok_or(MerkleError::BadRequest)?);
        }
        let mut at = index >> (top - base);
        for level in top..top + proof_layers {
            out.push(self.node(level, at ^ 1).ok_or(MerkleError::BadRequest)?);
            at >>= 1;
        }
        Ok(out)
    }

    /// Applies a BEP 52 hashes message, verifying it against the lowest
    /// verified ancestor it reaches. Runs in O(length + proof_layers).
    pub fn apply(&mut self, base: u32, index: u64, length: u64, proof_layers: u32, hashes: &[Hash]) -> Result<(), MerkleError> {
        let top = self.check_shape(base, index, length, proof_layers)?;
        if hashes.len() as u64 != length + u64::from(proof_layers) || base < self.base {
            return Err(MerkleError::BadRequest);
        }
        let (layer, uncles) = hashes.split_at(length as usize);
        // Climb from the base range to the subtree's root, then through the uncles,
        // stopping at the first node already verified.
        let mut nodes: Vec<Vec<Hash>> = vec![layer.to_vec()];
        let mut level = base;
        while level < top {
            let below = nodes.last().unwrap();
            nodes.push(below.chunks(2).map(|p| parent(&p[0], &p[1])).collect());
            level += 1;
        }
        let mut at = index >> (top - base);
        let mut hash = nodes.last().unwrap()[0];
        let mut path = Vec::with_capacity(uncles.len());
        let mut anchored = self.node(level, at) == Some(hash);
        for uncle in uncles {
            if anchored {
                break;
            }
            if self.node(level, at).is_some() {
                return Err(MerkleError::Mismatch);
            }
            path.push((level, at, hash, *uncle));
            hash = if at & 1 == 0 { parent(&hash, uncle) } else { parent(uncle, &hash) };
            at >>= 1;
            level += 1;
            anchored = self.node(level, at) == Some(hash);
        }
        if !anchored {
            return Err(MerkleError::Mismatch);
        }
        for (k, layer) in nodes.iter().enumerate() {
            let lvl = base + k as u32;
            let first = index >> k;
            for (i, h) in layer.iter().enumerate() {
                self.set(lvl, first + i as u64, *h);
            }
        }
        for (lvl, at, node, uncle) in path {
            self.set(lvl, at, node);
            self.set(lvl, at ^ 1, uncle);
        }
        Ok(())
    }
}

/// Verifies one leaf against a verified ancestor by its uncle path, O(log n):
/// `uncles[k]` is the sibling at level `k` on the way up from leaf `index`.
pub fn verify_leaf(leaf_hash: Hash, index: u64, uncles: &[Hash], ancestor: Hash) -> bool {
    let mut hash = leaf_hash;
    let mut at = index;
    for uncle in uncles {
        hash = if at & 1 == 0 { parent(&hash, uncle) } else { parent(uncle, &hash) };
        at >>= 1;
    }
    hash == ancestor
}

/// Hashes one file incrementally: feed it bytes in any chunking, then
/// [`FileHasher::finish`]. Memory is one piece's leaves plus the piece layer.
pub struct FileHasher {
    piece_level: u32,
    len: u64,
    block: Vec<u8>,
    leaves: Vec<Hash>,
    pieces: Vec<Hash>,
}

impl FileHasher {
    pub fn new(piece_len: u64) -> Self {
        assert!(piece_len.is_power_of_two() && piece_len >= BLOCK as u64);
        Self {
            piece_level: ceil_log2(piece_len / BLOCK as u64),
            len: 0,
            block: Vec::with_capacity(BLOCK),
            leaves: Vec::new(),
            pieces: Vec::new(),
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        while !data.is_empty() {
            if self.block.is_empty() && data.len() >= BLOCK {
                self.push_leaf(leaf(&data[..BLOCK]));
                data = &data[BLOCK..];
                continue;
            }
            let take = (BLOCK - self.block.len()).min(data.len());
            self.block.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.block.len() == BLOCK {
                let h = leaf(&self.block);
                self.block.clear();
                self.push_leaf(h);
            }
        }
    }

    fn push_leaf(&mut self, h: Hash) {
        self.leaves.push(h);
        if self.leaves.len() == 1 << self.piece_level {
            let leaves = std::mem::take(&mut self.leaves);
            self.pieces.push(reduce(leaves, 0, self.piece_level));
        }
    }

    /// The file's root, length and piece layer (empty when the file fits in one piece).
    pub fn finish(mut self) -> (Hash, u64, Vec<Hash>) {
        if !self.block.is_empty() {
            let h = leaf(&self.block);
            self.push_leaf(h);
        }
        let height = ceil_log2(blocks(self.len));
        if height <= self.piece_level {
            // One piece or less: the root covers the padded leaves alone.
            let mut leaves = std::mem::take(&mut self.leaves);
            if let Some(p) = self.pieces.pop() {
                // Exactly one full piece.
                return (p, self.len, Vec::new());
            }
            leaves.truncate(blocks(self.len) as usize);
            return (reduce(leaves, 0, height), self.len, Vec::new());
        }
        if !self.leaves.is_empty() {
            let leaves = std::mem::take(&mut self.leaves);
            self.pieces.push(reduce(leaves, 0, self.piece_level));
        }
        let root = reduce(self.pieces.clone(), self.piece_level, height - self.piece_level);
        (root, self.len, self.pieces)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 + i / 7) as u8).collect()
    }

    /// The reference construction: every leaf, padded with zero leaves.
    fn reference_root(bytes: &[u8]) -> Hash {
        let leaves: Vec<Hash> = bytes.chunks(BLOCK).map(leaf).collect();
        reduce(leaves.clone(), 0, ceil_log2(leaves.len() as u64))
    }

    #[test]
    fn hasher_matches_the_reference_tree_for_every_shape() {
        let piece = 4 * BLOCK as u64;
        for len in [1, BLOCK - 1, BLOCK, BLOCK + 1, 3 * BLOCK, 4 * BLOCK, 4 * BLOCK + 5, 9 * BLOCK + 100, 33 * BLOCK] {
            let bytes = data(len);
            let mut hasher = FileHasher::new(piece);
            for chunk in bytes.chunks(7777) {
                hasher.update(chunk);
            }
            let (root, got_len, layer) = hasher.finish();
            assert_eq!(got_len, len as u64);
            assert_eq!(root, reference_root(&bytes), "len {len}");
            let tree = FileTree::with_piece_layer(root, len as u64, piece, &layer).unwrap();
            for (i, chunk) in bytes.chunks(piece as usize).enumerate() {
                assert_eq!(tree.verify_piece(i, chunk), Some(true), "len {len} piece {i}");
                let mut bad = chunk.to_vec();
                bad[0] ^= 1;
                assert_eq!(tree.verify_piece(i, &bad), Some(false));
            }
        }
    }

    #[test]
    fn a_wrong_piece_layer_is_refused() {
        let piece = 2 * BLOCK as u64;
        let bytes = data(9 * BLOCK);
        let mut hasher = FileHasher::new(piece);
        hasher.update(&bytes);
        let (root, len, mut layer) = hasher.finish();
        layer[2][0] ^= 1;
        assert_eq!(FileTree::with_piece_layer(root, len, piece, &layer).unwrap_err(), MerkleError::Mismatch);
    }

    #[test]
    fn hash_requests_are_bounded() {
        let piece = BLOCK as u64;
        let tree = FileTree::new([1; 32], 4 * MAX_HASHES * piece, piece);
        assert_eq!(tree.proof(0, 0, 2 * MAX_HASHES, 0), Err(MerkleError::BadRequest));
        assert_eq!(tree.check_shape(0, 0, MAX_HASHES, 2), Ok(ceil_log2(MAX_HASHES)));
    }

    #[test]
    fn proofs_from_a_full_tree_fill_a_root_only_tree() {
        let piece = BLOCK as u64 * 2;
        let bytes = data(37 * BLOCK + 3);
        let mut hasher = FileHasher::new(piece);
        hasher.update(&bytes);
        let (root, len, layer) = hasher.finish();
        let full = FileTree::with_piece_layer(root, len, piece, &layer).unwrap();
        let mut sparse = FileTree::new(root, len, piece);
        assert_eq!(sparse.piece_hash(5), None);
        let base = full.base_level();
        let proof_layers = full.height() - base - 2;
        let hashes = full.proof(base, 4, 4, proof_layers).unwrap();
        sparse.apply(base, 4, 4, proof_layers, &hashes).unwrap();
        assert_eq!(sparse.piece_hash(5), full.piece_hash(5));
        // A second range anchors on nodes the first one verified.
        let hashes = full.proof(base, 0, 4, 1).unwrap();
        sparse.apply(base, 0, 4, 1, &hashes).unwrap();
        assert_eq!(sparse.piece_hash(1), full.piece_hash(1));
        // A forged range fails.
        let mut forged = full.proof(base, 8, 2, proof_layers + 1).unwrap();
        forged[0][3] ^= 1;
        assert_eq!(sparse.apply(base, 8, 2, proof_layers + 1, &forged), Err(MerkleError::Mismatch));
        assert_eq!(sparse.piece_hash(8), None);
    }

    #[test]
    fn a_leaf_verifies_by_its_uncle_path() {
        let bytes = data(8 * BLOCK);
        let leaves: Vec<Hash> = bytes.chunks(BLOCK).map(leaf).collect();
        let l01 = parent(&leaves[0], &leaves[1]);
        let l23 = parent(&leaves[2], &leaves[3]);
        let l47 = reduce(leaves[4..].to_vec(), 0, 2);
        let root = parent(&parent(&l01, &l23), &l47);
        assert!(verify_leaf(leaves[2], 2, &[leaves[3], l01, l47], root));
        assert!(!verify_leaf(leaves[3], 2, &[leaves[3], l01, l47], root));
    }
}
