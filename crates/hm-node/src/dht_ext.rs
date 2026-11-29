//! The node's DHT duties: announce every torrent, find peers for torrents it
//! is still fetching, keep pinned authors' BEP 44 lists alive, and answer
//! browsers' `hm_dht` requests (browsers cannot speak UDP).
//!
//! `hm_dht` messages are bencoded dictionaries:
//! - browser → node `{t: "get", k: <32-byte key>}` → `{t: "item", k, seq, v, sig}` (no `seq` when absent)
//! - browser → node `{t: "info", ih: <32-byte infohash>}` → `{t: "info", ih, info}` (no `info` when unknown)
//!
//! The browser verifies the item's signature and the info dictionary's hash itself.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use hm_core::bencode::{self, Encoder};
use hm_net::dht::Dht;
use hm_net::node::{Node, NodeEvent};
use hm_net::tcp;
use tokio::sync::broadcast::error::RecvError;

pub const NAME: &str = "hm_dht";

pub fn spawn(node: Node, dht: Dht, tcp_addr: SocketAddr, db: Option<Arc<tokio_postgres::Client>>) {
    // Announce and discover.
    let (n, d) = (node.clone(), dht.clone());
    tokio::spawn(async move {
        let mut dialed: HashSet<(hm_core::merkle::Hash, SocketAddr)> = HashSet::new();
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            let torrents: Vec<_> = n.shared.torrents.read().unwrap().iter().map(|(ih, v)| (*ih, v.have.all())).collect();
            for (ih, complete) in torrents {
                if let Err(err) = d.announce(&ih, tcp_addr.port()).await {
                    tracing::debug!(%err, "DHT announce");
                }
                if complete {
                    continue;
                }
                for peer in d.peers(&ih).await {
                    let addr = SocketAddr::V4(peer);
                    if addr.port() == tcp_addr.port() && (addr.ip() == tcp_addr.ip() || tcp_addr.ip().is_unspecified()) {
                        continue;
                    }
                    if dialed.insert((ih, addr)) {
                        let _ = tcp::connect(&n, ih, addr).await;
                    }
                }
            }
        }
    });
    // Republish pinned authors' lists, so they outlive the author's client.
    if let Some(db) = db {
        let d = dht.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30 * 60));
            loop {
                interval.tick().await;
                let rows = db.query("SELECT DISTINCT author_key FROM media", &[]).await.unwrap_or_default();
                for row in rows {
                    let key: Vec<u8> = row.get(0);
                    let Ok(key) = <[u8; 32]>::try_from(key.as_slice()) else { continue };
                    if let Some(item) = d.get(&key).await {
                        let _ = d.put(&item).await;
                    }
                }
            }
        });
    }
    // Browsers' requests.
    let mut events = node.events.subscribe();
    tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            let NodeEvent::Extension { conn, name, payload, .. } = event else { continue };
            if name != NAME {
                continue;
            }
            let (node, dht) = (node.clone(), dht.clone());
            tokio::spawn(async move {
                if let Some(reply) = answer(&node, &dht, &payload).await {
                    node.send_extension(conn, NAME, Bytes::from(reply));
                }
            });
        }
    });
}

async fn answer(node: &Node, dht: &Dht, payload: &[u8]) -> Option<Vec<u8>> {
    let value = bencode::decode(payload).ok()?;
    let dict = value.as_dict()?;
    let mut enc = Encoder::new();
    match dict.bytes(b"t")? {
        b"get" => {
            let key: [u8; 32] = dict.bytes(b"k")?.try_into().ok()?;
            let item = dht.get(&key).await;
            enc.dict(|d| {
                d.key(b"k").bytes(&key);
                if let Some(item) = &item {
                    d.key(b"seq").int(item.seq);
                    d.key(b"sig").bytes(&item.signature);
                }
                d.key(b"t").bytes(b"item");
                if let Some(item) = &item {
                    d.key(b"v").bytes(&item.value);
                }
            });
        }
        b"info" => {
            let ih: [u8; 32] = dict.bytes(b"ih")?.try_into().ok()?;
            let view = node.view(&ih);
            enc.dict(|d| {
                d.key(b"ih").bytes(&ih);
                if let Some(view) = &view {
                    d.key(b"info").bytes(&view.meta.info.raw);
                }
                d.key(b"t").bytes(b"info");
            });
        }
        _ => return None,
    }
    Some(enc.finish())
}
