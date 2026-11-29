//! The piece picker.
//!
//! Order of preference for a peer's next requests:
//! 1. **Deadline window**: pieces ahead of each player read position and the
//!    playhead, earliest deadline first. An overdue block may be requested a
//!    second time from another peer.
//! 2. **Head and tail** of every file opened for playback (container indexes
//!    live there).
//! 3. **Partial pieces** already started, so few pieces stay half-done.
//! 4. **Rarest first** everywhere else (when the torrent fetches everything):
//!    pieces sit in an array grouped into availability buckets, so a change in
//!    availability is an O(1) swap at a bucket boundary and a pick walks
//!    buckets from the rarest. Seeds are counted once, not per piece.
//! 5. **Endgame** (when fetching everything): once every missing piece is in
//!    flight, blocks still pending at another peer are requested once more.

use std::collections::HashMap;

use crate::bitfield::Bitfield;
use crate::merkle::BLOCK;

pub type PeerKey = u32;

/// A requested block: piece index, block index within the piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Block {
    pub piece: u32,
    pub block: u32,
}

/// What the torrent fetches beyond the deadline windows and file heads/tails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    /// Every piece (seeders, publishers, pinning).
    Everything,
    /// Only what playback asks for.
    Streaming,
}

const NO_PEER: PeerKey = PeerKey::MAX;

#[derive(Debug, Clone)]
struct Partial {
    blocks: u32,
    requested: Vec<u64>,
    received: Vec<u64>,
    n_requested: u32,
    n_received: u32,
    /// Per block: first requester, duplicate requester, time of first request.
    first: Vec<PeerKey>,
    dup: Vec<PeerKey>,
    at: Vec<u64>,
}

impl Partial {
    fn new(blocks: u32) -> Self {
        let words = (blocks as usize).div_ceil(64);
        Self {
            blocks,
            requested: vec![0; words],
            received: vec![0; words],
            n_requested: 0,
            n_received: 0,
            first: vec![NO_PEER; blocks as usize],
            dup: vec![NO_PEER; blocks as usize],
            at: vec![0; blocks as usize],
        }
    }
    fn bit(words: &[u64], i: u32) -> bool {
        words[(i / 64) as usize] >> (i % 64) & 1 == 1
    }
    fn set(words: &mut [u64], i: u32) {
        words[(i / 64) as usize] |= 1 << (i % 64);
    }
    fn unset(words: &mut [u64], i: u32) {
        words[(i / 64) as usize] &= !(1 << (i % 64));
    }
    fn next_unrequested(&self) -> Option<u32> {
        for (wi, &w) in self.requested.iter().enumerate() {
            let free = !w;
            if free != 0 {
                let i = wi as u32 * 64 + free.trailing_zeros();
                return (i < self.blocks).then_some(i);
            }
        }
        None
    }
    fn fully_requested(&self) -> bool {
        self.n_requested == self.blocks
    }
}

/// A playback window: pieces `[start, end)` of the torrent's piece space with
/// a deadline for `start` and a byte rate that spaces later deadlines.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub start: u32,
    pub end: u32,
    /// Absolute time (ms) by which `start` is needed.
    pub deadline: u64,
    /// Milliseconds each later piece adds to the deadline.
    pub ms_per_piece: u64,
}

pub struct Picker {
    sizes: Vec<u32>,
    have: Bitfield,
    avail: Vec<u16>,
    order: Vec<u32>,
    pos: Vec<u32>,
    /// `starts[a]..starts[a + 1]` is bucket `a` (pieces held by `a` non-seed
    /// peers); `starts[last]` ends the pieces we still lack.
    starts: Vec<u32>,
    seeds: u32,
    partial: HashMap<u32, Partial>,
    fetch: Fetch,
    windows: HashMap<u64, Window>,
    /// Head/tail pieces of opened files.
    edges: Vec<u32>,
    critical: Vec<(u64, u32)>,
    /// Each window piece's deadline.
    deadlines: HashMap<u32, u64>,
    critical_dirty: bool,
    rng: u64,
    /// A pending block may be duplicated to another peer after this long.
    pub dup_after_ms: u64,
    /// While streaming, pieces fetched rarest-first in the background so the
    /// swarm keeps every piece when seeds leave: at most this many at once.
    pub replicate: usize,
}

impl Picker {
    /// `sizes[i]` is the byte length of piece `i`; `have` marks pieces already verified.
    pub fn new(sizes: Vec<u32>, have: Bitfield, fetch: Fetch, seed: u64) -> Self {
        let n = sizes.len();
        assert_eq!(have.len(), n);
        let mut order: Vec<u32> = (0..n as u32).filter(|&p| !have.get(p as usize)).collect();
        let active = order.len() as u32;
        order.extend((0..n as u32).filter(|&p| have.get(p as usize)));
        let mut pos = vec![0u32; n];
        for (i, &p) in order.iter().enumerate() {
            pos[p as usize] = i as u32;
        }
        Self {
            sizes,
            have,
            avail: vec![0; n],
            order,
            pos,
            starts: vec![0, active],
            seeds: 0,
            partial: HashMap::new(),
            fetch,
            windows: HashMap::new(),
            edges: Vec::new(),
            critical: Vec::new(),
            deadlines: HashMap::new(),
            critical_dirty: false,
            rng: seed | 1,
            dup_after_ms: 1500,
            replicate: 0,
        }
    }

    pub fn len(&self) -> u32 {
        self.sizes.len() as u32
    }
    pub fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }
    pub fn have(&self) -> &Bitfield {
        &self.have
    }
    pub fn complete(&self) -> bool {
        self.have.all()
    }
    pub fn fetch(&self) -> Fetch {
        self.fetch
    }
    pub fn set_fetch(&mut self, fetch: Fetch) {
        self.fetch = fetch;
    }
    pub fn availability(&self, piece: u32) -> u32 {
        u32::from(self.avail[piece as usize]) + self.seeds
    }
    pub fn blocks_in(&self, piece: u32) -> u32 {
        self.sizes[piece as usize].div_ceil(BLOCK as u32)
    }
    pub fn piece_size(&self, piece: u32) -> u32 {
        self.sizes[piece as usize]
    }
    pub fn block_len(&self, b: Block) -> u32 {
        let size = self.sizes[b.piece as usize];
        (size - b.block * BLOCK as u32).min(BLOCK as u32)
    }

    fn swap(&mut self, i: u32, j: u32) {
        let (pi, pj) = (self.order[i as usize], self.order[j as usize]);
        self.order.swap(i as usize, j as usize);
        self.pos[pi as usize] = j;
        self.pos[pj as usize] = i;
    }

    fn active_len(&self) -> u32 {
        *self.starts.last().unwrap()
    }

    fn is_active(&self, p: u32) -> bool {
        self.pos[p as usize] < self.active_len()
    }

    fn inc(&mut self, p: u32) {
        let a = self.avail[p as usize] as usize;
        self.avail[p as usize] += 1;
        if !self.is_active(p) {
            return;
        }
        let buckets = self.starts.len() - 1;
        if a + 1 == buckets {
            let end = self.active_len();
            self.starts.push(end);
        }
        let last = self.starts[a + 1] - 1;
        self.swap(self.pos[p as usize], last);
        self.starts[a + 1] -= 1;
    }

    fn dec(&mut self, p: u32) {
        let a = self.avail[p as usize] as usize;
        debug_assert!(a > 0);
        self.avail[p as usize] -= 1;
        if !self.is_active(p) {
            return;
        }
        let first = self.starts[a];
        self.swap(self.pos[p as usize], first);
        self.starts[a] += 1;
    }

    /// Moves `p` past the last bucket: O(buckets above it).
    fn deactivate(&mut self, p: u32) {
        if !self.is_active(p) {
            return;
        }
        let buckets = self.starts.len() - 1;
        for b in self.avail[p as usize] as usize..buckets {
            let last = self.starts[b + 1] - 1;
            self.swap(self.pos[p as usize], last);
            self.starts[b + 1] -= 1;
        }
    }

    pub fn peer_has(&mut self, p: u32) {
        self.inc(p);
    }
    pub fn peer_lost(&mut self, p: u32) {
        self.dec(p);
    }
    pub fn peer_bitfield(&mut self, bits: &Bitfield) {
        if bits.all() {
            self.seeds += 1;
        } else {
            for p in bits.ones() {
                self.inc(p as u32);
            }
        }
    }
    pub fn peer_gone(&mut self, bits: &Bitfield, key: PeerKey) {
        if bits.all() {
            self.seeds -= 1;
        } else {
            for p in bits.ones() {
                self.dec(p as u32);
            }
        }
        self.forget_peer(key);
    }
    /// A peer's `have` made its bitfield complete: count it as a seed.
    pub fn peer_became_seed(&mut self, bits_before_last: &Bitfield) {
        for p in bits_before_last.ones() {
            self.dec(p as u32);
        }
        self.seeds += 1;
    }

    /// Releases every block requested from `key`.
    pub fn forget_peer(&mut self, key: PeerKey) {
        let mut empty = Vec::new();
        for (&piece, part) in &mut self.partial {
            for b in 0..part.blocks {
                if part.dup[b as usize] == key {
                    part.dup[b as usize] = NO_PEER;
                }
                if part.first[b as usize] == key && !Partial::bit(&part.received, b) {
                    let dup = std::mem::replace(&mut part.dup[b as usize], NO_PEER);
                    part.first[b as usize] = dup;
                    if dup == NO_PEER {
                        Partial::unset(&mut part.requested, b);
                        part.n_requested -= 1;
                    }
                }
            }
            if part.n_requested == 0 && part.n_received == 0 {
                empty.push(piece);
            }
        }
        for p in empty {
            self.partial.remove(&p);
        }
    }

    /// A request to `key` was rejected or timed out.
    pub fn abort(&mut self, b: Block, key: PeerKey) {
        let Some(part) = self.partial.get_mut(&b.piece) else { return };
        let i = b.block as usize;
        if Partial::bit(&part.received, b.block) {
            return;
        }
        if part.dup[i] == key {
            part.dup[i] = NO_PEER;
        } else if part.first[i] == key {
            part.first[i] = std::mem::replace(&mut part.dup[i], NO_PEER);
            if part.first[i] == NO_PEER {
                Partial::unset(&mut part.requested, b.block);
                part.n_requested -= 1;
                if part.n_requested == 0 && part.n_received == 0 {
                    self.partial.remove(&b.piece);
                }
            }
        }
    }

    /// Records a received block. Returns the other peer that also has it
    /// requested (to cancel), whether the block was new, and whether the
    /// piece now has every block.
    pub fn received(&mut self, b: Block, from: PeerKey) -> Received {
        let Some(part) = self.partial.get_mut(&b.piece) else {
            return Received { new: false, cancel: None, piece_done: false };
        };
        if b.block >= part.blocks || Partial::bit(&part.received, b.block) {
            return Received { new: false, cancel: None, piece_done: false };
        }
        let i = b.block as usize;
        if !Partial::bit(&part.requested, b.block) {
            Partial::set(&mut part.requested, b.block);
            part.n_requested += 1;
        }
        Partial::set(&mut part.received, b.block);
        part.n_received += 1;
        let cancel = [part.first[i], part.dup[i]].into_iter().find(|&k| k != from && k != NO_PEER);
        Received { new: true, cancel, piece_done: part.n_received == part.blocks }
    }

    /// The piece verified: drop it from the picker.
    pub fn piece_verified(&mut self, p: u32) {
        self.partial.remove(&p);
        if self.have.set(p as usize) {
            self.deactivate(p);
            self.critical_dirty = true;
        }
    }

    /// The piece failed its hash: every block must be fetched again.
    pub fn piece_failed(&mut self, p: u32) {
        self.partial.remove(&p);
    }

    /// Marks a piece we obtained outside the picker (e.g. loaded from disk).
    pub fn mark_have(&mut self, p: u32) {
        self.piece_verified(p);
    }

    /// The piece's bytes are gone (evicted from bounded storage): it is wanted
    /// again, at its current availability. O(buckets above it).
    pub fn unhave(&mut self, p: u32) {
        if !self.have.clear(p as usize) {
            return;
        }
        let a = self.avail[p as usize] as usize;
        while self.starts.len() - 1 <= a {
            let end = self.active_len();
            self.starts.push(end);
        }
        // Into the top bucket as its last element, then down one bucket at a time.
        let first_inactive = self.active_len();
        self.swap(self.pos[p as usize], first_inactive);
        *self.starts.last_mut().unwrap() += 1;
        let top = self.starts.len() - 2;
        for b in (a + 1..=top).rev() {
            let first = self.starts[b];
            self.swap(self.pos[p as usize], first);
            self.starts[b] += 1;
        }
        self.critical_dirty = true;
    }

    pub fn set_window(&mut self, id: u64, w: Option<Window>) {
        match w {
            Some(w) => {
                self.windows.insert(id, w);
            }
            None => {
                self.windows.remove(&id);
            }
        }
        self.critical_dirty = true;
    }

    /// Pieces of opened files fetched before everything but the deadline window.
    pub fn set_edges(&mut self, pieces: Vec<u32>) {
        self.edges = pieces;
    }

    fn rebuild_critical(&mut self) {
        if !self.critical_dirty {
            return;
        }
        self.critical_dirty = false;
        self.critical.clear();
        for w in self.windows.values() {
            for (k, p) in (w.start..w.end.min(self.len())).enumerate() {
                if !self.have.get(p as usize) {
                    self.critical.push((w.deadline + k as u64 * w.ms_per_piece, p));
                }
            }
        }
        self.critical.sort_unstable();
        let mut seen = std::collections::HashSet::new();
        self.critical.retain(|(_, p)| seen.insert(*p));
        self.deadlines = self.critical.iter().map(|&(d, p)| (p, d)).collect();
    }

    /// The deadline of the most urgent missing piece, if any window is open.
    pub fn next_deadline(&mut self) -> Option<(u64, u32)> {
        self.rebuild_critical();
        self.critical.first().copied()
    }

    fn rand(&mut self) -> u64 {
        // xorshift64*: seeded by the caller, so runs are reproducible.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn take_block(&mut self, p: u32, key: PeerKey, now: u64, out: &mut Vec<Block>, max: usize) {
        let blocks = self.blocks_in(p);
        let part = self.partial.entry(p).or_insert_with(|| Partial::new(blocks));
        while out.len() < max {
            let Some(b) = part.next_unrequested() else { break };
            Partial::set(&mut part.requested, b);
            part.n_requested += 1;
            part.first[b as usize] = key;
            part.at[b as usize] = now;
            out.push(Block { piece: p, block: b });
        }
    }

    /// Duplicates pending blocks of `p` that another peer holds, if older than `min_age`.
    fn dup_blocks(&mut self, p: u32, key: PeerKey, now: u64, min_age: u64, out: &mut Vec<Block>, max: usize) {
        let Some(part) = self.partial.get_mut(&p) else { return };
        for b in 0..part.blocks {
            if out.len() >= max {
                return;
            }
            let i = b as usize;
            if Partial::bit(&part.received, b)
                || !Partial::bit(&part.requested, b)
                || part.first[i] == key
                || part.dup[i] != NO_PEER
                || now.saturating_sub(part.at[i]) < min_age
            {
                continue;
            }
            part.dup[i] = key;
            out.push(Block { piece: p, block: b });
        }
    }

    fn wanted_fresh(&self, p: u32) -> bool {
        !self.have.get(p as usize) && self.partial.get(&p).is_none_or(|part| !part.fully_requested())
    }

    /// Picks up to `max` blocks to request from peer `key`, which holds
    /// `bits` (or everything, when `seed`). Appends to `out`.
    ///
    /// A server peer (`server = Some(horizon)`) is asked only for pieces no
    /// other peer offers and for deadline pieces due within `horizon` ms, so
    /// viewers fetch from each other first and popularity does not grow a
    /// server's upload. Servers are not counted in availability.
    ///
    /// `eta_ms` is when this peer would deliver a block requested now (its
    /// queue over its rate): window pieces due before then go to faster peers.
    #[allow(clippy::too_many_arguments)]
    pub fn pick(&mut self, key: PeerKey, bits: &Bitfield, seed: bool, server: Option<u64>, eta_ms: u64, max: usize, now: u64, out: &mut Vec<Block>) {
        let start = out.len();
        let max = start + max;
        let has = |p: u32| seed || bits.get(p as usize);
        self.rebuild_critical();
        let allowed = |s: &Self, p: u32, _deadline: Option<u64>| server.is_none_or(|horizon| s.server_may_serve_built(p, now, horizon));

        // 1. Deadline window.
        self.rebuild_critical();
        for k in 0..self.critical.len() {
            if out.len() >= max {
                break;
            }
            let (deadline, p) = self.critical[k];
            if self.have.get(p as usize) || !has(p) || !allowed(self, p, Some(deadline)) {
                continue;
            }
            if self.wanted_fresh(p) {
                if deadline >= now + eta_ms || server.is_some() {
                    self.take_block(p, key, now, out, max);
                }
            } else if deadline <= now + self.dup_after_ms {
                // Overdue soon: race a second peer for blocks pending too long.
                self.dup_blocks(p, key, now, self.dup_after_ms, out, max);
            }
        }

        // 2. Heads and tails of opened files.
        for k in 0..self.edges.len() {
            if out.len() >= max {
                break;
            }
            let p = self.edges[k];
            if has(p) && self.wanted_fresh(p) && allowed(self, p, None) {
                self.take_block(p, key, now, out, max);
            }
        }

        if self.fetch == Fetch::Everything {
            // 3. Partial pieces this peer can finish.
            if out.len() < max {
                let mut started: Vec<u32> = self
                    .partial
                    .iter()
                    .filter(|(p, part)| !part.fully_requested() && has(**p) && allowed(self, **p, None))
                    .map(|(p, _)| *p)
                    .collect();
                started.sort_unstable_by_key(|p| (self.availability(*p), *p));
                for p in started {
                    if out.len() >= max {
                        break;
                    }
                    self.take_block(p, key, now, out, max);
                }
            }
            // 4. Rarest first, from a random point in each bucket.
            if out.len() < max && (server.is_none() || self.seeds == 0) {
                let first_bucket = if seed || server.is_some() { 0 } else { 1 };
                let buckets = if server.is_some() { 1 } else { self.starts.len() - 1 };
                'buckets: for a in first_bucket..buckets {
                    let (lo, hi) = (self.starts[a], self.starts[a + 1]);
                    let size = hi - lo;
                    if size == 0 {
                        continue;
                    }
                    let offset = (self.rand() % u64::from(size)) as u32;
                    for k in 0..size {
                        let p = self.order[(lo + (offset + k) % size) as usize];
                        if has(p) && !self.partial.contains_key(&p) {
                            self.take_block(p, key, now, out, max);
                            if out.len() >= max {
                                break 'buckets;
                            }
                        }
                    }
                }
            }
        }

        // Background replication while streaming: the rarest pieces, a few at a time.
        if self.fetch == Fetch::Streaming && self.replicate > 0 && out.len() < max {
            let windowed: std::collections::HashSet<u32> = self.critical.iter().map(|&(_, p)| p).chain(self.edges.iter().copied()).collect();
            let background = self.partial.keys().filter(|p| !windowed.contains(p)).count();
            if background < self.replicate {
                let buckets = self.starts.len() - 1;
                let first_bucket = if seed || server.is_some() { 0 } else { 1 };
                let last_bucket = if server.is_some() { 1 } else { buckets };
                'replicate: for a in first_bucket..last_bucket.min(buckets) {
                    let (lo, hi) = (self.starts[a], self.starts[a + 1]);
                    let size = hi - lo;
                    if size == 0 {
                        continue;
                    }
                    let offset = (self.rand() % u64::from(size)) as u32;
                    for k in 0..size {
                        let p = self.order[(lo + (offset + k) % size) as usize];
                        if has(p) && !self.partial.contains_key(&p) && !windowed.contains(&p) && allowed(self, p, None) {
                            self.take_block(p, key, now, out, max);
                            break 'replicate;
                        }
                    }
                }
            }
        }

        // 5. Endgame: nothing fresh, and every missing piece is in flight.
        // Streaming races only overdue blocks (step 1).
        if out.len() == start && self.fetch == Fetch::Everything {
            if self.active_len() as usize == self.partial.len() {
                let mut pending: Vec<u32> = self.partial.keys().copied().filter(|&p| has(p) && allowed(self, p, None)).collect();
                pending.sort_unstable();
                for p in pending {
                    if out.len() >= max {
                        break;
                    }
                    self.dup_blocks(p, key, now, 0, out, max);
                }
            }
        }
    }

    /// Whether a server (a seeder viewers spare, or a web seed) should supply
    /// `p` now: a window piece once its deadline is within `horizon` ms, and
    /// any piece wanted outside the windows only when no viewer offers it.
    pub fn server_may_serve(&mut self, p: u32, now: u64, horizon: u64) -> bool {
        self.rebuild_critical();
        self.server_may_serve_built(p, now, horizon)
    }

    fn server_may_serve_built(&self, p: u32, now: u64, horizon: u64) -> bool {
        match self.deadlines.get(&p) {
            Some(&deadline) if deadline <= now + horizon => true,
            Some(_) if self.fetch == Fetch::Streaming => false,
            _ => self.availability(p) == 0,
        }
    }

    /// Whether `p` is wanted now: in a window, an edge, or anything when fetching everything.
    pub fn wanted(&mut self, p: u32) -> bool {
        if self.have.get(p as usize) {
            return false;
        }
        if self.fetch == Fetch::Everything || self.edges.contains(&p) {
            return true;
        }
        self.rebuild_critical();
        self.critical.iter().any(|&(_, c)| c == p)
    }

    /// Claims an untouched, wanted piece whole for `key` (a web seed), marking
    /// every block requested. Returns false if it is started, held or unwanted.
    pub fn claim_whole(&mut self, p: u32, key: PeerKey, now: u64) -> bool {
        if p >= self.len() || self.partial.contains_key(&p) || !self.wanted(p) {
            return false;
        }
        let mut blocks = Vec::new();
        self.take_block(p, key, now, &mut blocks, usize::MAX);
        true
    }

    /// The first untouched wanted piece in picking order that `accept` admits
    /// (given its deadline, if it has one), for a web seed's next range.
    pub fn first_whole(&mut self, accept: impl Fn(u32, Option<u64>, u32) -> bool) -> Option<u32> {
        self.rebuild_critical();
        let untouched = |s: &Self, p: u32| !s.have.get(p as usize) && !s.partial.contains_key(&p);
        for &(deadline, p) in &self.critical {
            if untouched(self, p) && accept(p, Some(deadline), self.availability(p)) {
                return Some(p);
            }
        }
        for &p in &self.edges {
            if untouched(self, p) && accept(p, None, self.availability(p)) {
                return Some(p);
            }
        }
        if self.fetch == Fetch::Everything {
            // Rarest first: what the swarm lacks most.
            for i in 0..self.active_len() {
                let p = self.order[i as usize];
                if untouched(self, p) && accept(p, None, self.availability(p)) {
                    return Some(p);
                }
            }
        }
        None
    }

    /// Whether `bits` holds a piece we still want.
    pub fn interested_in(&self, bits: &Bitfield, seed: bool) -> bool {
        if self.have.all() {
            return false;
        }
        match self.fetch {
            Fetch::Everything => seed || self.have.lacks_any_of(bits),
            Fetch::Streaming if self.replicate > 0 => seed || self.have.lacks_any_of(bits),
            Fetch::Streaming => {
                let mut wanted = self.windows.values().flat_map(|w| w.start..w.end.min(self.len())).chain(self.edges.iter().copied());
                wanted.any(|p| !self.have.get(p as usize) && (seed || bits.get(p as usize)))
            }
        }
    }

    /// For each pending block of `p`: its first and duplicate requester and when it was first requested.
    pub fn pending(&self, p: u32) -> Vec<(u32, PeerKey, PeerKey, u64)> {
        let Some(part) = self.partial.get(&p) else { return Vec::new() };
        (0..part.blocks)
            .filter(|&b| Partial::bit(&part.requested, b) && !Partial::bit(&part.received, b))
            .map(|b| (b, part.first[b as usize], part.dup[b as usize], part.at[b as usize]))
            .collect()
    }

    /// Blocks still pending for `p`.
    pub fn in_flight(&self, p: u32) -> bool {
        self.partial.contains_key(&p)
    }

    #[cfg(test)]
    fn check(&self) {
        let active = self.active_len();
        for (i, &p) in self.order.iter().enumerate() {
            assert_eq!(self.pos[p as usize], i as u32);
            let i = i as u32;
            if i < active {
                let a = self.avail[p as usize] as usize;
                assert!(self.starts[a] <= i && i < self.starts[a + 1], "piece {p} avail {a} at {i}");
                assert!(!self.have.get(p as usize));
            } else {
                assert!(self.have.get(p as usize));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received {
    pub new: bool,
    pub cancel: Option<PeerKey>,
    pub piece_done: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(n: usize, ones: &[usize]) -> Bitfield {
        let mut b = Bitfield::new(n);
        for &i in ones {
            b.set(i);
        }
        b
    }

    #[test]
    fn an_evicted_piece_rejoins_its_availability_bucket() {
        let n = 12;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Everything, 3);
        p.peer_bitfield(&bits(n, &[0, 1, 2, 5]));
        p.peer_bitfield(&bits(n, &[1, 2, 5]));
        p.peer_bitfield(&bits(n, &[2, 5, 7]));
        for piece in [5, 2, 0, 11] {
            p.piece_verified(piece);
            p.check();
        }
        // Availability changes while a piece is held still count when it returns.
        p.peer_has(5);
        p.peer_has(11);
        for piece in [5, 0, 11, 2] {
            p.unhave(piece);
            p.check();
            assert!(!p.have().get(piece as usize));
        }
        assert_eq!(p.availability(5), 4);
        assert_eq!(p.availability(11), 1);
        p.unhave(3);
        p.check();
    }

    #[test]
    fn buckets_track_availability_in_constant_time() {
        let n = 10;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Everything, 7);
        let a = bits(n, &[0, 1, 2, 3]);
        let b = bits(n, &[2, 3, 4]);
        let c = bits(n, &[3, 9]);
        p.peer_bitfield(&a);
        p.check();
        p.peer_bitfield(&b);
        p.check();
        p.peer_bitfield(&c);
        p.check();
        assert_eq!(p.availability(3), 3);
        p.piece_verified(3);
        p.check();
        p.peer_gone(&b, 1);
        p.check();
        assert_eq!(p.availability(2), 1);
        p.peer_bitfield(&Bitfield::full(n));
        assert_eq!(p.availability(5), 1);
        p.check();
    }

    #[test]
    fn rarest_piece_comes_first() {
        let n = 8;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Everything, 1);
        p.peer_bitfield(&bits(n, &[0, 1, 2, 3, 4, 5, 6]));
        p.peer_bitfield(&bits(n, &[0, 1, 2, 3, 4, 5, 7]));
        p.peer_bitfield(&bits(n, &[0, 1, 2, 3, 4, 5, 7]));
        let all = bits(n, &[0, 1, 2, 3, 4, 5, 6, 7]);
        let mut out = Vec::new();
        p.pick(0, &all, false, None, 0, 1, 0, &mut out);
        assert_eq!(out, vec![Block { piece: 6, block: 0 }]);
    }

    #[test]
    fn deadline_window_beats_rarity_and_edges_come_next() {
        let n = 20;
        let mut p = Picker::new(vec![BLOCK as u32 * 2; n], Bitfield::new(n), Fetch::Everything, 3);
        p.peer_bitfield(&Bitfield::full(n));
        p.set_edges(vec![0, 19]);
        p.set_window(1, Some(Window { start: 10, end: 12, deadline: 100, ms_per_piece: 50 }));
        let mut out = Vec::new();
        p.pick(0, &Bitfield::new(n), true, None, 0, 6, 0, &mut out);
        let pieces: Vec<u32> = out.iter().map(|b| b.piece).collect();
        assert_eq!(pieces, vec![10, 10, 11, 11, 0, 0]);
    }

    #[test]
    fn streaming_fetches_only_what_playback_asks() {
        let n = 20;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Streaming, 3);
        p.peer_bitfield(&Bitfield::full(n));
        p.set_window(1, Some(Window { start: 4, end: 6, deadline: 0, ms_per_piece: 10 }));
        let mut out = Vec::new();
        p.pick(0, &Bitfield::new(n), true, None, 0, 10, 0, &mut out);
        assert_eq!(out.iter().map(|b| b.piece).collect::<Vec<_>>(), vec![4, 5]);
    }

    #[test]
    fn overdue_blocks_race_a_second_peer_and_cancel_the_loser() {
        let n = 4;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Streaming, 3);
        p.peer_bitfield(&Bitfield::full(n));
        p.set_window(1, Some(Window { start: 0, end: 1, deadline: 1000, ms_per_piece: 10 }));
        let mut out = Vec::new();
        p.pick(0, &Bitfield::new(n), true, None, 0, 4, 0, &mut out);
        assert_eq!(out, vec![Block { piece: 0, block: 0 }]);
        out.clear();
        p.pick(1, &Bitfield::new(n), true, None, 0, 4, 100, &mut out);
        assert!(out.is_empty(), "too early to duplicate");
        p.pick(1, &Bitfield::new(n), true, None, 0, 4, 1600, &mut out);
        assert_eq!(out, vec![Block { piece: 0, block: 0 }]);
        let r = p.received(Block { piece: 0, block: 0 }, 1);
        assert_eq!(r, Received { new: true, cancel: Some(0), piece_done: true });
    }

    #[test]
    fn endgame_duplicates_only_when_everything_is_in_flight() {
        let n = 2;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Everything, 3);
        p.peer_bitfield(&Bitfield::full(n));
        let mut out = Vec::new();
        p.pick(0, &Bitfield::new(n), true, None, 0, 1, 0, &mut out);
        out.clear();
        p.pick(1, &Bitfield::new(n), true, None, 0, 1, 0, &mut out);
        assert_eq!(out.len(), 1, "a fresh piece remains");
        out.clear();
        p.pick(2, &Bitfield::new(n), true, None, 0, 4, 0, &mut out);
        assert_eq!(out.len(), 2, "endgame duplicates both pending blocks");
        p.forget_peer(0);
        p.forget_peer(2);
        out.clear();
        p.pick(3, &Bitfield::new(n), true, None, 0, 4, 0, &mut out);
        assert_eq!(out.len(), 1, "the released block is fresh again");
    }

    #[test]
    fn a_server_is_asked_only_for_what_no_viewer_offers_and_urgent_deadlines() {
        let n = 8;
        let mut p = Picker::new(vec![BLOCK as u32; n], Bitfield::new(n), Fetch::Everything, 3);
        p.peer_bitfield(&bits(n, &[0, 1, 2, 3]));
        p.set_window(1, Some(Window { start: 2, end: 4, deadline: 10_000, ms_per_piece: 5_000 }));
        let mut out = Vec::new();
        p.pick(9, &Bitfield::new(n), true, Some(3000), 0, 100, 0, &mut out);
        let pieces: std::collections::BTreeSet<u32> = out.iter().map(|b| b.piece).collect();
        assert_eq!(pieces, [4, 5, 6, 7].into(), "a viewer offers 0-3 and the window is not due yet");
        out.clear();
        p.pick(9, &Bitfield::new(n), true, Some(3000), 0, 100, 8_000, &mut out);
        assert_eq!(out.iter().map(|b| b.piece).collect::<Vec<_>>(), vec![2], "piece 2 is now due within the horizon");
    }

    #[test]
    fn web_seed_takes_whole_pieces() {
        let n = 6;
        let mut p = Picker::new(vec![BLOCK as u32 * 4; n], bits(n, &[1]), Fetch::Everything, 3);
        p.set_window(1, Some(Window { start: 2, end: 4, deadline: 0, ms_per_piece: 1 }));
        assert_eq!(p.first_whole(|_, _, _| true), Some(2));
        assert!(p.claim_whole(2, 9, 0));
        assert!(p.claim_whole(3, 9, 0));
        assert!(!p.claim_whole(3, 9, 0));
        assert!(!p.claim_whole(1, 9, 0), "already held");
        assert_eq!(p.first_whole(|_, d, _| d.is_none()), Some(0));
        let mut blocks = Vec::new();
        p.pick(0, &Bitfield::new(n), true, None, 0, 100, 0, &mut blocks);
        assert!(blocks.iter().all(|b| ![2, 3].contains(&b.piece)));
    }
}
