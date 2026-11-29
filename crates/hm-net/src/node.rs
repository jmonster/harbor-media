//! A native node: one task owns every torrent's sans-IO engine and drives it
//! from its connections (TCP, uTP, WebRTC data channels), its store and a
//! one-second clock.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::Result;
use bytes::Bytes;
use hm_core::bitfield::Bitfield;
use hm_core::merkle::Hash;
use hm_core::metainfo::Metainfo;
use hm_core::picker::Fetch;
use hm_core::torrent::{Config, Event, PeerId, Source, Torrent};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::store::Store;

/// Bytes queued to a connection before its peer stops being served.
const HIGH_WATER: usize = 1 << 20;
const LOW_WATER: usize = 256 << 10;
/// Bytes queued to a connection that does not read (hash replies, haves and
/// protocol messages keep coming while uploads pause) before it is closed.
const MAX_QUEUED: usize = 16 << 20;
/// Bytes received from a connection and not yet processed before its reader
/// waits: the node task, not the network, sets the pace.
const INBOUND_HIGH: usize = 1 << 20;
/// Connections per torrent.
pub const MAX_PEERS_PER_TORRENT: usize = 400;

/// What a transport writes; `Close` ends the connection.
#[derive(Debug)]
pub enum Out {
    Data(Bytes),
    Close,
}

/// A connection handed to the node: its writer and queued byte count.
#[derive(Clone)]
pub struct Conn {
    pub id: u64,
    pub label: String,
    tx: mpsc::UnboundedSender<Out>,
    queued: Arc<AtomicUsize>,
    inbound: Arc<Inbound>,
}

/// Received bytes the node task has not processed yet, and the reader's
/// wake-up; and whether the node gave up on the connection.
#[derive(Default)]
struct Inbound {
    bytes: AtomicUsize,
    ready: tokio::sync::Notify,
    closed: AtomicBool,
    aborted: AtomicBool,
    abort: tokio::sync::Notify,
    ended: tokio::sync::Notify,
}

impl Inbound {
    fn release(&self, n: usize) {
        let before = self.bytes.fetch_sub(n, Ordering::AcqRel);
        if before > INBOUND_HIGH && before - n <= INBOUND_HIGH {
            self.ready.notify_one();
        }
    }
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.ready.notify_one();
        self.ended.notify_waiters();
    }
    /// Closes without flushing what is queued: the peer stopped reading.
    fn abort(&self) {
        self.close();
        self.aborted.store(true, Ordering::Release);
        self.abort.notify_waiters();
    }
}

/// The transport's reading half: hands received bytes to the node, waiting
/// while the node is more than [`INBOUND_HIGH`] bytes behind.
pub struct ConnReader {
    pub id: u64,
    inbound: Arc<Inbound>,
    node: mpsc::UnboundedSender<Cmd>,
}

impl ConnReader {
    /// Queues `bytes` for the node; false once the node closed the connection.
    pub async fn push(&self, bytes: Bytes) -> bool {
        if self.inbound.closed.load(Ordering::Acquire) {
            return false;
        }
        let n = bytes.len();
        self.inbound.bytes.fetch_add(n, Ordering::AcqRel);
        if self.node.send(Cmd::Data { conn: self.id, bytes }).is_err() {
            return false;
        }
        while self.inbound.bytes.load(Ordering::Acquire) > INBOUND_HIGH {
            if self.inbound.closed.load(Ordering::Acquire) {
                return false;
            }
            self.inbound.ready.notified().await;
        }
        !self.inbound.closed.load(Ordering::Acquire)
    }

    /// Resolves once the node closed the connection: stop reading.
    pub async fn ended(&self) {
        loop {
            let notified = self.inbound.ended.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inbound.closed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// The transport closed.
    pub fn closed(&self) {
        let _ = self.node.send(Cmd::Closed { conn: self.id });
    }
}

/// See [`ConnWriter::abort_signal`].
pub struct AbortSignal(Arc<Inbound>);

impl AbortSignal {
    pub async fn aborted(&self) {
        loop {
            let notified = self.0.abort.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.aborted.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

/// The transport's half: receive what to write, report what was written.
pub struct ConnWriter {
    pub id: u64,
    pub rx: mpsc::UnboundedReceiver<Out>,
    queued: Arc<AtomicUsize>,
    inbound: Arc<Inbound>,
    node: mpsc::UnboundedSender<Cmd>,
}

impl ConnWriter {
    /// Resolves once the node drops the connection without flushing it (its
    /// peer stopped reading); a pending write should be abandoned.
    pub fn abort_signal(&self) -> AbortSignal {
        AbortSignal(self.inbound.clone())
    }

    /// Records that `n` queued bytes left for the network.
    pub fn written(&self, n: usize) {
        let before = self.queued.fetch_sub(n, Ordering::AcqRel);
        if before >= LOW_WATER && before - n < LOW_WATER {
            let _ = self.node.send(Cmd::Drained { conn: self.id });
        }
    }
}

/// Node-level happenings for the server's other parts (signaling relay, UI, tests).
#[derive(Debug, Clone)]
pub enum NodeEvent {
    PieceVerified { infohash: Hash, piece: u32, source: String },
    Complete { infohash: Hash },
    PeerReady { infohash: Hash, conn: u64, label: String, extensions: Vec<String>, peer_id: [u8; 20] },
    Extension { infohash: Hash, conn: u64, name: String, payload: Bytes },
    PeerClosed { infohash: Hash, conn: u64 },
    /// A peer's bitfield became complete.
    PeerSeed { infohash: Hash, conn: u64, label: String },
}

/// A torrent as other tasks see it.
#[derive(Clone)]
pub struct View {
    pub meta: Arc<Metainfo>,
    pub have: Bitfield,
}

#[derive(Default)]
pub struct Shared {
    pub torrents: RwLock<HashMap<Hash, View>>,
}

impl Shared {
    /// The full infohash for a handshake's truncated one.
    pub fn by_short(&self, short: &[u8; 20]) -> Option<Hash> {
        self.torrents.read().unwrap().keys().find(|h| &h[..20] == short).copied()
    }
}

pub enum Cmd {
    Add { meta: Metainfo, have: Bitfield, fetch: Fetch, reply: oneshot::Sender<()> },
    Remove { infohash: Hash },
    Connect { infohash: Hash, conn: Conn },
    Data { conn: u64, bytes: Bytes },
    Closed { conn: u64 },
    Drained { conn: u64 },
    ReadDone { conn: u64, piece: u32, begin: u32, data: Vec<u8> },
    ReadFailed { conn: u64 },
    SendExtension { conn: u64, name: String, payload: Bytes },
    Stats { infohash: Hash, reply: oneshot::Sender<Vec<hm_core::torrent::PeerStats>> },
    Stream { infohash: Hash, op: StreamOp },
}

/// A player's reads and playhead, for the deadline window.
#[derive(Debug, Clone, Copy)]
pub enum StreamOp {
    Open { id: u64, file: usize, offset: u64 },
    Advance { id: u64, offset: u64 },
    Close { id: u64 },
    Playhead { file: usize, offset: u64 },
    Byterate { file: usize, bytes_per_sec: u64 },
}

#[derive(Clone)]
pub struct Node {
    tx: mpsc::UnboundedSender<Cmd>,
    pub shared: Arc<Shared>,
    pub events: broadcast::Sender<NodeEvent>,
    pub store: Store,
    pub peer_id: [u8; 20],
    next_conn: Arc<AtomicUsize>,
}

pub struct NodeConfig {
    pub store: Store,
    pub peer_id: [u8; 20],
    pub upload_slots: usize,
    pub extensions: Vec<String>,
    pub seed: u64,
}

struct Entry {
    t: Torrent,
    meta: Arc<Metainfo>,
    have_dirty: bool,
    conns: usize,
}

struct Live {
    infohash: Hash,
    peer: PeerId,
    conn: Conn,
    blocked: bool,
}

impl Node {
    /// Starts the node task.
    pub fn start(config: NodeConfig) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::default());
        let (events, _) = broadcast::channel(4096);
        let node = Self {
            tx: tx.clone(),
            shared: shared.clone(),
            events: events.clone(),
            store: config.store.clone(),
            peer_id: config.peer_id,
            next_conn: Arc::new(AtomicUsize::new(1)),
        };
        let actor = Actor {
            config,
            tx,
            shared,
            events,
            torrents: HashMap::new(),
            conns: HashMap::new(),
            by_peer: HashMap::new(),
            start: Instant::now(),
            seed_counter: 0,
        };
        tokio::spawn(actor.run(rx));
        node
    }

    /// Loads every torrent in the store.
    pub async fn load_store(&self, fetch: Fetch) -> Result<usize> {
        let mut n = 0;
        for ih in self.store.list()? {
            if let Some(e) = self.store.load(&ih)? {
                self.add(e.meta, e.have, fetch).await;
                n += 1;
            }
        }
        Ok(n)
    }

    pub async fn add(&self, meta: Metainfo, have: Bitfield, fetch: Fetch) {
        let (reply, done) = oneshot::channel();
        let _ = self.tx.send(Cmd::Add { meta, have, fetch, reply });
        let _ = done.await;
    }

    pub fn remove(&self, infohash: Hash) {
        let _ = self.tx.send(Cmd::Remove { infohash });
    }

    /// A new connection for `infohash`: returns the half the transport feeds
    /// received bytes to (and reports the end through) and the half it drains.
    pub fn connect(&self, infohash: Hash, label: String) -> (ConnReader, ConnWriter) {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed) as u64;
        let (tx, rx) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let inbound = Arc::new(Inbound::default());
        let conn = Conn { id, label, tx, queued: queued.clone(), inbound: inbound.clone() };
        let _ = self.tx.send(Cmd::Connect { infohash, conn });
        (ConnReader { id, inbound: inbound.clone(), node: self.tx.clone() }, ConnWriter { id, rx, queued, inbound, node: self.tx.clone() })
    }

    pub fn send_extension(&self, conn: u64, name: &str, payload: Bytes) {
        let _ = self.tx.send(Cmd::SendExtension { conn, name: name.to_owned(), payload });
    }

    pub async fn stats(&self, infohash: Hash) -> Vec<hm_core::torrent::PeerStats> {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(Cmd::Stats { infohash, reply });
        rx.await.unwrap_or_default()
    }

    pub fn stream(&self, infohash: Hash, op: StreamOp) {
        let _ = self.tx.send(Cmd::Stream { infohash, op });
    }

    /// Resolves once `piece` of `infohash` is verified (or the torrent is gone).
    pub async fn wait_piece(&self, infohash: Hash, piece: u32) -> bool {
        let mut events = self.events.subscribe();
        loop {
            match self.view(&infohash) {
                Some(v) if v.have.get(piece as usize) => return true,
                None => return false,
                _ => {}
            }
            match events.recv().await {
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return false,
            }
        }
    }

    pub fn view(&self, infohash: &Hash) -> Option<View> {
        self.shared.torrents.read().unwrap().get(infohash).cloned()
    }
}

struct Actor {
    config: NodeConfig,
    tx: mpsc::UnboundedSender<Cmd>,
    shared: Arc<Shared>,
    events: broadcast::Sender<NodeEvent>,
    torrents: HashMap<Hash, Entry>,
    conns: HashMap<u64, Live>,
    by_peer: HashMap<(Hash, PeerId), u64>,
    start: Instant,
    seed_counter: u64,
}

impl Actor {
    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { return };
                    self.handle(cmd);
                }
                _ = tick.tick() => self.tick(),
            }
        }
    }

    fn tick(&mut self) {
        let now = self.now();
        let keys: Vec<Hash> = self.torrents.keys().copied().collect();
        for ih in keys {
            let e = self.torrents.get_mut(&ih).unwrap();
            e.t.tick(now);
            if e.have_dirty {
                e.have_dirty = false;
                if let Err(err) = self.config.store.save_have(&ih, e.t.have()) {
                    tracing::warn!(%err, "saving have");
                }
            }
            self.drain(ih);
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        let now = self.now();
        match cmd {
            Cmd::Add { meta, have, fetch, reply } => {
                let ih = meta.info.infohash;
                if !self.torrents.contains_key(&ih) {
                    self.seed_counter += 1;
                    let config = Config {
                        peer_id: self.config.peer_id,
                        fetch,
                        seed: self.config.seed ^ self.seed_counter,
                        upload_slots: self.config.upload_slots,
                        extensions: self.config.extensions.clone(),
                        ..Config::default()
                    };
                    let shared_meta = Arc::new(meta.clone());
                    let view = View { meta: shared_meta.clone(), have: have.clone() };
                    self.shared.torrents.write().unwrap().insert(ih, view);
                    self.torrents.insert(ih, Entry { t: Torrent::new(meta, have, config), meta: shared_meta, have_dirty: false, conns: 0 });
                }
                let _ = reply.send(());
            }
            Cmd::Remove { infohash } => {
                self.torrents.remove(&infohash);
                self.shared.torrents.write().unwrap().remove(&infohash);
                let ids: Vec<u64> = self.conns.iter().filter(|(_, l)| l.infohash == infohash).map(|(id, _)| *id).collect();
                for id in ids {
                    if let Some(l) = self.conns.remove(&id) {
                        let _ = l.conn.tx.send(Out::Close);
                        l.conn.inbound.close();
                        self.by_peer.remove(&(l.infohash, l.peer));
                    }
                }
            }
            Cmd::Connect { infohash, conn } => {
                let Some(e) = self.torrents.get_mut(&infohash).filter(|e| e.conns < MAX_PEERS_PER_TORRENT) else {
                    let _ = conn.tx.send(Out::Close);
                    conn.inbound.close();
                    return;
                };
                e.conns += 1;
                let peer = e.t.add_peer(now);
                self.by_peer.insert((infohash, peer), conn.id);
                self.conns.insert(conn.id, Live { infohash, peer, conn, blocked: false });
                self.drain(infohash);
            }
            Cmd::Data { conn, bytes } => {
                let Some(l) = self.conns.get(&conn) else { return };
                let (ih, peer, inbound) = (l.infohash, l.peer, l.conn.inbound.clone());
                if let Some(e) = self.torrents.get_mut(&ih) {
                    e.t.peer_data(now, peer, &bytes);
                    self.drain(ih);
                }
                inbound.release(bytes.len());
            }
            Cmd::ReadFailed { conn } => {
                if let Some(ih) = self.close_conn(conn, false) {
                    self.drain(ih);
                }
            }
            Cmd::Closed { conn } => {
                if let Some(l) = self.conns.remove(&conn) {
                    self.by_peer.remove(&(l.infohash, l.peer));
                    l.conn.inbound.close();
                    if let Some(e) = self.torrents.get_mut(&l.infohash) {
                        e.conns -= 1;
                        e.t.peer_closed(now, l.peer);
                        let _ = self.events.send(NodeEvent::PeerClosed { infohash: l.infohash, conn });
                        self.drain(l.infohash);
                    }
                }
            }
            Cmd::Drained { conn } => {
                let Some(l) = self.conns.get_mut(&conn) else { return };
                if l.blocked && l.conn.queued.load(Ordering::Acquire) < LOW_WATER {
                    l.blocked = false;
                    let (ih, peer) = (l.infohash, l.peer);
                    if let Some(e) = self.torrents.get_mut(&ih) {
                        e.t.set_peer_blocked(now, peer, false);
                        self.drain(ih);
                    }
                }
            }
            Cmd::ReadDone { conn, piece, begin, data } => {
                let Some(l) = self.conns.get(&conn) else { return };
                let (ih, peer) = (l.infohash, l.peer);
                if let Some(e) = self.torrents.get_mut(&ih) {
                    e.t.block_read(now, peer, piece, begin, &data);
                    self.drain(ih);
                }
            }
            Cmd::SendExtension { conn, name, payload } => {
                let Some(l) = self.conns.get(&conn) else { return };
                let (ih, peer) = (l.infohash, l.peer);
                if let Some(e) = self.torrents.get_mut(&ih) {
                    e.t.send_extension(now, peer, &name, &payload);
                    self.drain(ih);
                }
            }
            Cmd::Stream { infohash, op } => {
                let Some(e) = self.torrents.get_mut(&infohash) else { return };
                match op {
                    StreamOp::Open { id, file, offset } => e.t.open_stream(now, id, file, offset),
                    StreamOp::Advance { id, offset } => e.t.advance_stream(now, id, offset),
                    StreamOp::Close { id } => e.t.close_stream(now, id),
                    StreamOp::Playhead { file, offset } => e.t.set_playhead(now, file, offset),
                    StreamOp::Byterate { file, bytes_per_sec } => e.t.set_byterate(file, bytes_per_sec),
                }
                self.drain(infohash);
            }
            Cmd::Stats { infohash, reply } => {
                let stats = self.torrents.get(&infohash).map(|e| e.t.peer_stats()).unwrap_or_default();
                let _ = reply.send(stats);
            }
        }
    }

    /// Ends a connection from this side: the torrent forgets the peer, the
    /// transport closes. The caller drains the torrent's events.
    fn close_conn(&mut self, conn: u64, abort: bool) -> Option<Hash> {
        let l = self.conns.remove(&conn)?;
        let _ = l.conn.tx.send(Out::Close);
        if abort {
            l.conn.inbound.abort();
        } else {
            l.conn.inbound.close();
        }
        self.by_peer.remove(&(l.infohash, l.peer));
        let now = self.now();
        if let Some(e) = self.torrents.get_mut(&l.infohash) {
            e.conns -= 1;
            e.t.peer_closed(now, l.peer);
            let _ = self.events.send(NodeEvent::PeerClosed { infohash: l.infohash, conn });
        }
        Some(l.infohash)
    }

    fn conn_of(&self, ih: Hash, peer: PeerId) -> Option<u64> {
        self.by_peer.get(&(ih, peer)).copied()
    }

    /// Carries out every event the torrent queued.
    fn drain(&mut self, ih: Hash) {
        loop {
            let Some(e) = self.torrents.get_mut(&ih) else { return };
            let Some(ev) = e.t.poll() else { return };
            match ev {
                Event::Send { peer, data } => {
                    let Some(id) = self.conn_of(ih, peer) else { continue };
                    let l = self.conns.get_mut(&id).unwrap();
                    let n = data.len();
                    let queued = l.conn.queued.fetch_add(n, Ordering::AcqRel) + n;
                    if queued > MAX_QUEUED {
                        tracing::debug!(conn = id, queued, "closing a connection that does not read");
                        self.close_conn(id, true);
                        continue;
                    }
                    let _ = l.conn.tx.send(Out::Data(Bytes::from(data)));
                    if queued > HIGH_WATER && !l.blocked {
                        l.blocked = true;
                        let now = self.now();
                        self.torrents.get_mut(&ih).unwrap().t.set_peer_blocked(now, peer, true);
                    }
                }
                Event::Close { peer, .. } => {
                    if let Some(id) = self.conn_of(ih, peer) {
                        if let Some(l) = self.conns.remove(&id) {
                            let _ = l.conn.tx.send(Out::Close);
                            l.conn.inbound.close();
                            if let Some(e) = self.torrents.get_mut(&ih) {
                                e.conns -= 1;
                            }
                        }
                        self.by_peer.remove(&(ih, peer));
                        let _ = self.events.send(NodeEvent::PeerClosed { infohash: ih, conn: id });
                    }
                }
                Event::Read { peer, piece, begin, len } => {
                    let meta = e.meta.clone();
                    let Some(id) = self.conn_of(ih, peer) else { continue };
                    let store = self.config.store.clone();
                    let tx = self.tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let (file, offset) = meta.info.piece_location(piece).unwrap();
                        match store.read(&meta, file, offset + u64::from(begin), len as usize) {
                            Ok(data) => {
                                let _ = tx.send(Cmd::ReadDone { conn: id, piece, begin, data });
                            }
                            Err(err) => {
                                tracing::warn!(%err, "read for upload");
                                let _ = tx.send(Cmd::ReadFailed { conn: id });
                            }
                        }
                    });
                }
                Event::PieceVerified { piece, file, offset, data, source } => {
                    // Written before any peer can request it: reads happen only after this returns.
                    let meta = e.t.meta();
                    if let Err(err) = self.config.store.write(meta, file, offset, &data) {
                        tracing::error!(%err, "writing a verified piece");
                    }
                    e.have_dirty = true;
                    let have = e.t.have().clone();
                    if let Some(v) = self.shared.torrents.write().unwrap().get_mut(&ih) {
                        v.have = have;
                    }
                    let source = match source {
                        Source::Peer(p) => self.conn_of(ih, p).and_then(|c| self.conns.get(&c)).map_or("peer".into(), |l| format!("peer:{}", l.conn.label)),
                        Source::WebSeed(i) => format!("web:{i}"),
                        Source::Mixed => "mixed".into(),
                    };
                    let _ = self.events.send(NodeEvent::PieceVerified { infohash: ih, piece, source });
                }
                Event::HashFailed { piece, .. } => tracing::warn!(piece, "piece failed verification"),
                Event::HttpGet { id, .. } => {
                    let now = self.start.elapsed().as_millis() as u64;
                    e.t.web_seed_done(now, id, false);
                }
                Event::HttpCancel { .. } => {}
                Event::PeerReady { peer, extensions, peer_id } => {
                    if let Some(id) = self.conn_of(ih, peer) {
                        let label = self.conns[&id].conn.label.clone();
                        let _ = self.events.send(NodeEvent::PeerReady { infohash: ih, conn: id, label, extensions, peer_id });
                    }
                }
                Event::Extension { peer, name, payload } => {
                    if let Some(id) = self.conn_of(ih, peer) {
                        let _ = self.events.send(NodeEvent::Extension { infohash: ih, conn: id, name, payload: Bytes::from(payload) });
                    }
                }
                Event::PeerSeed { peer } => {
                    if let Some(id) = self.conn_of(ih, peer) {
                        let label = self.conns[&id].conn.label.clone();
                        let _ = self.events.send(NodeEvent::PeerSeed { infohash: ih, conn: id, label });
                    }
                }
                Event::Complete => {
                    let have = e.t.have().clone();
                    e.have_dirty = false;
                    // The piece layers are known now: serve the full .torrent.
                    e.meta = Arc::new(e.t.meta().clone());
                    if let Some(v) = self.shared.torrents.write().unwrap().get_mut(&ih) {
                        v.meta = e.meta.clone();
                    }
                    let _ = self.config.store.save_torrent(e.t.meta());
                    let _ = self.config.store.save_have(&ih, &have);
                    let _ = self.events.send(NodeEvent::Complete { infohash: ih });
                }
            }
        }
    }
}

/// 20 random bytes from the OS, as a peer id with the client prefix.
pub fn random_peer_id() -> [u8; 20] {
    let mut id = *b"-HM0001-000000000000";
    let mut random = [0u8; 12];
    getrandom::fill(&mut random).expect("OS randomness");
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    for (i, r) in random.iter().enumerate() {
        id[8 + i] = ALPHABET[*r as usize % ALPHABET.len()];
    }
    id
}

pub fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("OS randomness");
    u64::from_le_bytes(b)
}

/// The node's Ed25519 seed, created on first use at `<store>/node.key`.
pub fn node_key(store: &Store) -> Result<[u8; 32]> {
    let path = store.root().join("node.key");
    if let Ok(bytes) = std::fs::read(&path) {
        // Replacing a damaged key would silently change the node's identity and DTLS fingerprint.
        let seed = <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| anyhow::anyhow!("{} is not a 32-byte key", path.display()))?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        return Ok(seed);
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed)?;
    // The private key: readable by this user alone.
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(&seed)?;
    Ok(seed)
}
