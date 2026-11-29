//! Torrents talking to each other and to a web seed in memory.

use hm_core::bitfield::Bitfield;
use hm_core::merkle::FileHasher;
use hm_core::metainfo::{self, Metainfo, NewFile};
use hm_core::picker::Fetch;
use hm_core::torrent::{Config, Event, PeerId, Source, Torrent};

fn content(len: usize, salt: u8) -> Vec<u8> {
    let mut x: u32 = 0x1234_5678 ^ u32::from(salt);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn torrent_of(files: &[(&str, &[u8])], piece_len: u64) -> Metainfo {
    let new = files
        .iter()
        .map(|(name, bytes)| {
            let mut h = FileHasher::new(piece_len);
            h.update(bytes);
            let (root, len, piece_layer) = h.finish();
            NewFile { components: vec![name.to_string()], len, root: Some(root), piece_layer }
        })
        .collect();
    metainfo::build("set", piece_len, new).unwrap()
}

/// A node: a torrent plus the bytes it holds, per file.
struct Node {
    t: Torrent,
    files: Vec<Vec<u8>>,
    sources: Vec<Source>,
}

impl Node {
    fn new(meta: Metainfo, files: Option<Vec<Vec<u8>>>, fetch: Fetch, seed: u64) -> Self {
        let n = meta.info.total_pieces() as usize;
        let have = if files.is_some() { Bitfield::full(n) } else { Bitfield::new(n) };
        let files = files.unwrap_or_else(|| meta.info.files.iter().map(|f| vec![0; f.len as usize]).collect());
        let mut peer_id = [b'x'; 20];
        peer_id[0] = seed as u8;
        let config = Config { peer_id, fetch, seed, ..Config::default() };
        Self { t: Torrent::new(meta, have, config), files, sources: Vec::new() }
    }
}

/// Moves events between two nodes until both are quiet. Web seed requests
/// are answered from `web` when given.
fn pump(nodes: &mut [&mut Node], links: &[(usize, PeerId, usize, PeerId)], web: Option<&[Vec<u8>]>, now: u64) -> bool {
    let mut moved = false;
    loop {
        let mut progress = false;
        for i in 0..nodes.len() {
            while let Some(ev) = nodes[i].t.poll() {
                progress = true;
                match ev {
                    Event::Send { peer, data } => {
                        for &(a, pa, b, pb) in links {
                            if a == i && pa == peer {
                                nodes[b].t.peer_data(now, pb, &data);
                            } else if b == i && pb == peer {
                                nodes[a].t.peer_data(now, pa, &data);
                            }
                        }
                    }
                    Event::Read { peer, piece, begin, len } => {
                        let info = &nodes[i].t.meta().info;
                        let (file, offset) = info.piece_location(piece).unwrap();
                        let at = (offset + u64::from(begin)) as usize;
                        let data = nodes[i].files[file][at..at + len as usize].to_vec();
                        nodes[i].t.block_read(now, peer, piece, begin, &data);
                    }
                    Event::PieceVerified { file, offset, data, source, .. } => {
                        nodes[i].files[file][offset as usize..offset as usize + data.len()].copy_from_slice(&data);
                        nodes[i].sources.push(source);
                    }
                    Event::HttpGet { id, file, start, end, .. } => {
                        let bytes = web.expect("no web seed")[file][start as usize..end as usize].to_vec();
                        for chunk in bytes.chunks(10_000) {
                            nodes[i].t.web_seed_data(now, id, chunk);
                        }
                        nodes[i].t.web_seed_done(now, id, true);
                    }
                    Event::HashFailed { piece, .. } => panic!("piece {piece} failed"),
                    Event::Close { peer, reason } => {
                        assert_eq!(reason, "both seeds");
                        for &(a, pa, b, pb) in links {
                            if a == i && pa == peer {
                                nodes[b].t.peer_closed(now, pb);
                            } else if b == i && pb == peer {
                                nodes[a].t.peer_closed(now, pa);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !progress {
            return moved;
        }
        moved = true;
    }
}

#[test]
fn a_leecher_downloads_everything_from_a_seeder_byte_for_byte() {
    let a = content(1_000_000, 1);
    let b = content(70_000, 2);
    let meta = torrent_of(&[("a.mp4", &a), ("b.bin", &b)], 64 * 1024);
    let files: Vec<Vec<u8>> = meta.info.files.iter().map(|f| if f.path_string().ends_with("a.mp4") { a.clone() } else { b.clone() }).collect();
    let mut seeder = Node::new(meta.clone(), Some(files.clone()), Fetch::Everything, 1);
    let mut leecher = Node::new(meta, None, Fetch::Everything, 2);
    let ps = seeder.t.add_peer(0);
    let pl = leecher.t.add_peer(0);
    let links = [(0, ps, 1, pl)];
    let mut now = 0;
    while !leecher.t.complete() && now < 100_000 {
        pump(&mut [&mut seeder, &mut leecher], &links, None, now);
        now += 1000;
        seeder.t.tick(now);
        leecher.t.tick(now);
    }
    assert!(leecher.t.complete());
    assert_eq!(leecher.files, files);
}

#[test]
fn a_leecher_with_only_the_info_dictionary_fetches_piece_layers_by_proof() {
    let a = content(3_000_000, 3);
    let meta = torrent_of(&[("v.mp4", &a)], 64 * 1024);
    let info_only = Metainfo::from_info(meta.info.clone());
    assert!(!info_only.trees[0].as_ref().unwrap().complete());
    let mut seeder = Node::new(meta, Some(vec![a.clone()]), Fetch::Everything, 1);
    let mut leecher = Node::new(info_only, None, Fetch::Everything, 2);
    let ps = seeder.t.add_peer(0);
    let pl = leecher.t.add_peer(0);
    let links = [(0, ps, 1, pl)];
    let mut now = 0;
    while !leecher.t.complete() && now < 100_000 {
        pump(&mut [&mut seeder, &mut leecher], &links, None, now);
        now += 1000;
        seeder.t.tick(now);
        leecher.t.tick(now);
    }
    assert!(leecher.t.complete());
    assert_eq!(leecher.files[0], a);
    assert!(leecher.t.meta().trees[0].as_ref().unwrap().complete());
}

#[test]
fn streaming_from_a_web_seed_fetches_the_window_first_and_only_what_is_asked() {
    let a = content(4_000_000, 4);
    let meta = torrent_of(&[("v.mp4", &a)], 64 * 1024);
    let mut viewer = Node::new(meta, None, Fetch::Streaming, 5);
    viewer.t.set_byterate(0, 100_000);
    viewer.t.add_web_seed(0);
    viewer.t.open_stream(0, 1, 0, 2_000_000);
    pump(&mut [&mut viewer], &[], Some(&[a.clone()]), 0);
    assert!(viewer.t.have_range(0, 2_000_000, 2_100_000));
    assert!(viewer.t.have_range(0, 0, 64 * 1024), "head");
    assert!(viewer.t.have_range(0, 4_000_000 - 1000, 4_000_000), "tail");
    assert!(!viewer.t.complete(), "streaming fetches what playback needs");
    assert!(viewer.sources.iter().all(|s| *s == Source::WebSeed(0)));
    assert_eq!(&viewer.files[0][2_000_000..2_100_000], &a[2_000_000..2_100_000]);
}

#[test]
fn a_corrupt_web_seed_is_caught_by_the_merkle_roots() {
    let a = content(300_000, 6);
    let meta = torrent_of(&[("v.mp4", &a)], 64 * 1024);
    let mut bad = a.clone();
    bad[70_000] ^= 0xff;
    let mut viewer = Node::new(meta, None, Fetch::Everything, 5);
    viewer.t.add_web_seed(0);
    let mut failed = None;
    while let Some(ev) = viewer.t.poll() {
        match ev {
            Event::HttpGet { id, start, end, .. } => {
                viewer.t.web_seed_data(0, id, &bad[start as usize..end as usize]);
                viewer.t.web_seed_done(0, id, true);
            }
            Event::HashFailed { piece, .. } => failed = Some(piece),
            _ => {}
        }
    }
    assert_eq!(failed, Some(1));
    assert!(!viewer.t.have_piece(1));
    assert!(viewer.t.have_piece(0));
}

#[test]
fn losing_the_web_seed_and_a_peer_mid_stream_leaves_the_other_peer_serving() {
    let a = content(4_000_000, 7);
    let meta = torrent_of(&[("v.mp4", &a)], 64 * 1024);
    let mut seed_a = Node::new(meta.clone(), Some(vec![a.clone()]), Fetch::Everything, 11);
    let mut seed_b = Node::new(meta.clone(), Some(vec![a.clone()]), Fetch::Everything, 12);
    let mut viewer = Node::new(meta, None, Fetch::Streaming, 13);
    viewer.t.add_web_seed(0);
    let va = viewer.t.add_peer(0);
    let vb = viewer.t.add_peer(0);
    let a_v = seed_a.t.add_peer(0);
    let b_v = seed_b.t.add_peer(0);
    viewer.t.open_stream(0, 1, 0, 0);
    // The web seed answers nothing yet: drop its requests as failures, as a dead server does.
    let mut now = 0;
    let links = [(0, va, 1, a_v), (0, vb, 2, b_v)];
    for _ in 0..3 {
        let mut gets = Vec::new();
        while let Some(ev) = viewer.t.poll() {
            match ev {
                Event::HttpGet { id, .. } => gets.push(id),
                Event::Send { peer, data } => {
                    if peer == va { seed_a.t.peer_data(now, a_v, &data) } else { seed_b.t.peer_data(now, b_v, &data) }
                }
                _ => {}
            }
        }
        for id in gets {
            viewer.t.web_seed_done(now, id, false);
        }
        pump(&mut [&mut viewer, &mut seed_a, &mut seed_b], &links, None, now);
        now += 100;
    }
    viewer.t.peer_closed(now, va);
    for _ in 0..50 {
        now += 500;
        viewer.t.tick(now);
        viewer.t.advance_stream(now, 1, 3_000_000);
        while let Some(ev) = viewer.t.poll() {
            match ev {
                Event::HttpGet { id, .. } => viewer.t.web_seed_done(now, id, false),
                Event::Send { peer, data } if peer == vb => seed_b.t.peer_data(now, b_v, &data),
                Event::PieceVerified { .. } | Event::Send { .. } => {}
                _ => {}
            }
        }
        pump(&mut [&mut viewer, &mut seed_b], &[(0, vb, 1, b_v)], None, now);
    }
    assert!(viewer.t.have_range(0, 3_000_000, 3_100_000));
}

#[test]
fn a_peer_that_never_answers_hash_requests_does_not_stall_verification() {
    use hm_core::wire::{Handshake, Message};
    let a = content(3_000_000, 8);
    let meta = torrent_of(&[("v.mp4", &a)], 64 * 1024);
    let mut leecher = Node::new(Metainfo::from_info(meta.info.clone()), None, Fetch::Everything, 2);
    // A peer claiming every piece that ignores everything it is sent, hash requests included.
    let silent = leecher.t.add_peer(0);
    let mut reserved = [0u8; 8];
    reserved[7] |= 0x10;
    let mut hello = Handshake { reserved, infohash: meta.info.short_infohash(), peer_id: [b's'; 20] }.encode().to_vec();
    Message::Bitfield(&Bitfield::full(meta.info.total_pieces() as usize).to_wire()).encode(&mut hello);
    leecher.t.peer_data(0, silent, &hello);
    while leecher.t.poll().is_some() {}
    let mut seeder = Node::new(meta, Some(vec![a.clone()]), Fetch::Everything, 1);
    let ps = seeder.t.add_peer(0);
    let pl = leecher.t.add_peer(0);
    let links = [(0, ps, 1, pl)];
    let mut now = 0;
    while !leecher.t.complete() && now < 60_000 {
        pump(&mut [&mut seeder, &mut leecher], &links, None, now);
        now += 1000;
        seeder.t.tick(now);
        leecher.t.tick(now);
    }
    assert!(leecher.t.complete(), "the hashes came from the seeder once the silent peer's request timed out");
    assert!(now > 15_000, "the first hash request went to the silent peer (it had the shortest queue) and waited out its timeout");
    assert_eq!(leecher.files[0], a);
}

#[test]
fn a_viewer_that_gains_the_files_seeds_every_piece() {
    let a = content(1_000_000, 9);
    let meta = torrent_of(&[("v.mp4", &a)], 64 * 1024);
    // Opened to watch, nothing fetched; then the publisher's own files back every piece.
    let mut publisher = Node::new(meta.clone(), None, Fetch::Streaming, 1);
    publisher.files = vec![a.clone()];
    let mut leecher = Node::new(meta, None, Fetch::Everything, 2);
    let pp = publisher.t.add_peer(0);
    let pl = leecher.t.add_peer(0);
    let links = [(0, pp, 1, pl)];
    pump(&mut [&mut publisher, &mut leecher], &links, None, 0);
    publisher.t.have_everything(0);
    assert!(publisher.t.complete());
    let mut now = 0;
    while !leecher.t.complete() && now < 60_000 {
        pump(&mut [&mut publisher, &mut leecher], &links, None, now);
        now += 1000;
        publisher.t.tick(now);
        leecher.t.tick(now);
    }
    assert!(leecher.t.complete(), "the haves reached the peer and it fetched everything");
    assert_eq!(leecher.files[0], a);
}
