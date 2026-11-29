//! A seeding node's defenses against peers that misbehave on the wire.

use std::time::Duration;

use hm_core::bitfield::Bitfield;
use hm_core::merkle::FileHasher;
use hm_core::metainfo::{self, NewFile};
use hm_core::picker::Fetch;
use hm_core::wire::{HashRange, Handshake, Message, reserved};
use hm_net::node::{self, Node, NodeConfig};
use hm_net::store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("HM_TMP").map_or_else(|| std::env::temp_dir().join("harbor-media"), std::path::PathBuf::from).join("net-test").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A node seeding a 2 MiB file in 16 KiB pieces, listening on loopback TCP.
async fn seeder(name: &str) -> (std::net::SocketAddr, metainfo::Metainfo) {
    let root = scratch(name);
    let bytes: Vec<u8> = (0..2u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
    let mut h = FileHasher::new(16 * 1024);
    h.update(&bytes);
    let (root_hash, len, piece_layer) = h.finish();
    let meta = metainfo::build("clip.mp4", 16 * 1024, vec![NewFile { components: vec![], len, root: Some(root_hash), piece_layer }]).unwrap();
    std::fs::write(root.join("clip.mp4"), &bytes).unwrap();
    let store = Store::open(root.join("store")).unwrap();
    store.import(&meta, &[root.join("clip.mp4")]).unwrap();
    let node = Node::start(NodeConfig { store, peer_id: node::random_peer_id(), upload_slots: 4, extensions: vec![], seed: 1 });
    let n = meta.info.total_pieces() as usize;
    node.add(meta.clone(), Bitfield::full(n), Fetch::Everything).await;
    let addr = hm_net::tcp::listen(node, "127.0.0.1:0".parse().unwrap(), Default::default()).await.unwrap();
    (addr, meta)
}

/// Reads until the node closes the connection; false if it is still open at the deadline.
async fn closed_within(stream: &mut TcpStream, deadline: Duration) -> bool {
    let mut buf = vec![0u8; 1 << 16];
    tokio::time::timeout(deadline, async {
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await
    .is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_requests_hashes_and_never_reads_is_dropped() {
    let (addr, meta) = seeder("unread").await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut out = Handshake { reserved: reserved(), infohash: meta.info.short_infohash(), peer_id: [b'z'; 20] }.encode().to_vec();
    let tree = meta.trees[0].as_ref().unwrap();
    // The whole piece layer per request: 4 KiB of hashes for 52 bytes asked.
    let range = HashRange { root: tree.root(), base: tree.base_level(), index: 0, length: 128, proof_layers: 0 };
    for _ in 0..8000 {
        Message::HashRequest(range).encode(&mut out);
    }
    // Write without reading: the node's replies (32 MB) pile up on its side.
    let (mut read, mut write) = stream.split();
    let _ = tokio::time::timeout(Duration::from_secs(10), write.write_all(&out)).await;
    let mut buf = vec![0u8; 1 << 16];
    let gone = tokio::time::timeout(Duration::from_secs(10), async {
        // Only now read: the node closed after queueing its limit, so the stream ends.
        loop {
            match read.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(gone.is_ok(), "the node closed a connection whose replies it could not deliver");
}

#[tokio::test(flavor = "multi_thread")]
async fn incoming_connections_are_capped_per_address() {
    let (addr, meta) = seeder("per-ip").await;
    let seeder_meta = |_| meta.info.short_infohash();
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(TcpStream::connect(addr).await.unwrap());
    }
    // Every admitted connection is awaiting its handshake; the next one is refused at once.
    let mut extra = TcpStream::connect(addr).await.unwrap();
    assert!(closed_within(&mut extra, Duration::from_secs(2)).await, "the 17th connection from one address was refused");
    // A freed place admits a new connection: it gets the node's handshake back.
    let (_, meta) = (held.pop(), seeder_meta(addr));
    let hello = Handshake { reserved: reserved(), infohash: meta, peer_id: [b'y'; 20] }.encode();
    let answered = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut again = TcpStream::connect(addr).await.unwrap();
            again.write_all(&hello).await.unwrap();
            let mut reply = [0u8; 68];
            if again.read_exact(&mut reply).await.is_ok() {
                return Handshake::decode(&reply).is_some();
            }
        }
    })
    .await;
    assert_eq!(answered, Ok(true));
}
