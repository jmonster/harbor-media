//! The node's DHT duties: announce every torrent, find peers for torrents it
//! is still fetching, keep pinned authors' BEP 44 lists alive, and answer
//! browsers' `hm_dht` requests (browsers cannot speak UDP).
//!
//! `hm_dht` messages are bencoded dictionaries:
//! - browser → node `{t: "get", k: <32-byte key>}` → `{t: "item", k, seq, v, sig}` (no `seq` when absent)
//! - browser → node `{t: "info", ih: <32-byte infohash>}` → `{t: "info", ih, info}` (no `info` when unknown)
//!
//! The browser verifies the item's signature and the info dictionary's hash itself.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use hm_core::bencode::{self, Encoder};
use hm_net::dht::Dht;
use hm_net::node::{Node, NodeEvent};
use hm_net::tcp;
use tokio::sync::broadcast::error::RecvError;

pub const NAME: &str = "hm_dht";

/// How often each torrent is announced (BEP 5 tokens last about ten minutes;
/// common clients re-announce every 15 to 30).
const ANNOUNCE_EVERY: Duration = Duration::from_secs(15 * 60);
/// How often a torrent still being fetched looks for more peers.
const LOOKUP_EVERY: Duration = Duration::from_secs(2 * 60);
/// How long a BEP 44 lookup answers browsers' repeats of it.
const ITEM_TTL: Duration = Duration::from_secs(60);
/// DHT lookups made for browsers at once.
const LOOKUPS: usize = 8;
/// `hm_dht` requests one connection may make per minute.
const REQUESTS_PER_MINUTE: u32 = 30;

pub fn spawn(node: Node, dht: Dht, tcp_addr: SocketAddr, db: Option<Arc<tokio_postgres::Client>>) {
    // Announce and discover, each torrent on its own schedule.
    let (n, d) = (node.clone(), dht.clone());
    tokio::spawn(async move {
        let mut dialed: HashSet<(hm_core::merkle::Hash, SocketAddr)> = HashSet::new();
        let mut announced: HashMap<hm_core::merkle::Hash, Instant> = HashMap::new();
        let mut looked: HashMap<hm_core::merkle::Hash, Instant> = HashMap::new();
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            let torrents: Vec<_> = n.shared.torrents.read().unwrap().iter().map(|(ih, v)| (*ih, v.have.all())).collect();
            let live: HashSet<_> = torrents.iter().map(|(ih, _)| *ih).collect();
            announced.retain(|ih, _| live.contains(ih));
            looked.retain(|ih, _| live.contains(ih));
            dialed.retain(|(ih, _)| live.contains(ih));
            for (ih, complete) in torrents {
                if announced.get(&ih).is_none_or(|at| at.elapsed() >= ANNOUNCE_EVERY) {
                    announced.insert(ih, Instant::now());
                    if let Err(err) = d.announce(&ih, tcp_addr.port()).await {
                        tracing::debug!(%err, "DHT announce");
                    }
                }
                if complete || looked.get(&ih).is_some_and(|at| at.elapsed() < LOOKUP_EVERY) {
                    continue;
                }
                looked.insert(ih, Instant::now());
                for peer in d.peers(&ih).await {
                    let addr = SocketAddr::V4(peer);
                    if addr.port() == tcp_addr.port() && (addr.ip() == tcp_addr.ip() || tcp_addr.ip().is_unspecified()) {
                        continue;
                    }
                    if dialed.insert((ih, addr)) {
                        let n = n.clone();
                        tokio::spawn(async move {
                            let _ = tcp::connect(&n, ih, addr).await;
                        });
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
    // Browsers' requests: a few lookups at once, repeats answered from a short-lived cache.
    let mut events = node.events.subscribe();
    let items: Items = Arc::default();
    let lookups = Arc::new(tokio::sync::Semaphore::new(LOOKUPS));
    tokio::spawn(async move {
        let mut allowance: HashMap<u64, (Instant, u32)> = HashMap::new();
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            let (conn, payload) = match event {
                NodeEvent::Extension { conn, name, payload, .. } if name == NAME => (conn, payload),
                NodeEvent::PeerClosed { conn, .. } => {
                    allowance.remove(&conn);
                    continue;
                }
                _ => continue,
            };
            let (window, used) = allowance.entry(conn).or_insert((Instant::now(), 0));
            if window.elapsed() >= Duration::from_secs(60) {
                (*window, *used) = (Instant::now(), 0);
            }
            if *used >= REQUESTS_PER_MINUTE {
                continue;
            }
            *used += 1;
            let (node, dht, items, lookups) = (node.clone(), dht.clone(), items.clone(), lookups.clone());
            tokio::spawn(async move {
                if let Some(reply) = answer(&node, &dht, &items, &lookups, &payload).await {
                    node.send_extension(conn, NAME, Bytes::from(reply));
                }
            });
        }
    });
}

/// Recent BEP 44 lookups: the item (or its absence) and when it was fetched.
type Items = Arc<tokio::sync::Mutex<HashMap<[u8; 32], (Instant, Option<hm_net::dht::Item>)>>>;

async fn lookup(dht: &Dht, items: &Items, lookups: &tokio::sync::Semaphore, key: [u8; 32]) -> Option<hm_net::dht::Item> {
    if let Some((at, item)) = items.lock().await.get(&key) {
        if at.elapsed() < ITEM_TTL {
            return item.clone();
        }
    }
    let _permit = lookups.acquire().await.ok()?;
    let item = dht.get(&key).await;
    let mut cache = items.lock().await;
    cache.retain(|_, (at, _)| at.elapsed() < ITEM_TTL);
    cache.insert(key, (Instant::now(), item.clone()));
    item
}

async fn answer(node: &Node, dht: &Dht, items: &Items, lookups: &tokio::sync::Semaphore, payload: &[u8]) -> Option<Vec<u8>> {
    let value = bencode::decode(payload).ok()?;
    let dict = value.as_dict()?;
    let mut enc = Encoder::new();
    match dict.bytes(b"t")? {
        b"get" => {
            let key: [u8; 32] = dict.bytes(b"k")?.try_into().ok()?;
            let item = lookup(dht, items, lookups, key).await;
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
