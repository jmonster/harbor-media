//! One torrent's swarm state machine: peers on the wire, web seeds, player
//! streams, verification, choking. Sans-IO: inputs are method calls carrying
//! the time in milliseconds; outputs are [`Event`]s taken with [`Torrent::poll`].

use std::collections::{HashMap, HashSet, VecDeque};

use crate::bencode::{self, Encoder};
use crate::bitfield::Bitfield;
use crate::merkle::{self, Hash, BLOCK};
use crate::metainfo::Metainfo;
use crate::picker::{Block, Fetch, PeerKey, Picker, Window};
use crate::wire::{self, Framer, HashRange, Handshake, Message};

/// An adapter's handle for one peer connection of this torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(pub u64);

impl PeerId {
    fn slot(self) -> u32 {
        self.0 as u32
    }
}

/// Where a verified piece's bytes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Peer(PeerId),
    WebSeed(usize),
    Mixed,
}

#[derive(Debug)]
pub enum Event {
    /// Bytes to write to a peer's connection.
    Send { peer: PeerId, data: Vec<u8> },
    /// Close a peer's connection; the adapter then calls [`Torrent::peer_closed`].
    Close { peer: PeerId, reason: &'static str },
    /// Read a block for upload and pass it to [`Torrent::block_read`].
    Read { peer: PeerId, piece: u32, begin: u32, len: u32 },
    /// A piece passed its hash: store `data` at `file`/`offset`.
    PieceVerified { piece: u32, file: usize, offset: u64, data: Vec<u8>, source: Source },
    /// A piece failed its hash and will be fetched again.
    HashFailed { piece: u32, source: Source },
    /// Fetch `[start, end)` of `file` from web seed `seed`, feeding
    /// [`Torrent::web_seed_data`] then [`Torrent::web_seed_done`].
    HttpGet { id: u64, seed: usize, file: usize, start: u64, end: u64 },
    HttpCancel { id: u64 },
    /// A peer finished the handshakes; `extensions` are the BEP 10 names it speaks.
    PeerReady { peer: PeerId, extensions: Vec<String>, peer_id: [u8; 20] },
    /// A BEP 10 message of an extension this torrent registered.
    Extension { peer: PeerId, name: String, payload: Vec<u8> },
    /// Every piece is verified.
    Complete,
    /// A peer's bitfield became complete (for a publisher, "Published").
    PeerSeed { peer: PeerId },
}

#[derive(Debug, Clone)]
pub struct Config {
    pub peer_id: [u8; 20],
    pub fetch: Fetch,
    /// Seeds the picker's random choices.
    pub seed: u64,
    /// Peers unchoked at once (one of them optimistic).
    pub upload_slots: usize,
    /// BEP 10 extensions surfaced as [`Event::Extension`].
    pub extensions: Vec<String>,
    pub client: String,
    /// Seconds of playback the deadline window covers ahead of a read or the playhead.
    pub readahead_secs: u64,
    /// Bytes per second assumed for a file whose rate is unknown (2.5 Mbit/s,
    /// a typical web video rate) until the player reports its duration.
    pub default_byterate: u64,
    /// Largest web seed range.
    pub web_seed_range: u64,
    /// Web seed ranges in flight per seed.
    pub web_seed_parallel: usize,
    /// Use web seeds for every wanted piece (`true`), or as servers: window
    /// pieces due within [`Config::server_horizon_ms`] and pieces no peer offers.
    pub web_seed_always: bool,
    /// How close to its deadline a window piece must be before servers (web
    /// seeds and server peers) are asked for it; until then viewers are.
    pub server_horizon_ms: u64,
    /// Bytes buffered for the head and the tail of an opened file.
    pub edge_bytes: u64,
    /// While streaming, pieces replicated rarest-first in the background at
    /// once (0 turns it off, as on metered connections).
    pub replicate: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            peer_id: *b"-HM0001-000000000000",
            fetch: Fetch::Everything,
            seed: 1,
            upload_slots: 4,
            extensions: Vec::new(),
            client: "harbor-media".into(),
            readahead_secs: 20,
            default_byterate: 312_500,
            web_seed_range: 4 << 20,
            web_seed_parallel: 2,
            web_seed_always: false,
            server_horizon_ms: 8000,
            edge_bytes: 512 * 1024,
            replicate: 8,
        }
    }
}

/// The extension through which nodes introduce browsers to each other.
pub const SIGNAL_EXTENSION: &str = "hm_signal";
const CHOKE_INTERVAL_MS: u64 = 10_000;
const OPTIMISTIC_INTERVAL_MS: u64 = 30_000;
const KEEPALIVE_MS: u64 = 90_000;
const IDLE_CLOSE_MS: u64 = 180_000;
const REQUEST_TIMEOUT_MS: u64 = 15_000;
const MAX_INCOMING_REQUESTS: usize = 500;
const HASH_CHUNK: u64 = 512;
const MAX_QUEUE: usize = 250;
const MIN_QUEUE: usize = 4;

struct Peer {
    id: PeerId,
    key: PeerKey,
    /// A server: asked only for what no other peer offers and urgent
    /// deadlines, and left out of availability.
    server: bool,
    framer: Framer,
    out: Vec<u8>,
    remote: Option<Handshake>,
    ready: bool,
    ext_ids: HashMap<String, u8>,
    bits: Bitfield,
    seed: bool,
    counted: bool,
    am_choking: bool,
    am_interested: bool,
    peer_choking: bool,
    peer_interested: bool,
    requests: Vec<(Block, u64)>,
    incoming: VecDeque<(u32, u32, u32)>,
    reads_pending: HashSet<(u32, u32, u32)>,
    blocked: bool,
    down_interval: u64,
    up_interval: u64,
    down_rate: u64,
    up_rate: u64,
    down_total: u64,
    up_total: u64,
    last_recv: u64,
    last_send: u64,
    last_unchoked: u64,
    hash_failures: u32,
    /// Hash requests this peer rejected or left unanswered: later ones go to others first.
    hash_misses: u32,
}

struct PieceBuf {
    data: Vec<u8>,
    source: Option<Source>,
}

struct HttpReq {
    id: u64,
    seed: usize,
    first: u32,
    last: u32,
    received: u64,
    len: u64,
}

struct WebSeed {
    key: PeerKey,
    failures: u32,
    retry_at: u64,
}

#[derive(Debug, Clone, Copy)]
struct Stream {
    file: usize,
    offset: u64,
}

/// Counters for one peer, for display and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerStats {
    pub id: PeerId,
    pub downloaded: u64,
    pub uploaded: u64,
    pub seed: bool,
    pub pieces: usize,
    pub choking_us: bool,
    pub interested_in_us: bool,
}

pub struct Torrent {
    meta: Metainfo,
    config: Config,
    picker: Picker,
    peers: Vec<Option<Peer>>,
    generations: Vec<u32>,
    free_keys: Vec<u32>,
    web_seeds: Vec<WebSeed>,
    http: Vec<HttpReq>,
    next_http: u64,
    buffers: HashMap<u32, PieceBuf>,
    awaiting_hash: std::collections::BTreeSet<u32>,
    /// Piece-layer chunks asked for: who was asked, and when.
    hash_requests: HashMap<(usize, u64), (PeerId, u64)>,
    streams: HashMap<u64, Stream>,
    playheads: HashMap<usize, (u64, u64)>,
    byterates: HashMap<usize, u64>,
    events: VecDeque<Event>,
    dirty: Vec<u32>,
    last_choke: u64,
    last_rate: u64,
    last_optimistic: u64,
    optimistic: Option<PeerId>,
    rng: u64,
    completed: bool,
    now: u64,
}

impl Torrent {
    /// `have` marks pieces already verified on disk.
    pub fn new(meta: Metainfo, have: Bitfield, config: Config) -> Self {
        let n = meta.info.total_pieces();
        let sizes = (0..n).map(|p| meta.info.piece_size(p) as u32).collect();
        let mut picker = Picker::new(sizes, have, config.fetch, config.seed);
        picker.replicate = config.replicate;
        let completed = picker.complete();
        let rng = config.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        Self {
            meta,
            picker,
            peers: Vec::new(),
            generations: Vec::new(),
            free_keys: Vec::new(),
            web_seeds: Vec::new(),
            http: Vec::new(),
            next_http: 1,
            buffers: HashMap::new(),
            awaiting_hash: std::collections::BTreeSet::new(),
            hash_requests: HashMap::new(),
            streams: HashMap::new(),
            playheads: HashMap::new(),
            byterates: HashMap::new(),
            events: VecDeque::new(),
            dirty: Vec::new(),
            last_choke: 0,
            last_rate: 0,
            last_optimistic: 0,
            optimistic: None,
            rng,
            completed,
            now: 0,
            config,
        }
    }

    pub fn meta(&self) -> &Metainfo {
        &self.meta
    }
    pub fn have(&self) -> &Bitfield {
        self.picker.have()
    }
    /// Pending blocks of `piece`: whether each holder is a server, its queue
    /// length, and the request's age (for diagnostics).
    pub fn pending_detail(&self, piece: u32, now: u64) -> Vec<(bool, usize, u64, bool)> {
        self.picker
            .pending(piece)
            .into_iter()
            .map(|(_, first, dup, at)| {
                let peer = self.peers.get(first as usize).and_then(|p| p.as_ref());
                (peer.is_some_and(|p| p.server), peer.map_or(0, |p| p.requests.len()), now.saturating_sub(at), dup != u32::MAX)
            })
            .collect()
    }

    /// Whether blocks of `piece` are requested and pending.
    pub fn piece_in_flight(&self, piece: u32) -> bool {
        self.picker.in_flight(piece)
    }

    pub fn have_piece(&self, piece: u32) -> bool {
        self.picker.have().get(piece as usize)
    }
    pub fn complete(&self) -> bool {
        self.picker.complete()
    }
    pub fn poll(&mut self) -> Option<Event> {
        self.events.pop_front()
    }
    pub fn set_fetch(&mut self, fetch: Fetch) {
        self.picker.set_fetch(fetch);
        self.refresh_all(self.now);
    }

    /// Every piece's bytes became available outside the swarm (the publisher
    /// picked the files this torrent was made from, after it was opened to
    /// watch): mark them verified and tell every peer.
    pub fn have_everything(&mut self, now: u64) {
        self.now = now;
        let missing: Vec<u32> = (0..self.picker.len()).filter(|&p| !self.have_piece(p)).collect();
        for p in missing {
            self.buffers.remove(&p);
            self.awaiting_hash.remove(&p);
            self.picker.piece_verified(p);
            self.broadcast_have(p);
        }
        if !self.completed {
            self.completed = true;
            self.events.push_back(Event::Complete);
        }
        self.refresh_all(now);
        self.flush();
    }

    /// Pieces replicated in the background while streaming (0 turns it off).
    pub fn set_replicate(&mut self, pieces: usize) {
        self.picker.replicate = pieces;
    }

    /// The piece's stored bytes were dropped (bounded storage): it is fetched
    /// again when wanted, and requests for it are no longer served.
    pub fn forget_piece(&mut self, now: u64, piece: u32) {
        self.now = now;
        if !self.have_piece(piece) {
            return;
        }
        self.picker.unhave(piece);
        self.completed = false;
        for peer in self.peers.iter_mut().flatten() {
            peer.incoming.retain(|r| r.0 != piece);
            peer.reads_pending.retain(|r| r.0 != piece);
        }
        self.refresh_all(now);
        self.schedule(now);
        self.flush();
    }

    /// Whether every byte of `[start, end)` in `file` is verified.
    pub fn have_range(&self, file: usize, start: u64, end: u64) -> bool {
        let f = &self.meta.info.files[file];
        if start >= end {
            return true;
        }
        let pl = self.meta.info.piece_len;
        let first = f.first_piece + (start / pl) as u32;
        let last = f.first_piece + ((end.min(f.len) - 1) / pl) as u32;
        (first..=last).all(|p| self.have_piece(p))
    }

    /// Length of the verified run of `file` starting at `start`.
    pub fn verified_run(&self, file: usize, start: u64) -> u64 {
        let f = &self.meta.info.files[file];
        let pl = self.meta.info.piece_len;
        let mut p = start / pl;
        while p < u64::from(f.pieces) && self.have_piece(f.first_piece + p as u32) {
            p += 1;
        }
        (p * pl).min(f.len).saturating_sub(start)
    }

    pub fn peer_stats(&self) -> Vec<PeerStats> {
        self.peers
            .iter()
            .flatten()
            .map(|p| PeerStats {
                id: p.id,
                downloaded: p.down_total,
                uploaded: p.up_total,
                seed: p.seed,
                pieces: p.bits.count(),
                choking_us: p.peer_choking,
                interested_in_us: p.peer_interested,
            })
            .collect()
    }

    fn alloc_key(&mut self) -> u32 {
        if let Some(k) = self.free_keys.pop() {
            self.generations[k as usize] += 1;
            k
        } else {
            self.peers.push(None);
            self.generations.push(1);
            (self.peers.len() - 1) as u32
        }
    }

    fn peer(&mut self, id: PeerId) -> Option<&mut Peer> {
        self.peers.get_mut(id.slot() as usize)?.as_mut().filter(|p| p.id == id)
    }

    // ---------------------------------------------------------------- peers

    /// Registers a new connection and queues our handshake.
    pub fn add_peer(&mut self, now: u64) -> PeerId {
        self.add_peer_as(now, false)
    }

    /// Registers a connection to a server (a seeder that viewers should
    /// spare), or to an ordinary peer.
    pub fn add_peer_as(&mut self, now: u64, server: bool) -> PeerId {
        self.now = now;
        let key = self.alloc_key();
        let id = PeerId((u64::from(self.generations[key as usize]) << 32) | u64::from(key));
        let n = self.picker.len() as usize;
        let mut peer = Peer {
            id,
            key,
            server,
            framer: Framer::default(),
            out: Vec::new(),
            remote: None,
            ready: false,
            ext_ids: HashMap::new(),
            bits: Bitfield::new(n),
            seed: false,
            counted: false,
            am_choking: true,
            am_interested: false,
            peer_choking: true,
            peer_interested: false,
            requests: Vec::new(),
            incoming: VecDeque::new(),
            reads_pending: HashSet::new(),
            blocked: false,
            down_interval: 0,
            up_interval: 0,
            down_rate: 0,
            up_rate: 0,
            down_total: 0,
            up_total: 0,
            last_recv: now,
            last_send: now,
            last_unchoked: 0,
            hash_failures: 0,
            hash_misses: 0,
        };
        let hs = Handshake { reserved: wire::reserved(), infohash: self.meta.info.short_infohash(), peer_id: self.config.peer_id };
        peer.out.extend_from_slice(&hs.encode());
        self.peers[key as usize] = Some(peer);
        self.dirty.push(key);
        self.flush();
        id
    }

    /// Bytes arrived from a peer.
    pub fn peer_data(&mut self, now: u64, id: PeerId, data: &[u8]) {
        self.now = now;
        let Some(peer) = self.peer(id) else { return };
        peer.framer.push(data);
        peer.last_recv = now;
        if let Err(reason) = self.drain_peer(id) {
            self.close(id, reason);
        }
        self.schedule(now);
        self.flush();
    }

    fn drain_peer(&mut self, id: PeerId) -> Result<(), &'static str> {
        let infohash = self.meta.info.short_infohash();
        let ours = self.config.peer_id;
        {
            let peer = self.peer(id).unwrap();
            if peer.remote.is_none() {
                let Some(raw) = peer.framer.take_raw(wire::HANDSHAKE_LEN) else { return Ok(()) };
                let hs = Handshake::decode(raw).ok_or("bad handshake")?;
                if hs.infohash != infohash {
                    return Err("wrong infohash");
                }
                if hs.peer_id == ours {
                    return Err("connected to self");
                }
                peer.remote = Some(hs);
                self.on_handshake(id);
            }
        }
        loop {
            let peer = self.peer(id).unwrap();
            let body = match peer.framer.next() {
                Ok(Some(body)) => body.to_vec(),
                Ok(None) => return Ok(()),
                Err(_) => return Err("message too large"),
            };
            let msg = Message::parse(&body).map_err(|_| "malformed message")?;
            self.on_message(id, msg)?;
            if self.peer(id).is_none() {
                return Ok(());
            }
        }
    }

    fn on_handshake(&mut self, id: PeerId) {
        let have = self.picker.have().clone();
        let extensions = self.config.extensions.clone();
        let client = self.config.client.clone();
        let peer = self.peer(id).unwrap();
        let remote = peer.remote.clone().unwrap();
        if remote.extensions() {
            let mut enc = Encoder::new();
            enc.dict(|d| {
                d.key(b"m").dict(|m| {
                    let mut names: Vec<(usize, &String)> = extensions.iter().enumerate().collect();
                    names.sort_by(|a, b| a.1.cmp(b.1));
                    for (i, name) in names {
                        m.key(name.as_bytes()).int(i as i64 + 1);
                    }
                });
                d.key(b"reqq").int(MAX_INCOMING_REQUESTS as i64);
                d.key(b"v").bytes(client.as_bytes());
            });
            Message::Extended { id: 0, payload: &enc.finish() }.encode(&mut peer.out);
        }
        if !have.none() {
            Message::Bitfield(&have.to_wire()).encode(&mut peer.out);
        }
        let key = peer.key;
        self.dirty.push(key);
        if !remote.extensions() {
            self.mark_ready(id);
        }
    }

    fn mark_ready(&mut self, id: PeerId) {
        let peer = self.peer(id).unwrap();
        if peer.ready {
            return;
        }
        peer.ready = true;
        let mut extensions: Vec<String> = peer.ext_ids.keys().cloned().collect();
        extensions.sort();
        let peer_id = peer.remote.as_ref().map(|h| h.peer_id).unwrap_or_default();
        self.events.push_back(Event::PeerReady { peer: id, extensions, peer_id });
    }

    fn on_message(&mut self, id: PeerId, msg: Message<'_>) -> Result<(), &'static str> {
        let now = self.now;
        let n = self.picker.len() as usize;
        match msg {
            Message::KeepAlive | Message::Port(_) | Message::Unknown(_) => {}
            Message::Choke => {
                let peer = self.peer(id).unwrap();
                peer.peer_choking = true;
                let (key, reqs) = (peer.key, std::mem::take(&mut peer.requests));
                for (b, _) in reqs {
                    self.picker.abort(b, key);
                }
            }
            Message::Unchoke => {
                self.peer(id).unwrap().peer_choking = false;
                self.fill_requests(id, now);
            }
            Message::Interested => {
                self.peer(id).unwrap().peer_interested = true;
                self.maybe_unchoke_free_slot(id, now);
            }
            Message::NotInterested => self.peer(id).unwrap().peer_interested = false,
            Message::Have(p) => {
                if p as usize >= n {
                    return Err("have out of range");
                }
                let peer = self.peer(id).unwrap();
                if peer.bits.set(p as usize) {
                    peer.counted = true;
                    if peer.bits.all() {
                        self.events.push_back(Event::PeerSeed { peer: id });
                    }
                    let peer = self.peer(id).unwrap();
                    if peer.server {
                        peer.seed = peer.bits.all();
                    } else if peer.bits.all() {
                        // Count it once as a seed instead of once per piece.
                        peer.seed = true;
                        let mut before = peer.bits.clone();
                        before.clear(p as usize);
                        self.picker.peer_became_seed(&before);
                    } else {
                        self.picker.peer_has(p);
                    }
                    self.update_interest(id);
                }
            }
            Message::Bitfield(bytes) => {
                let bits = Bitfield::from_wire(bytes, n).ok_or("bad bitfield")?;
                let peer = self.peer(id).unwrap();
                if peer.counted {
                    return Err("late bitfield");
                }
                peer.counted = true;
                peer.seed = bits.all();
                peer.bits = bits.clone();
                if !peer.server {
                    self.picker.peer_bitfield(&bits);
                }
                if bits.all() {
                    self.events.push_back(Event::PeerSeed { peer: id });
                }
                self.update_interest(id);
            }
            Message::Request { piece, begin, len } => self.on_request(id, piece, begin, len)?,
            Message::Cancel { piece, begin, len } => {
                let peer = self.peer(id).unwrap();
                peer.incoming.retain(|r| *r != (piece, begin, len));
                peer.reads_pending.remove(&(piece, begin, len));
            }
            Message::Piece { piece, begin, data } => self.on_block(id, piece, begin, data)?,
            Message::Extended { id: 0, payload } => {
                let (value, _) = bencode::decode_prefix(payload).map_err(|_| "bad extension handshake")?;
                let dict = value.as_dict().ok_or("bad extension handshake")?;
                let mut ids = HashMap::new();
                if let Some(m) = dict.dict(b"m") {
                    for (name, v) in &m.entries {
                        if let (Ok(name), Some(v)) = (std::str::from_utf8(name), v.as_int()) {
                            if (1..=255).contains(&v) {
                                ids.insert(name.to_owned(), v as u8);
                            }
                        }
                    }
                }
                self.peer(id).unwrap().ext_ids = ids;
                self.mark_ready(id);
            }
            Message::Extended { id: ext, payload } => {
                if let Some(name) = self.config.extensions.get(usize::from(ext) - 1).cloned() {
                    self.events.push_back(Event::Extension { peer: id, name, payload: payload.to_vec() });
                }
            }
            Message::HashRequest(range) => self.on_hash_request(id, range),
            Message::Hashes { range, hashes } => self.on_hashes(id, range, hashes),
            Message::HashReject(range) => self.on_hash_reject(id, range),
        }
        Ok(())
    }

    fn update_interest(&mut self, id: PeerId) {
        let complete = self.picker.complete() && self.picker.fetch() == Fetch::Everything;
        let peer = self.peers[id.slot() as usize].as_ref().unwrap();
        // Two seeds have nothing to trade, unless the link carries signaling
        // that introduces other peers.
        let signaling = peer.ext_ids.contains_key(SIGNAL_EXTENSION) && self.config.extensions.iter().any(|e| e == SIGNAL_EXTENSION);
        if complete && peer.seed && !signaling {
            self.close(id, "both seeds");
            return;
        }
        let interested = self.picker.interested_in(&peer.bits, peer.seed);
        let peer = self.peer(id).unwrap();
        if interested != peer.am_interested {
            peer.am_interested = interested;
            let m = if interested { Message::Interested } else { Message::NotInterested };
            m.encode(&mut peer.out);
            let key = peer.key;
            self.dirty.push(key);
        }
        if interested {
            self.fill_requests(id, self.now);
        }
    }

    /// Keeps a peer's request queue full: depth follows its delivery rate.
    fn fill_requests(&mut self, id: PeerId, now: u64) {
        let Some(peer) = self.peers[id.slot() as usize].as_ref() else { return };
        if peer.peer_choking || !peer.am_interested || peer.id != id {
            return;
        }
        let depth = ((peer.down_rate * 2) / BLOCK as u64).clamp(MIN_QUEUE as u64 * 4, MAX_QUEUE as u64) as usize;
        let want = depth.saturating_sub(peer.requests.len());
        if want == 0 {
            return;
        }
        let (key, seed) = (peer.key, peer.seed);
        let server = peer.server.then_some(self.config.server_horizon_ms);
        // When a block asked for now would arrive: the queue ahead of it at the
        // peer's rate (a peer not yet measured is assumed to manage the stream's rate).
        let rate = if peer.down_rate == 0 { self.config.default_byterate.max(1) } else { peer.down_rate };
        let eta = (peer.requests.len() as u64 + 1) * BLOCK as u64 * 1000 / rate;
        let bits = std::mem::take(&mut self.peers[id.slot() as usize].as_mut().unwrap().bits);
        let mut blocks = Vec::new();
        self.picker.pick(key, &bits, seed, server, eta, want, now, &mut blocks);
        let peer = self.peers[id.slot() as usize].as_mut().unwrap();
        peer.bits = bits;
        for b in &blocks {
            let len = self.picker.block_len(*b);
            Message::Request { piece: b.piece, begin: b.block * BLOCK as u32, len }.encode(&mut peer.out);
            peer.requests.push((*b, now));
        }
        if !blocks.is_empty() {
            self.dirty.push(key);
            let pieces: Vec<u32> = blocks.iter().map(|b| b.piece).collect();
            for p in pieces {
                self.ensure_hash(p, now);
            }
        }
    }

    fn on_request(&mut self, id: PeerId, piece: u32, begin: u32, len: u32) -> Result<(), &'static str> {
        if !self.have_piece(piece) || len == 0 || len > BLOCK as u32 || u64::from(begin) + u64::from(len) > self.meta.info.piece_size(piece) {
            return Ok(());
        }
        let peer = self.peer(id).unwrap();
        if peer.am_choking {
            return Ok(());
        }
        if peer.incoming.len() >= MAX_INCOMING_REQUESTS {
            return Err("too many requests");
        }
        peer.incoming.push_back((piece, begin, len));
        self.serve_reads(id);
        Ok(())
    }

    fn serve_reads(&mut self, id: PeerId) {
        let Some(peer) = self.peer(id) else { return };
        if peer.blocked {
            return;
        }
        // At most a few reads in flight per peer; the rest wait in order.
        let mut reads = Vec::new();
        while peer.reads_pending.len() < 8 {
            let Some((piece, begin, len)) = peer.incoming.pop_front() else { break };
            peer.reads_pending.insert((piece, begin, len));
            reads.push(Event::Read { peer: id, piece, begin, len });
        }
        self.events.extend(reads);
    }

    /// The adapter read a block requested by [`Event::Read`].
    pub fn block_read(&mut self, now: u64, id: PeerId, piece: u32, begin: u32, data: &[u8]) {
        self.now = now;
        let Some(peer) = self.peer(id) else { return };
        if !peer.reads_pending.remove(&(piece, begin, data.len() as u32)) || peer.am_choking {
            self.serve_reads(id);
            self.flush();
            return;
        }
        Message::Piece { piece, begin, data }.encode(&mut peer.out);
        peer.up_interval += data.len() as u64;
        peer.up_total += data.len() as u64;
        let key = peer.key;
        self.dirty.push(key);
        self.serve_reads(id);
        self.flush();
    }

    /// The transport's send buffer is full (`true`) or drained (`false`).
    pub fn set_peer_blocked(&mut self, now: u64, id: PeerId, blocked: bool) {
        self.now = now;
        if let Some(peer) = self.peer(id) {
            peer.blocked = blocked;
        }
        if !blocked {
            self.serve_reads(id);
        }
        self.flush();
    }

    fn on_block(&mut self, id: PeerId, piece: u32, begin: u32, data: &[u8]) -> Result<(), &'static str> {
        let now = self.now;
        let peer = self.peer(id).unwrap();
        let block = Block { piece, block: begin / BLOCK as u32 };
        let Some(i) = peer.requests.iter().position(|(b, _)| *b == block) else {
            // Unrequested or cancelled: ignore, as BEP 3 allows.
            return Ok(());
        };
        peer.requests.swap_remove(i);
        peer.down_interval += data.len() as u64;
        peer.down_total += data.len() as u64;
        let key = peer.key;
        if begin % BLOCK as u32 != 0 || data.len() as u32 != self.picker.block_len(block) {
            return Err("block of the wrong size");
        }
        self.accept_block(block, data, key, Source::Peer(id), now);
        self.fill_requests(id, now);
        Ok(())
    }

    fn accept_block(&mut self, block: Block, data: &[u8], key: PeerKey, source: Source, now: u64) {
        let r = self.picker.received(block, key);
        if !r.new {
            return;
        }
        if let Some(other) = r.cancel {
            self.cancel_at(other, block);
        }
        let size = self.picker.piece_size(block.piece) as usize;
        let buf = self.buffers.entry(block.piece).or_insert_with(|| PieceBuf { data: vec![0; size], source: None });
        let at = block.block as usize * BLOCK;
        buf.data[at..at + data.len()].copy_from_slice(data);
        buf.source = match buf.source {
            None => Some(source),
            Some(s) if s == source => Some(s),
            Some(_) => Some(Source::Mixed),
        };
        if r.piece_done {
            self.finish_piece(block.piece, now);
        }
    }

    fn cancel_at(&mut self, key: PeerKey, block: Block) {
        let len = self.picker.block_len(block);
        let Some(Some(peer)) = self.peers.get_mut(key as usize) else { return };
        if let Some(i) = peer.requests.iter().position(|(b, _)| *b == block) {
            peer.requests.swap_remove(i);
            Message::Cancel { piece: block.piece, begin: block.block * BLOCK as u32, len }.encode(&mut peer.out);
            self.dirty.push(key);
        }
    }

    fn finish_piece(&mut self, piece: u32, now: u64) {
        let (file, offset) = self.meta.info.piece_location(piece).unwrap();
        let local = (offset / self.meta.info.piece_len) as usize;
        let tree = self.meta.trees[file].as_ref().unwrap();
        let buf = &self.buffers[&piece];
        match tree.verify_piece(local, &buf.data) {
            None => {
                self.awaiting_hash.insert(piece);
                self.ensure_hash(piece, now);
            }
            Some(true) => {
                let buf = self.buffers.remove(&piece).unwrap();
                self.awaiting_hash.remove(&piece);
                self.picker.piece_verified(piece);
                let source = buf.source.unwrap_or(Source::Mixed);
                self.events.push_back(Event::PieceVerified { piece, file, offset, data: buf.data, source });
                self.broadcast_have(piece);
                if self.picker.complete() && !self.completed {
                    self.completed = true;
                    self.events.push_back(Event::Complete);
                    self.refresh_all(now);
                }
            }
            Some(false) => {
                let buf = self.buffers.remove(&piece).unwrap();
                self.awaiting_hash.remove(&piece);
                self.picker.piece_failed(piece);
                let source = buf.source.unwrap_or(Source::Mixed);
                self.events.push_back(Event::HashFailed { piece, source });
                match source {
                    Source::Peer(id) => {
                        if let Some(peer) = self.peer(id) {
                            peer.hash_failures += 1;
                            if peer.hash_failures >= 2 {
                                self.close(id, "sent corrupt data");
                            }
                        }
                    }
                    Source::WebSeed(i) => {
                        let ws = &mut self.web_seeds[i];
                        ws.failures += 1;
                        ws.retry_at = now + 60_000 * u64::from(ws.failures);
                    }
                    Source::Mixed => {}
                }
            }
        }
    }

    /// Tells every peer, seeds included: a publisher learns from these that
    /// a server holds the whole torrent.
    fn broadcast_have(&mut self, piece: u32) {
        for slot in 0..self.peers.len() {
            let Some(peer) = self.peers[slot].as_mut() else { continue };
            if peer.remote.is_none() {
                continue;
            }
            Message::Have(piece).encode(&mut peer.out);
            self.dirty.push(slot as u32);
        }
        let ids: Vec<PeerId> = self.peers.iter().flatten().map(|p| p.id).collect();
        for id in ids {
            self.update_interest(id);
        }
    }

    fn refresh_all(&mut self, now: u64) {
        let ids: Vec<PeerId> = self.peers.iter().flatten().filter(|p| p.remote.is_some()).map(|p| p.id).collect();
        for id in ids {
            if self.peer(id).is_some() {
                self.update_interest(id);
                self.fill_requests(id, now);
            }
        }
    }

    // --------------------------------------------------------------- hashes

    /// Requests the piece-layer chunk holding `piece`'s hash if it is unknown.
    fn ensure_hash(&mut self, piece: u32, now: u64) {
        let Some((file, offset)) = self.meta.info.piece_location(piece) else { return };
        let local = offset / self.meta.info.piece_len;
        let Some(tree) = self.meta.trees[file].as_ref() else { return };
        if tree.piece_hash(local as usize).is_some() {
            return;
        }
        let layer = tree.pieces() as u64;
        let length = HASH_CHUNK.min(layer.next_power_of_two());
        let chunk = local / length;
        if self.hash_requests.contains_key(&(file, chunk)) {
            return;
        }
        let base = tree.base_level();
        let proof_layers = tree.height() - base - merkle::ceil_log2(length);
        let range = HashRange {
            root: tree.root(),
            base,
            index: (chunk * length) as u32,
            length: length as u32,
            proof_layers,
        };
        let target = self
            .peers
            .iter()
            .flatten()
            .filter(|p| p.remote.as_ref().is_some_and(Handshake::v2) && (p.seed || p.bits.get(piece as usize)))
            .min_by_key(|p| (p.hash_misses, p.requests.len()))
            .map(|p| p.id);
        if let Some(id) = target {
            self.hash_requests.insert((file, chunk), (id, now));
            let peer = self.peer(id).unwrap();
            Message::HashRequest(range).encode(&mut peer.out);
            let key = peer.key;
            self.dirty.push(key);
        }
    }

    fn file_of_root(&self, root: &Hash) -> Option<usize> {
        self.meta.info.files.iter().position(|f| f.root.as_ref() == Some(root))
    }

    fn on_hash_request(&mut self, id: PeerId, r: HashRange) {
        let answer = self
            .file_of_root(&r.root)
            .and_then(|f| self.meta.trees[f].as_ref())
            .and_then(|t| t.proof(r.base, u64::from(r.index), u64::from(r.length), r.proof_layers).ok());
        let peer = self.peer(id).unwrap();
        match answer {
            Some(hashes) => Message::Hashes { range: r, hashes: &hashes.concat() }.encode(&mut peer.out),
            None => Message::HashReject(r).encode(&mut peer.out),
        }
        let key = peer.key;
        self.dirty.push(key);
    }

    fn on_hashes(&mut self, id: PeerId, r: HashRange, raw: &[u8]) {
        let Some(file) = self.file_of_root(&r.root) else { return };
        let hashes: Vec<Hash> = raw.chunks(32).map(|c| c.try_into().unwrap()).collect();
        let length = u64::from(r.length);
        if length > 0 {
            self.hash_requests.remove(&(file, u64::from(r.index) / length));
        }
        let Some(tree) = self.meta.trees[file].as_mut() else { return };
        if tree.apply(r.base, u64::from(r.index), length, r.proof_layers, &hashes).is_err() {
            if let Some(peer) = self.peer(id) {
                peer.hash_misses += 1;
            }
            self.retry_hashes(self.now);
            return;
        }
        let waiting: Vec<u32> = self.awaiting_hash.iter().copied().collect();
        for p in waiting {
            self.finish_piece(p, self.now);
        }
    }

    fn on_hash_reject(&mut self, id: PeerId, r: HashRange) {
        if let Some(file) = self.file_of_root(&r.root) {
            if r.length > 0 && self.hash_requests.get(&(file, u64::from(r.index / r.length))).is_some_and(|(p, _)| *p == id) {
                self.hash_requests.remove(&(file, u64::from(r.index / r.length)));
                if let Some(peer) = self.peer(id) {
                    peer.hash_misses += 1;
                }
                self.retry_hashes(self.now);
            }
        }
    }

    /// Asks again for the hashes of pieces whose data waits on them.
    fn retry_hashes(&mut self, now: u64) {
        let waiting: Vec<u32> = self.awaiting_hash.iter().copied().collect();
        for p in waiting {
            self.ensure_hash(p, now);
        }
    }

    /// Hash requests unanswered past the request timeout go to another peer.
    fn expire_hash_requests(&mut self, now: u64) {
        let expired: Vec<((usize, u64), PeerId)> = self
            .hash_requests
            .iter()
            .filter(|(_, (_, at))| now.saturating_sub(*at) > REQUEST_TIMEOUT_MS)
            .map(|(k, (p, _))| (*k, *p))
            .collect();
        if expired.is_empty() {
            return;
        }
        for (key, id) in expired {
            self.hash_requests.remove(&key);
            if let Some(peer) = self.peer(id) {
                peer.hash_misses += 1;
            }
        }
        self.retry_hashes(now);
    }

    // ----------------------------------------------------------- extensions

    /// Sends a BEP 10 message; false if the peer does not speak `name`.
    pub fn send_extension(&mut self, now: u64, id: PeerId, name: &str, payload: &[u8]) -> bool {
        self.now = now;
        let Some(peer) = self.peer(id) else { return false };
        let Some(&ext) = peer.ext_ids.get(name) else { return false };
        Message::Extended { id: ext, payload }.encode(&mut peer.out);
        let key = peer.key;
        self.dirty.push(key);
        self.flush();
        true
    }

    // -------------------------------------------------------------- closing

    fn close(&mut self, id: PeerId, reason: &'static str) {
        if let Some(peer) = self.peer(id) {
            // What was queued for the peer (such as a final `have`) goes out before the close.
            if !peer.out.is_empty() {
                let data = std::mem::take(&mut peer.out);
                self.events.push_back(Event::Send { peer: id, data });
            }
            self.events.push_back(Event::Close { peer: id, reason });
            self.remove_peer(id);
        }
    }

    /// The connection is gone.
    pub fn peer_closed(&mut self, now: u64, id: PeerId) {
        self.now = now;
        self.remove_peer(id);
        self.schedule(now);
        self.flush();
    }

    fn remove_peer(&mut self, id: PeerId) {
        let Some(peer) = self.peers.get_mut(id.slot() as usize).and_then(Option::take) else { return };
        if peer.id != id {
            self.peers[id.slot() as usize] = Some(peer);
            return;
        }
        if peer.counted && !peer.server {
            let bits = if peer.seed { Bitfield::full(peer.bits.len()) } else { peer.bits.clone() };
            self.picker.peer_gone(&bits, peer.key);
        } else {
            self.picker.forget_peer(peer.key);
        }
        let asked = self.hash_requests.len();
        self.hash_requests.retain(|_, (p, _)| *p != id);
        if self.hash_requests.len() != asked {
            self.retry_hashes(self.now);
        }
        if self.optimistic == Some(id) {
            self.optimistic = None;
        }
        self.free_keys.push(peer.key);
    }

    // ------------------------------------------------------------ web seeds

    /// Adds a web seed; the adapter maps its index to a base URL.
    pub fn add_web_seed(&mut self, now: u64) -> usize {
        self.now = now;
        let key = self.alloc_key();
        self.web_seeds.push(WebSeed { key, failures: 0, retry_at: 0 });
        self.schedule(now);
        self.flush();
        self.web_seeds.len() - 1
    }

    fn schedule_web_seeds(&mut self, now: u64) {
        let always = self.config.web_seed_always;
        let horizon = self.config.server_horizon_ms;
        for seed in 0..self.web_seeds.len() {
            if self.web_seeds[seed].retry_at > now {
                continue;
            }
            while self.http.iter().filter(|h| h.seed == seed).count() < self.config.web_seed_parallel {
                let first = if always {
                    self.picker.first_whole(|_, _, _| true)
                } else {
                    let streaming = self.picker.fetch() == Fetch::Streaming;
                    self.picker.first_whole(|_, deadline, avail| match deadline {
                        Some(d) if d <= now + horizon => true,
                        Some(_) if streaming => false,
                        _ => avail == 0,
                    })
                };
                let Some(first) = first else { break };
                if !self.start_http(seed, first, now) {
                    break;
                }
            }
        }
    }

    fn start_http(&mut self, seed: usize, first: u32, now: u64) -> bool {
        let key = self.web_seeds[seed].key;
        if !self.picker.claim_whole(first, key, now) {
            return false;
        }
        let (file, offset) = self.meta.info.piece_location(first).unwrap();
        let f = &self.meta.info.files[file];
        let max_pieces = (self.config.web_seed_range / self.meta.info.piece_len).max(1) as u32;
        let mut last = first;
        let horizon = self.config.server_horizon_ms;
        while last + 1 < f.first_piece + f.pieces
            && last + 1 - first < max_pieces
            && (self.config.web_seed_always || self.picker.server_may_serve(last + 1, now, horizon))
            && self.picker.claim_whole(last + 1, key, now)
        {
            last += 1;
        }
        let end = (u64::from(last - f.first_piece + 1) * self.meta.info.piece_len).min(f.len);
        let id = self.next_http;
        self.next_http += 1;
        self.http.push(HttpReq { id, seed, first, last, received: 0, len: end - offset });
        self.events.push_back(Event::HttpGet { id, seed, file, start: offset, end });
        for p in first..=last {
            self.ensure_hash(p, now);
        }
        true
    }

    /// Body bytes of a web seed response, in order.
    pub fn web_seed_data(&mut self, now: u64, id: u64, mut data: &[u8]) {
        self.now = now;
        let Some(i) = self.http.iter().position(|h| h.id == id) else { return };
        let pl = self.meta.info.piece_len;
        let (seed, first, last) = (self.http[i].seed, self.http[i].first, self.http[i].last);
        let key = self.web_seeds[seed].key;
        while !data.is_empty() {
            let received = self.http[i].received;
            let piece = first + (received / pl) as u32;
            if piece > last {
                break;
            }
            let in_piece = received % pl;
            let size = u64::from(self.picker.piece_size(piece));
            let take = ((size - in_piece) as usize).min(data.len());
            // Copy into the piece buffer block by block, so verification sees whole blocks.
            let buf = self.buffers.entry(piece).or_insert_with(|| PieceBuf { data: vec![0; size as usize], source: None });
            buf.data[in_piece as usize..in_piece as usize + take].copy_from_slice(&data[..take]);
            buf.source = match buf.source {
                None => Some(Source::WebSeed(seed)),
                Some(s) if s == Source::WebSeed(seed) => Some(s),
                Some(_) => Some(Source::Mixed),
            };
            self.http[i].received += take as u64;
            data = &data[take..];
            let filled = in_piece + take as u64;
            // Blocks whose last byte arrived in this chunk.
            let mut finished = false;
            for blk in in_piece / BLOCK as u64..filled.div_ceil(BLOCK as u64) {
                let end = ((blk + 1) * BLOCK as u64).min(size);
                if end > in_piece && end <= filled {
                    let block = Block { piece, block: blk as u32 };
                    let r = self.picker.received(block, key);
                    if let Some(other) = r.cancel {
                        self.cancel_at(other, block);
                    }
                    finished |= r.piece_done;
                }
            }
            if finished {
                self.finish_piece(piece, now);
            }
        }
        self.flush();
    }

    /// The response ended (complete or not). Unreceived pieces become pickable again.
    pub fn web_seed_done(&mut self, now: u64, id: u64, ok: bool) {
        self.now = now;
        let Some(i) = self.http.iter().position(|h| h.id == id) else { return };
        let req = self.http.swap_remove(i);
        let key = self.web_seeds[req.seed].key;
        let ws = &mut self.web_seeds[req.seed];
        if ok && req.received == req.len {
            ws.failures = 0;
        } else {
            ws.failures += 1;
            ws.retry_at = now + 1000 * (1u64 << ws.failures.min(6));
        }
        for p in req.first..=req.last {
            if !self.have_piece(p) && !self.awaiting_hash.contains(&p) {
                self.buffers.remove(&p);
                self.picker.piece_failed(p);
            }
        }
        self.picker.forget_peer(key);
        self.schedule(now);
        self.flush();
    }

    // -------------------------------------------------------------- streams

    /// The player's byte rate for `file`, from its duration.
    pub fn set_byterate(&mut self, file: usize, bytes_per_sec: u64) {
        self.byterates.insert(file, bytes_per_sec.max(1));
    }

    fn byterate(&self, file: usize) -> u64 {
        self.byterates.get(&file).copied().unwrap_or(self.config.default_byterate)
    }

    fn window_for(&self, file: usize, offset: u64, deadline: u64) -> Option<Window> {
        let f = &self.meta.info.files[file];
        if f.pieces == 0 {
            return None;
        }
        let pl = self.meta.info.piece_len;
        let rate = self.byterate(file);
        let start = f.first_piece + (offset.min(f.len - 1) / pl) as u32;
        let ahead = (rate * self.config.readahead_secs).div_ceil(pl).max(4) as u32;
        let end = (start + ahead).min(f.first_piece + f.pieces);
        Some(Window { start, end, deadline, ms_per_piece: (pl * 1000 / rate).max(1) })
    }

    fn update_edges(&mut self) {
        let pl = self.meta.info.piece_len;
        let n = self.config.edge_bytes.div_ceil(pl).max(1) as u32;
        let mut files: Vec<usize> = self.streams.values().map(|s| s.file).chain(self.playheads.keys().copied()).collect();
        files.sort_unstable();
        files.dedup();
        let mut edges = Vec::new();
        for file in files {
            let f = &self.meta.info.files[file];
            let k = n.min(f.pieces);
            edges.extend(f.first_piece..f.first_piece + k);
            edges.extend((f.first_piece + f.pieces - k)..f.first_piece + f.pieces);
        }
        edges.dedup();
        self.picker.set_edges(edges);
    }

    /// When a read at `offset` of `file` is due: now, unless the playhead is
    /// known and behind it, then when playback reaches it.
    fn read_deadline(&self, file: usize, offset: u64, now: u64) -> u64 {
        match self.playheads.get(&file) {
            Some(&(playhead, at)) => {
                let rate = self.byterate(file);
                let reached = at + offset.saturating_sub(playhead) * 1000 / rate;
                reached.max(now)
            }
            None => now,
        }
    }

    /// A player read at `offset` of `file` (a range request).
    pub fn open_stream(&mut self, now: u64, id: u64, file: usize, offset: u64) {
        self.now = now;
        self.streams.insert(id, Stream { file, offset });
        let w = self.window_for(file, offset, self.read_deadline(file, offset, now));
        self.picker.set_window(id << 1, w);
        self.update_edges();
        self.refresh_all(now);
        self.schedule(now);
        self.flush();
    }

    /// The read delivered up to `offset`.
    pub fn advance_stream(&mut self, now: u64, id: u64, offset: u64) {
        self.now = now;
        let Some(s) = self.streams.get_mut(&id) else { return };
        s.offset = offset;
        let file = s.file;
        let w = self.window_for(file, offset, self.read_deadline(file, offset, now));
        self.picker.set_window(id << 1, w);
        self.refresh_all(now);
        self.schedule(now);
        self.flush();
    }

    pub fn close_stream(&mut self, now: u64, id: u64) {
        self.now = now;
        if self.streams.remove(&id).is_some() {
            self.picker.set_window(id << 1, None);
            self.update_edges();
        }
        self.flush();
    }

    /// The playhead of `file` is at byte `offset`; the window ahead of it is due in playback time.
    pub fn set_playhead(&mut self, now: u64, file: usize, offset: u64) {
        self.now = now;
        self.playheads.insert(file, (offset, now));
        let w = self.window_for(file, offset, now);
        self.picker.set_window(((file as u64) << 1) | 1, w);
        self.update_edges();
        self.refresh_all(now);
        self.schedule(now);
        self.flush();
    }

    // ----------------------------------------------------------------- time

    /// Drives timers: choking, request timeouts, keep-alives and web seeds.
    pub fn tick(&mut self, now: u64) {
        self.now = now;
        // Rates: an average over seconds, updated every tick.
        let elapsed = now.saturating_sub(self.last_rate).max(1);
        if elapsed >= 1000 {
            self.last_rate = now;
            for peer in self.peers.iter_mut().flatten() {
                peer.down_rate = (peer.down_rate + peer.down_interval * 1000 / elapsed) / 2;
                peer.up_rate = (peer.up_rate + peer.up_interval * 1000 / elapsed) / 2;
                peer.down_interval = 0;
                peer.up_interval = 0;
            }
        }
        if now >= self.last_choke + CHOKE_INTERVAL_MS {
            self.last_choke = now;
            self.rechoke(now);
        }
        let mut timed_out = Vec::new();
        let mut idle = Vec::new();
        for peer in self.peers.iter_mut().flatten() {
            if !peer.requests.is_empty() && now.saturating_sub(peer.last_recv) > REQUEST_TIMEOUT_MS {
                timed_out.push((peer.key, std::mem::take(&mut peer.requests)));
            }
            if now.saturating_sub(peer.last_send) > KEEPALIVE_MS {
                Message::KeepAlive.encode(&mut peer.out);
                self.dirty.push(peer.key);
            }
            if now.saturating_sub(peer.last_recv) > IDLE_CLOSE_MS && !peer.am_interested && !peer.peer_interested {
                idle.push(peer.id);
            }
        }
        for (key, reqs) in timed_out {
            for (b, _) in reqs {
                self.picker.abort(b, key);
            }
        }
        for id in idle {
            self.close(id, "idle");
        }
        self.expire_hash_requests(now);
        // Time makes window pieces due for servers: refill every queue.
        let ready: Vec<PeerId> = self.peers.iter().flatten().filter(|p| p.remote.is_some()).map(|p| p.id).collect();
        for id in ready {
            self.fill_requests(id, now);
        }
        self.schedule(now);
        self.flush();
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Tit-for-tat: unchoke the interested peers that give us the most (or,
    /// seeding, take from us fastest), plus one optimistic unchoke rotated
    /// every 30 seconds.
    fn rechoke(&mut self, now: u64) {
        let seeding = self.picker.complete();
        let mut interested: Vec<(u64, u64, PeerId)> = self
            .peers
            .iter()
            .flatten()
            .filter(|p| p.peer_interested && p.remote.is_some())
            .map(|p| (if seeding { p.up_rate } else { p.down_rate }, u64::MAX - p.last_unchoked, p.id))
            .collect();
        interested.sort_unstable_by(|a, b| b.cmp(a));
        let regular = self.config.upload_slots.saturating_sub(1).max(1);
        let mut unchoke: HashSet<PeerId> = interested.iter().take(regular).map(|x| x.2).collect();
        if now >= self.last_optimistic + OPTIMISTIC_INTERVAL_MS || self.optimistic.is_none_or(|o| self.peer(o).is_none()) {
            self.last_optimistic = now;
            let choked: Vec<PeerId> = interested.iter().skip(regular).map(|x| x.2).collect();
            self.optimistic = if choked.is_empty() { None } else { Some(choked[(self.rand() % choked.len() as u64) as usize]) };
        }
        if let Some(o) = self.optimistic {
            unchoke.insert(o);
        }
        let ids: Vec<PeerId> = self.peers.iter().flatten().map(|p| p.id).collect();
        for id in ids {
            self.set_choke(id, !unchoke.contains(&id), now);
        }
    }

    fn set_choke(&mut self, id: PeerId, choke: bool, now: u64) {
        let Some(peer) = self.peer(id) else { return };
        if peer.am_choking == choke || peer.remote.is_none() {
            return;
        }
        peer.am_choking = choke;
        if choke {
            Message::Choke.encode(&mut peer.out);
            peer.incoming.clear();
            peer.reads_pending.clear();
        } else {
            peer.last_unchoked = now;
            Message::Unchoke.encode(&mut peer.out);
        }
        let key = peer.key;
        self.dirty.push(key);
    }

    /// An interested peer is unchoked at once while upload slots are free.
    fn maybe_unchoke_free_slot(&mut self, id: PeerId, now: u64) {
        let unchoked = self.peers.iter().flatten().filter(|p| !p.am_choking).count();
        if unchoked < self.config.upload_slots {
            self.set_choke(id, false, now);
        }
    }

    fn schedule(&mut self, now: u64) {
        if !self.web_seeds.is_empty() && !self.picker.complete() {
            self.schedule_web_seeds(now);
        }
    }

    fn flush(&mut self) {
        let now = self.now;
        let mut dirty = std::mem::take(&mut self.dirty);
        dirty.sort_unstable();
        dirty.dedup();
        for key in dirty {
            if let Some(Some(peer)) = self.peers.get_mut(key as usize) {
                if !peer.out.is_empty() {
                    peer.last_send = now;
                    let data = std::mem::take(&mut peer.out);
                    self.events.push_back(Event::Send { peer: peer.id, data });
                }
            }
        }
    }
}
