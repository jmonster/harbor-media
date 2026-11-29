//! `hm-sim`: a deterministic churn simulator. Hundreds of viewers and a few
//! servers run the real `hm-core` engine in one process over a modeled
//! network (per-peer upload and download rates, per-pair latency), on a
//! virtual clock. Viewers arrive, stream the video from its start, sometimes
//! seek, and leave; servers leave on schedule. It reports time to first frame,
//! stalls, piece availability as seeds leave, connections created per hour,
//! and how many bytes servers sent versus viewers.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use hm_core::bitfield::Bitfield;
use hm_core::merkle::FileHasher;
use hm_core::metainfo::{self, Metainfo, NewFile};
use hm_core::picker::Fetch;
use hm_core::torrent::{Config, Event, PeerId, Torrent};

/// Simulation parameters; defaults model one popular 2.5 Mbit/s video.
#[derive(Clone, Debug)]
struct Params {
    seed: u64,
    viewers: usize,
    hours: f64,
    video_secs: u64,
    byterate: u64,
    piece_len: u64,
    servers: usize,
    server_upload: u64,
    /// Seconds after start at which each server leaves (missing = stays).
    server_leaves: Vec<u64>,
    viewer_upload: (u64, u64),
    viewer_download: u64,
    mean_watch_secs: f64,
    seek_probability: f64,
    /// Viewers a newcomer is introduced to (hm_signal).
    introductions: usize,
    max_peers: usize,
    server_horizon_ms: u64,
    readahead_secs: u64,
    viewer_upload_slots: usize,
    server_upload_slots: usize,
    /// Seconds of video buffered before playback starts or resumes.
    start_buffer_secs: u64,
    /// Background replication: rarest pieces fetched at once while streaming.
    replicate: usize,
    /// Seconds a media element buffers ahead of its playhead before it stops reading.
    player_buffer_secs: u64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            seed: 1,
            viewers: 500,
            hours: 1.0,
            video_secs: 600,
            byterate: 312_500,
            piece_len: 64 * 1024,
            servers: 2,
            server_upload: 12_500_000,
            server_leaves: vec![1200, 2400],
            viewer_upload: (250_000, 2_500_000),
            viewer_download: 6_250_000,
            mean_watch_secs: 240.0,
            seek_probability: 0.3,
            introductions: 10,
            max_peers: 30,
            server_horizon_ms: 8000,
            readahead_secs: 20,
            viewer_upload_slots: 8,
            server_upload_slots: 64,
            start_buffer_secs: 2,
            replicate: 8,
            player_buffer_secs: 60,
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

#[derive(Debug)]
enum Ev {
    Deliver { to: usize, peer: PeerId, data: Vec<u8> },
    Join(usize),
    Leave(usize),
    Tick,
    Play,
    Sample,
    /// The next message on a peer's uplink finishes (stale when `epoch` moved on).
    Uplink { at: usize, epoch: u64 },
}

/// A peer's uplink, shared equally among its connections with data queued
/// (processor sharing, as competing TCP or SCTP flows behave).
#[derive(Default)]
struct Uplink {
    last: u64,
    epoch: u64,
    /// Per connection: queued messages (bytes left of the head first).
    queues: std::collections::BTreeMap<PeerId, std::collections::VecDeque<(u64, Vec<u8>)>>,
}

/// A connection stops being served past this many queued bytes (as the native node does).
const HIGH_WATER: u64 = 1 << 20;
const LOW_WATER: u64 = 256 << 10;

struct Peer {
    t: Torrent,
    server: bool,
    online: bool,
    upload: u64,
    download_free: u64,
    latency: u64,
    /// The other end of each of this peer's connections.
    links: std::collections::BTreeMap<PeerId, (usize, PeerId)>,
    uplink: Uplink,
    blocked: std::collections::BTreeSet<PeerId>,
    joined: u64,
    leave_at: u64,
    playhead: u64,
    playing: bool,
    first_frame: Option<u64>,
    stalls: u32,
    stalled_ms: u64,
    stall_since: Option<u64>,
    seek_at: Option<u64>,
    sent: u64,
}

struct Sim {
    p: Params,
    rng: Rng,
    meta: Metainfo,
    content: Vec<u8>,
    peers: Vec<Peer>,
    queue: BinaryHeap<Reverse<(u64, u64, usize)>>,
    events: Vec<Option<Ev>>,
    seq: u64,
    now: u64,
    recent: Vec<usize>,
    connections: u64,
    samples: Vec<(u64, usize, f64, usize)>,
}

const SERVER_TAG: u8 = b'S';

impl Sim {
    fn new(p: Params) -> Self {
        let mut rng = Rng(p.seed | 1);
        let len = (p.video_secs * p.byterate) as usize;
        let content: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let mut h = FileHasher::new(p.piece_len);
        h.update(&content);
        let (root, flen, piece_layer) = h.finish();
        let meta = metainfo::build("sim.mp4", p.piece_len, vec![NewFile { components: vec![], len: flen, root: Some(root), piece_layer }]).unwrap();
        let mut sim = Self {
            p,
            rng,
            meta,
            content,
            peers: Vec::new(),
            queue: BinaryHeap::new(),
            events: Vec::new(),
            seq: 0,
            now: 0,
            recent: Vec::new(),
            connections: 0,
            samples: Vec::new(),
        };
        for s in 0..sim.p.servers {
            let peer = sim.new_peer(true, s as u64);
            sim.peers.push(peer);
        }
        sim
    }

    fn new_peer(&mut self, server: bool, index: u64) -> Peer {
        let n = self.meta.info.total_pieces() as usize;
        let mut peer_id = [0u8; 20];
        peer_id[0] = if server { SERVER_TAG } else { b'V' };
        peer_id[1..9].copy_from_slice(&index.to_be_bytes());
        let config = Config {
            peer_id,
            fetch: if server { Fetch::Everything } else { Fetch::Streaming },
            seed: self.rng.next(),
            upload_slots: if server { self.p.server_upload_slots } else { self.p.viewer_upload_slots },
            server_horizon_ms: self.p.server_horizon_ms,
            readahead_secs: self.p.readahead_secs,
            default_byterate: self.p.byterate,
            replicate: self.p.replicate,
            ..Config::default()
        };
        let have = if server { Bitfield::full(n) } else { Bitfield::new(n) };
        Peer {
            t: Torrent::new(self.meta.clone(), have, config),
            server,
            online: server,
            upload: if server { self.p.server_upload } else { self.rng.range(self.p.viewer_upload.0, self.p.viewer_upload.1) },
            download_free: 0,
            latency: if server { 20 } else { self.rng.range(10, 80) },
            links: std::collections::BTreeMap::new(),
            uplink: Uplink::default(),
            blocked: std::collections::BTreeSet::new(),
            joined: 0,
            leave_at: u64::MAX,
            playhead: 0,
            playing: false,
            first_frame: None,
            stalls: 0,
            stalled_ms: 0,
            stall_since: None,
            seek_at: None,
            sent: 0,
        }
    }

    fn at(&mut self, t: u64, ev: Ev) {
        self.seq += 1;
        self.events.push(Some(ev));
        self.queue.push(Reverse((t, self.seq, self.events.len() - 1)));
    }

    fn connect(&mut self, a: usize, b: usize) {
        if self.peers[a].links.len() >= self.p.max_peers || self.peers[b].links.len() >= self.p.max_peers {
            return;
        }
        let now = self.now;
        let (a_server, b_server) = (self.peers[a].server, self.peers[b].server);
        let pa = self.peers[a].t.add_peer_as(now, b_server);
        let pb = self.peers[b].t.add_peer_as(now, a_server);
        self.peers[a].links.insert(pa, (b, pb));
        self.peers[b].links.insert(pb, (a, pa));
        self.connections += 1;
        self.drain(a);
        self.drain(b);
    }

    fn disconnect_all(&mut self, i: usize) {
        self.peers[i].uplink.queues.clear();
        self.peers[i].uplink.epoch += 1;
        self.peers[i].blocked.clear();
        let links: Vec<(PeerId, (usize, PeerId))> = std::mem::take(&mut self.peers[i].links).into_iter().collect();
        for (_, (j, pj)) in links {
            self.peers[j].links.remove(&pj);
            let now = self.now;
            self.peers[j].t.peer_closed(now, pj);
            self.drain(j);
        }
    }

    /// Carries out a peer's queued events: sends over the modeled network, reads from the content.
    fn drain(&mut self, i: usize) {
        let trace = std::env::var("HM_SIM_TRACE").ok().and_then(|v| v.parse::<usize>().ok()) == Some(i);
        while let Some(ev) = self.peers[i].t.poll() {
            if trace {
                match &ev {
                    Event::Send { peer, data } => eprintln!("{:>8} send to {:?} {} bytes first byte {:?}", self.now, self.peers[i].links.get(peer).map(|l| l.0), data.len(), data.get(4)),
                    Event::PieceVerified { piece, .. } => eprintln!("{:>8} verified {piece}", self.now),
                    other => eprintln!("{:>8} {:?}", self.now, std::mem::discriminant(other)),
                }
            }
            match ev {
                Event::Send { peer, data } => {
                    if !self.peers[i].links.contains_key(&peer) {
                        continue;
                    }
                    self.serve_uplink(i);
                    let n = data.len() as u64;
                    self.peers[i].sent += n;
                    self.peers[i].uplink.queues.entry(peer).or_default().push_back((n, data));
                    let queued: u64 = self.peers[i].uplink.queues[&peer].iter().map(|(left, _)| *left).sum();
                    if queued > HIGH_WATER && self.peers[i].blocked.insert(peer) {
                        let now = self.now;
                        self.peers[i].t.set_peer_blocked(now, peer, true);
                    }
                    self.schedule_uplink(i);
                }
                Event::Read { peer, piece, begin, len } => {
                    let (file, offset) = self.meta.info.piece_location(piece).unwrap();
                    let _ = file;
                    let at = (offset + u64::from(begin)) as usize;
                    let data = self.content[at..at + len as usize].to_vec();
                    let now = self.now;
                    self.peers[i].t.block_read(now, peer, piece, begin, &data);
                }
                Event::Close { peer, .. } => {
                    if let Some((j, pj)) = self.peers[i].links.remove(&peer) {
                        self.peers[j].links.remove(&pj);
                        let now = self.now;
                        self.peers[j].t.peer_closed(now, pj);
                        self.drain(j);
                    }
                }
                _ => {}
            }
        }
    }

    /// Advances peer `i`'s uplink to now: every queued connection got an
    /// equal share; finished messages travel on to their receivers.
    fn serve_uplink(&mut self, i: usize) {
        let now = self.now;
        let mut done = Vec::new();
        {
            let peer = &mut self.peers[i];
            let up = &mut peer.uplink;
            let mut elapsed = now.saturating_sub(up.last);
            up.last = now;
            while elapsed > 0 && !up.queues.is_empty() {
                let share = peer.upload / up.queues.len() as u64;
                // Time until the smallest head message finishes at this share.
                let smallest = up.queues.values().map(|q| q[0].0).min().unwrap();
                let need = (smallest * 1000).div_ceil(share.max(1));
                let step = need.min(elapsed);
                let served = share * step / 1000;
                elapsed -= step;
                let mut empty = Vec::new();
                for (link, q) in up.queues.iter_mut() {
                    q[0].0 = q[0].0.saturating_sub(served.max(if step == need { smallest } else { 0 }));
                    if q[0].0 == 0 {
                        let (_, data) = q.pop_front().unwrap();
                        done.push((*link, data, now - elapsed));
                        if q.is_empty() {
                            empty.push(*link);
                        }
                    }
                }
                for link in empty {
                    up.queues.remove(&link);
                }
            }
        }
        for (link, data, at) in done {
            let Some(&(j, pj)) = self.peers[i].links.get(&link) else { continue };
            let n = data.len() as u64;
            let arrive = at + self.peers[i].latency + self.peers[j].latency;
            let land = if self.peers[j].server { arrive } else { self.peers[j].download_free.max(arrive) + n * 1000 / self.p.viewer_download };
            self.peers[j].download_free = land;
            self.at(land, Ev::Deliver { to: j, peer: pj, data });
            let queued: u64 = self.peers[i].uplink.queues.get(&link).map_or(0, |q| q.iter().map(|(l, _)| *l).sum());
            if queued < LOW_WATER && self.peers[i].blocked.remove(&link) {
                let now = self.now;
                self.peers[i].t.set_peer_blocked(now, link, false);
            }
        }
    }

    /// Schedules the uplink's next completion.
    fn schedule_uplink(&mut self, i: usize) {
        let upload = self.peers[i].upload;
        let up = &mut self.peers[i].uplink;
        up.epoch += 1;
        if up.queues.is_empty() {
            return;
        }
        let share = (upload / up.queues.len() as u64).max(1);
        let smallest = up.queues.values().map(|q| q[0].0).min().unwrap();
        let at = self.now + (smallest * 1000).div_ceil(share).max(1);
        let epoch = up.epoch;
        self.at(at, Ev::Uplink { at: i, epoch });
    }

    fn buffered_secs(&self, i: usize) -> f64 {
        let run = self.peers[i].t.verified_run(0, self.peers[i].playhead);
        run as f64 / self.p.byterate as f64
    }

    fn run(&mut self) -> Report {
        let end = (self.p.hours * 3_600_000.0) as u64;
        for v in 0..self.p.viewers {
            let t = (self.rng.unit() * end as f64 * 0.9) as u64;
            let peer = self.new_peer(false, v as u64);
            self.peers.push(peer);
            let i = self.peers.len() - 1;
            self.at(t, Ev::Join(i));
        }
        for (s, leave) in self.p.server_leaves.clone().into_iter().enumerate().take(self.p.servers) {
            self.at(leave * 1000, Ev::Leave(s));
        }
        self.at(1000, Ev::Tick);
        self.at(250, Ev::Play);
        self.at(10_000, Ev::Sample);
        while let Some(Reverse((t, _, e))) = self.queue.pop() {
            if t > end {
                break;
            }
            self.now = t;
            let ev = self.events[e].take().unwrap();
            match ev {
                Ev::Deliver { to, peer, data } => {
                    if std::env::var("HM_SIM_TRACE").ok().and_then(|v| v.parse::<usize>().ok()) == Some(to) {
                        eprintln!("{:>8} recv from {:?} {} bytes id {:?}", self.now, self.peers[to].links.get(&peer).map(|l| l.0), data.len(), data.get(4));
                    }
                    if self.peers[to].online && self.peers[to].links.contains_key(&peer) {
                        let now = self.now;
                        self.peers[to].t.peer_data(now, peer, &data);
                        self.drain(to);
                    }
                }
                Ev::Uplink { at, epoch } => {
                    if self.peers[at].uplink.epoch == epoch && self.peers[at].online {
                        self.serve_uplink(at);
                        self.schedule_uplink(at);
                        self.drain(at);
                    }
                }
                Ev::Join(i) => {
                    let now = self.now;
                    let p = &mut self.peers[i];
                    p.online = true;
                    p.joined = now;
                    let watch = (self.rng.exp(self.p.mean_watch_secs) * 1000.0) as u64;
                    self.peers[i].leave_at = now + watch.max(5_000);
                    if self.rng.unit() < self.p.seek_probability {
                        self.peers[i].seek_at = Some(now + (self.rng.unit() * watch as f64 * 0.5) as u64);
                    }
                    self.peers[i].t.open_stream(now, 1, 0, 0);
                    self.peers[i].t.set_playhead(now, 0, 0);
                    self.drain(i);
                    for s in 0..self.p.servers {
                        if self.peers[s].online {
                            self.connect(i, s);
                        }
                    }
                    let intro: Vec<usize> = self.recent.iter().rev().filter(|&&j| self.peers[j].online).take(self.p.introductions).copied().collect();
                    for j in intro {
                        self.connect(i, j);
                    }
                    self.recent.push(i);
                    let leave = self.peers[i].leave_at;
                    self.at(leave, Ev::Leave(i));
                }
                Ev::Leave(i) => {
                    if self.peers[i].online {
                        self.peers[i].online = false;
                        if let Some(since) = self.peers[i].stall_since.take() {
                            self.peers[i].stalled_ms += self.now - since;
                        }
                        self.disconnect_all(i);
                    }
                }
                Ev::Tick => {
                    let now = self.now;
                    for i in 0..self.peers.len() {
                        if self.peers[i].online {
                            self.peers[i].t.tick(now);
                            self.drain(i);
                        }
                    }
                    self.at(now + 1000, Ev::Tick);
                }
                Ev::Play => {
                    let now = self.now;
                    let len = self.meta.info.files[0].len;
                    for i in self.p.servers..self.peers.len() {
                        if !self.peers[i].online {
                            continue;
                        }
                        if self.peers[i].seek_at.is_some_and(|t| t <= now) {
                            self.peers[i].seek_at = None;
                            let target = (self.rng.unit() * len as f64 * 0.8) as u64;
                            self.peers[i].playhead = target;
                            self.peers[i].playing = false;
                            self.peers[i].t.close_stream(now, 1);
                            self.peers[i].t.open_stream(now, 1, 0, target);
                        }
                        let buffered = self.buffered_secs(i);
                        let p = &mut self.peers[i];
                        if p.playing {
                            let step = self.p.byterate / 4;
                            if p.t.verified_run(0, p.playhead) >= step || p.playhead + step >= len {
                                p.playhead = (p.playhead + step).min(len);
                            } else {
                                p.playing = false;
                                p.stalls += 1;
                                p.stall_since = Some(now);
                                if std::env::var("HM_SIM_STALLS").is_ok() {
                                    let missing = (p.playhead + p.t.verified_run(0, p.playhead)) / self.p.piece_len;
                                    let servers = p.links.values().filter(|(j, _)| *j < self.p.servers).count();
                                    eprintln!("stall viewer {i} at {}s after join, piece {missing}, links {} (servers {servers}) pending {:?}", (now - p.joined) / 1000, p.links.len(), p.t.pending_detail(missing as u32, now));
                                }
                            }
                        } else if buffered >= self.p.start_buffer_secs as f64 || p.playhead + p.t.verified_run(0, p.playhead) >= len {
                            p.playing = true;
                            if p.first_frame.is_none() {
                                p.first_frame = Some(now - p.joined);
                            }
                            if let Some(since) = p.stall_since.take() {
                                p.stalled_ms += now - since;
                            }
                        }
                        let (playhead, playing) = (p.playhead, p.playing);
                        if playing {
                            // A media element reads ahead of the playhead, up to its buffer.
                            let ahead = p.t.verified_run(0, playhead).min(self.p.player_buffer_secs * self.p.byterate);
                            p.t.advance_stream(now, 1, playhead + ahead);
                        }
                        p.t.set_playhead(now, 0, playhead);
                        self.drain(i);
                    }
                    self.at(now + 250, Ev::Play);
                }
                Ev::Sample => {
                    let n = self.meta.info.total_pieces() as usize;
                    let online: Vec<usize> = (0..self.peers.len()).filter(|&i| self.peers[i].online).collect();
                    let mut copies = vec![0u32; n];
                    for &i in &online {
                        for p in self.peers[i].t.have().ones() {
                            copies[p] += 1;
                        }
                    }
                    let available = copies.iter().filter(|&&c| c > 0).count() as f64 / n as f64;
                    let seeds = online.iter().filter(|&&i| self.peers[i].server).count();
                    self.samples.push((self.now, online.len(), available, seeds));
                    let now = self.now;
                    self.at(now + 60_000, Ev::Sample);
                }
            }
        }
        self.report()
    }

    fn report(&self) -> Report {
        let viewers: Vec<&Peer> = self.peers[self.p.servers..].iter().filter(|p| p.joined > 0 || p.first_frame.is_some()).collect();
        let mut ttff: Vec<u64> = viewers.iter().filter_map(|p| p.first_frame).collect();
        ttff.sort_unstable();
        let pct = |v: &[u64], q: f64| v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0);
        let watched: u64 = viewers.iter().map(|p| p.leave_at.min((self.p.hours * 3_600_000.0) as u64) - p.joined).sum();
        let stalled: u64 = viewers.iter().map(|p| p.stalled_ms).sum();
        let server_bytes: u64 = self.peers[..self.p.servers].iter().map(|p| p.sent).sum();
        let viewer_bytes: u64 = self.peers[self.p.servers..].iter().map(|p| p.sent).sum();
        Report {
            viewers: viewers.len(),
            never_started: viewers.iter().filter(|p| p.first_frame.is_none()).count(),
            ttff_p50: pct(&ttff, 0.5),
            ttff_p95: pct(&ttff, 0.95),
            stalls_per_viewer: viewers.iter().map(|p| p.stalls as f64).sum::<f64>() / viewers.len().max(1) as f64,
            stall_ratio: stalled as f64 / watched.max(1) as f64,
            connections_per_hour: self.connections as f64 / self.p.hours,
            server_share: server_bytes as f64 / (server_bytes + viewer_bytes).max(1) as f64,
            server_gb: server_bytes as f64 / 1e9,
            samples: self.samples.clone(),
        }
    }
}

#[derive(Debug)]
struct Report {
    viewers: usize,
    never_started: usize,
    ttff_p50: u64,
    ttff_p95: u64,
    stalls_per_viewer: f64,
    stall_ratio: f64,
    connections_per_hour: f64,
    server_share: f64,
    server_gb: f64,
    samples: Vec<(u64, usize, f64, usize)>,
}

impl Report {
    fn print(&self, label: &str) {
        println!("== {label}");
        println!("viewers {}  never started {}", self.viewers, self.never_started);
        println!("time to first frame: p50 {} ms, p95 {} ms", self.ttff_p50, self.ttff_p95);
        println!("stalls per viewer {:.2}, time stalled {:.2}% of watch time", self.stalls_per_viewer, self.stall_ratio * 100.0);
        println!("connections created per hour {:.0}", self.connections_per_hour);
        println!("servers sent {:.2} GB = {:.1}% of all bytes", self.server_gb, self.server_share * 100.0);
        let after_seeds = self.samples.iter().filter(|s| s.3 == 0).map(|s| s.2).fold(1.0f64, f64::min);
        println!(
            "RESULT viewers={} never_started={} ttff_p50_ms={} ttff_p95_ms={} stall_ratio={:.4} server_share={:.4} connections_per_hour={:.0} min_availability_without_seeds={:.4}",
            self.viewers, self.never_started, self.ttff_p50, self.ttff_p95, self.stall_ratio, self.server_share, self.connections_per_hour, after_seeds
        );
        println!("minute  online  seeds  pieces available");
        for (t, online, available, seeds) in &self.samples {
            if (t / 60_000) % 5 == 0 {
                println!("{:>6}  {:>6}  {:>5}  {:>6.1}%", t / 60_000, online, seeds, available * 100.0);
            }
        }
    }
}

fn main() {
    let mut p = Params::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().expect("value").parse::<f64>().expect("number");
        match arg.as_str() {
            "--seed" => p.seed = value() as u64,
            "--viewers" => p.viewers = value() as usize,
            "--hours" => p.hours = value(),
            "--horizon-ms" => p.server_horizon_ms = value() as u64,
            "--readahead" => p.readahead_secs = value() as u64,
            "--introductions" => p.introductions = value() as usize,
            "--video-secs" => p.video_secs = value() as u64,
            "--replicate" => p.replicate = value() as usize,
            other => panic!("unknown argument {other}"),
        }
    }
    let label = format!("{p:?}");
    let report = Sim::new(p).run();
    report.print(&label);
}
