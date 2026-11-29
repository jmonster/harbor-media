//! `hm_signal`: browsers holding the same torrent find each other through
//! this node and exchange WebRTC offers and answers through it. A browser
//! that joins over WebRTC Direct is introduced to the browsers already here;
//! it then sends each an offer, which this node relays with the sender's
//! token and peer id, and the answer comes back the same way. No signaling
//! server exists beyond the swarm's own nodes.
//!
//! Messages are bencoded dictionaries:
//! - node → browser `{t: "peers", peers: [{id: <peer id>, token: <int>}]}`
//! - browser → node `{t: "offer" | "answer", to: <token>, id: <int>, sdp: <bytes>}`
//! - node → browser `{t: "offer" | "answer", from: <token>, peer: <peer id>, id, sdp}`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use bytes::Bytes;
use hm_core::bencode::{self, Encoder};
use hm_core::merkle::Hash;
use hm_net::node::{Node, NodeEvent};
use tokio::sync::broadcast::error::RecvError;

pub const NAME: &str = "hm_signal";
/// Browsers a newcomer is introduced to.
const INTRODUCTIONS: usize = 20;
const MAX_SDP: usize = 16 * 1024;
/// Relayed messages a browser may send in a burst, and per second after it.
const BURST: f64 = 40.0;
const PER_SECOND: f64 = 4.0;

/// One torrent's browsers by connection id; ids grow, so the last are the newest.
type Swarm = BTreeMap<u64, [u8; 20]>;

/// A browser's relay allowance.
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn take(&mut self, now: Instant) -> bool {
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * PER_SECOND).min(BURST);
        self.at = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[derive(Default)]
struct Relay {
    swarms: HashMap<Hash, Swarm>,
    buckets: HashMap<u64, Bucket>,
    /// Offers relayed and not yet answered: (offering conn, offered-to conn).
    offers: HashSet<(u64, u64)>,
}

pub fn spawn(node: Node) {
    let mut events = node.events.subscribe();
    tokio::spawn(async move {
        let mut relay = Relay::default();
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!(n, "signaling relay lagged");
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            for (conn, payload) in relay.handle(event) {
                node.send_extension(conn, NAME, Bytes::from(payload));
            }
        }
    });
}

impl Relay {
    /// What to send to whom for one node event.
    fn handle(&mut self, event: NodeEvent) -> Vec<(u64, Vec<u8>)> {
        match event {
            NodeEvent::PeerReady { infohash, conn, label, extensions, peer_id } => {
                if !label.starts_with("rtc:") || !extensions.iter().any(|e| e == NAME) {
                    return Vec::new();
                }
                let browsers = self.swarms.entry(infohash).or_default();
                let mut out = Vec::new();
                if !browsers.is_empty() {
                    let mut enc = Encoder::new();
                    enc.dict(|d| {
                        d.key(b"peers").list(|l| {
                            for (token, id) in browsers.iter().rev().take(INTRODUCTIONS) {
                                l.dict(|e| {
                                    e.key(b"id").bytes(id);
                                    e.key(b"token").int(*token as i64);
                                });
                            }
                        });
                        d.key(b"t").bytes(b"peers");
                    });
                    out.push((conn, enc.finish()));
                }
                browsers.insert(conn, peer_id);
                self.buckets.insert(conn, Bucket { tokens: BURST, at: Instant::now() });
                out
            }
            NodeEvent::Extension { infohash, conn, name, payload } if name == NAME => {
                let Some(browsers) = self.swarms.get(&infohash) else { return Vec::new() };
                let Some(from) = browsers.get(&conn) else { return Vec::new() };
                if !self.buckets.get_mut(&conn).is_some_and(|b| b.take(Instant::now())) {
                    return Vec::new();
                }
                relay(&payload, conn, from, browsers, &mut self.offers).into_iter().collect()
            }
            NodeEvent::PeerClosed { infohash, conn } => {
                if let Some(browsers) = self.swarms.get_mut(&infohash) {
                    if browsers.remove(&conn).is_some() {
                        self.buckets.remove(&conn);
                        self.offers.retain(|(a, b)| *a != conn && *b != conn);
                    }
                    if browsers.is_empty() {
                        self.swarms.remove(&infohash);
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

/// The target connection and the message to send it, for a valid offer, or
/// an answer to an offer the target sent this browser.
fn relay(payload: &[u8], from: u64, from_id: &[u8; 20], browsers: &Swarm, offers: &mut HashSet<(u64, u64)>) -> Option<(u64, Vec<u8>)> {
    let value = bencode::decode(payload).ok()?;
    let dict = value.as_dict()?;
    let kind = dict.bytes(b"t")?;
    let to = u64::try_from(dict.int(b"to")?).ok()?;
    let id = dict.int(b"id")?;
    let sdp = dict.bytes(b"sdp").filter(|s| s.len() <= MAX_SDP)?;
    if to == from || !browsers.contains_key(&to) {
        return None;
    }
    match kind {
        b"offer" => {
            offers.insert((from, to));
        }
        b"answer" => {
            if !offers.remove(&(to, from)) {
                return None;
            }
        }
        _ => return None,
    }
    let mut enc = Encoder::new();
    enc.dict(|d| {
        d.key(b"from").int(from as i64);
        d.key(b"id").int(id);
        d.key(b"peer").bytes(from_id);
        d.key(b"sdp").bytes(sdp);
        d.key(b"t").bytes(kind);
    });
    Some((to, enc.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(conn: u64, id: u8) -> NodeEvent {
        NodeEvent::PeerReady { infohash: [1; 32], conn, label: format!("rtc:{conn}"), extensions: vec![NAME.into()], peer_id: [id; 20] }
    }

    fn msg(conn: u64, kind: &str, to: u64) -> NodeEvent {
        let mut enc = Encoder::new();
        enc.dict(|d| {
            d.key(b"id").int(7);
            d.key(b"sdp").bytes(b"v=0");
            d.key(b"t").bytes(kind.as_bytes());
            d.key(b"to").int(to as i64);
        });
        NodeEvent::Extension { infohash: [1; 32], conn, name: NAME.into(), payload: Bytes::from(enc.finish()) }
    }

    #[test]
    fn answers_go_only_to_browsers_that_offered() {
        let mut r = Relay::default();
        r.handle(ready(1, b'a'));
        assert_eq!(r.handle(ready(2, b'b')).len(), 1, "the newcomer is introduced to the first browser");
        assert!(r.handle(msg(2, "answer", 1)).is_empty(), "no offer from 1 to 2 was relayed");
        assert_eq!(r.handle(msg(1, "offer", 2))[0].0, 2);
        assert_eq!(r.handle(msg(2, "answer", 1))[0].0, 1);
        assert!(r.handle(msg(2, "answer", 1)).is_empty(), "one answer per offer");
    }

    #[test]
    fn a_browser_cannot_flood_others_with_offers() {
        let mut r = Relay::default();
        r.handle(ready(1, b'a'));
        r.handle(ready(2, b'b'));
        let relayed = (0..1000).filter(|_| !r.handle(msg(2, "offer", 1)).is_empty()).count();
        assert_eq!(relayed, BURST as usize);
        r.handle(NodeEvent::PeerClosed { infohash: [1; 32], conn: 1 });
        r.handle(NodeEvent::PeerClosed { infohash: [1; 32], conn: 2 });
        assert!(r.swarms.is_empty() && r.buckets.is_empty() && r.offers.is_empty());
    }
}
