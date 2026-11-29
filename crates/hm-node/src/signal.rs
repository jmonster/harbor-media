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

use std::collections::HashMap;

use bytes::Bytes;
use hm_core::bencode::{self, Encoder};
use hm_core::merkle::Hash;
use hm_net::node::{Node, NodeEvent};
use tokio::sync::broadcast::error::RecvError;

pub const NAME: &str = "hm_signal";
/// Browsers a newcomer is introduced to.
const INTRODUCTIONS: usize = 20;
const MAX_SDP: usize = 16 * 1024;

struct Browser {
    conn: u64,
    peer_id: [u8; 20],
}

pub fn spawn(node: Node) {
    let mut events = node.events.subscribe();
    tokio::spawn(async move {
        let mut swarms: HashMap<Hash, Vec<Browser>> = HashMap::new();
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!(n, "signaling relay lagged");
                    continue;
                }
                Err(RecvError::Closed) => return,
            };
            match event {
                NodeEvent::PeerReady { infohash, conn, label, extensions, peer_id } => {
                    if !label.starts_with("rtc:") || !extensions.iter().any(|e| e == NAME) {
                        continue;
                    }
                    let browsers = swarms.entry(infohash).or_default();
                    let known: Vec<&Browser> = browsers.iter().rev().take(INTRODUCTIONS).collect();
                    if !known.is_empty() {
                        let mut enc = Encoder::new();
                        enc.dict(|d| {
                            d.key(b"peers").list(|l| {
                                for b in &known {
                                    l.dict(|e| {
                                        e.key(b"id").bytes(&b.peer_id);
                                        e.key(b"token").int(b.conn as i64);
                                    });
                                }
                            });
                            d.key(b"t").bytes(b"peers");
                        });
                        node.send_extension(conn, NAME, Bytes::from(enc.finish()));
                    }
                    browsers.push(Browser { conn, peer_id });
                }
                NodeEvent::Extension { infohash, conn, name, payload } if name == NAME => {
                    let Some(browsers) = swarms.get(&infohash) else { continue };
                    let Some(from) = browsers.iter().find(|b| b.conn == conn) else { continue };
                    let Some(forward) = relay(&payload, from, browsers) else { continue };
                    node.send_extension(forward.0, NAME, Bytes::from(forward.1));
                }
                NodeEvent::PeerClosed { infohash, conn } => {
                    if let Some(browsers) = swarms.get_mut(&infohash) {
                        browsers.retain(|b| b.conn != conn);
                    }
                }
                _ => {}
            }
        }
    });
}

/// The target connection and the message to send it, for a valid offer or answer.
fn relay(payload: &[u8], from: &Browser, browsers: &[Browser]) -> Option<(u64, Vec<u8>)> {
    let value = bencode::decode(payload).ok()?;
    let dict = value.as_dict()?;
    let kind = dict.bytes(b"t")?;
    if kind != b"offer" && kind != b"answer" {
        return None;
    }
    let to = u64::try_from(dict.int(b"to")?).ok()?;
    let id = dict.int(b"id")?;
    let sdp = dict.bytes(b"sdp").filter(|s| s.len() <= MAX_SDP)?;
    browsers.iter().find(|b| b.conn == to && b.conn != from.conn)?;
    let mut enc = Encoder::new();
    enc.dict(|d| {
        d.key(b"from").int(from.conn as i64);
        d.key(b"id").int(id);
        d.key(b"peer").bytes(&from.peer_id);
        d.key(b"sdp").bytes(sdp);
        d.key(b"t").bytes(kind);
    });
    Some((to, enc.finish()))
}
