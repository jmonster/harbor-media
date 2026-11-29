//! The mainline DHT (BEP 5) and BEP 44 mutable items, through `mainline`.
//!
//! Torrents are announced under the first 20 bytes of their v2 infohash
//! (BEP 52). BEP 44 items are signed by their owner elsewhere (the author's
//! Polycentric key) and carried here as signed bytes, so any node can
//! republish an author's item without holding the key.

use std::net::{SocketAddr, SocketAddrV4};

use anyhow::Result;
use futures_util::StreamExt;
use mainline::{Dht as Mainline, Id, MutableItem, async_dht::AsyncDht};

/// The salt of every Harbor media list item.
pub const SALT: &[u8] = b"harbor-media";
/// Infohashes an author's item holds, newest first (25 × 32 bytes fits BEP 44's 1000-byte limit).
pub const NEWEST: usize = 25;

/// A signed BEP 44 mutable item whose value is a byte string: an author's
/// newest infohashes, 32 bytes each, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub key: [u8; 32],
    pub seq: i64,
    /// The value's bytes (bencoded as a string on the wire and in the signature).
    pub value: Vec<u8>,
    pub signature: [u8; 64],
}

impl Item {
    /// The bytes the author signs.
    pub fn signable(seq: i64, value: &[u8]) -> Vec<u8> {
        let mut v = hm_core::bencode::Encoder::new();
        v.bytes(value);
        hm_core::sign::bep44_message(SALT, seq, &v.finish())
    }

    pub fn verifies(&self) -> bool {
        hm_core::sign::verify(&self.key, &Self::signable(self.seq, &self.value), &self.signature)
    }
}

#[derive(Clone)]
pub struct Dht {
    inner: AsyncDht,
}

impl Dht {
    /// Joins the DHT on `bind` (port 0 picks one). `bootstrap`: `None` uses
    /// the public bootstrap nodes, `Some(&[])` starts a private network.
    pub fn start(bind: std::net::SocketAddrV4, bootstrap: Option<&[String]>, server: bool) -> Result<Self> {
        let mut builder = Mainline::builder();
        builder.bind_address(*bind.ip());
        match bootstrap {
            None => {}
            Some([]) => {
                builder.no_bootstrap();
            }
            Some(nodes) => {
                builder.bootstrap(nodes);
            }
        }
        if bind.port() != 0 {
            builder.port(bind.port());
        }
        if server {
            builder.server_mode();
        }
        Ok(Self { inner: builder.build()?.as_async() })
    }

    pub async fn local_addr(&self) -> SocketAddr {
        SocketAddr::V4(self.inner.info().await.local_addr())
    }

    pub async fn bootstrapped(&self) -> bool {
        self.inner.bootstrapped().await
    }

    fn id(infohash: &[u8; 32]) -> Id {
        Id::from_bytes(&infohash[..20]).expect("20 bytes")
    }

    /// Announces that we serve `infohash` on `port` (TCP and uTP).
    pub async fn announce(&self, infohash: &[u8; 32], port: u16) -> Result<()> {
        self.inner.announce_peer(Self::id(infohash), Some(port)).await?;
        Ok(())
    }

    /// Peers the DHT knows for `infohash`.
    pub async fn peers(&self, infohash: &[u8; 32]) -> Vec<SocketAddrV4> {
        let mut out = Vec::new();
        let mut stream = self.inner.get_peers(Self::id(infohash));
        while let Some(batch) = stream.next().await {
            for p in batch {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// The most recent item for `key` under [`SALT`].
    pub async fn get(&self, key: &[u8; 32]) -> Option<Item> {
        let item = self.inner.get_mutable_most_recent(key, Some(SALT)).await?;
        Some(Item { key: *item.key(), seq: item.seq(), value: item.value().to_vec(), signature: *item.signature() })
    }

    /// Stores a signed item (the author's, or one republished as fetched).
    pub async fn put(&self, item: &Item) -> Result<()> {
        if !item.verifies() {
            anyhow::bail!("item signature does not verify");
        }
        let mutable = MutableItem::new_signed_unchecked(item.key, item.signature, &item.value, item.seq, Some(SALT));
        self.inner.put_mutable(mutable, None).await?;
        Ok(())
    }
}

/// The infohashes in an item's value.
pub fn infohashes(value: &[u8]) -> Vec<[u8; 32]> {
    value.chunks_exact(32).map(|c| c.try_into().unwrap()).collect()
}

/// The value listing `newest` first, then the earlier ones, at most [`NEWEST`].
pub fn with_newest(previous: &[[u8; 32]], newest: [u8; 32]) -> Vec<u8> {
    std::iter::once(newest).chain(previous.iter().copied().filter(|h| *h != newest)).take(NEWEST).flatten().collect()
}
