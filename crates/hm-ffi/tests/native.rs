//! The native API end to end: publish → a server's node holds everything →
//! a viewer plays byte ranges through its loopback endpoint.

use std::sync::{Arc, Mutex};

use axum::routing::get;
use hm_core::bitfield::Bitfield;
use hm_core::metainfo::{Info, Metainfo};
use hm_core::picker::Fetch;
use hm_ffi::{HarborMedia, PublishListener};
use hm_net::node::{self, Node, NodeConfig};
use hm_net::store::Store;

struct Heard(Mutex<Vec<String>>, tokio::sync::Notify);

impl PublishListener for Heard {
    fn published(&self, origin: String) {
        self.0.lock().unwrap().push(origin);
        self.1.notify_one();
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("HM_TMP").map_or_else(|| std::env::temp_dir().join("harbor-media"), std::path::PathBuf::from).join("ffi-test").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn publish_until_published_then_play_ranges_over_loopback() {
    let root = scratch("run");
    let video: Vec<u8> = (0..5_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    let file = root.join("clip.mp4");
    std::fs::write(&file, &video).unwrap();

    let publisher = HarborMedia::new(root.join("publisher").to_string_lossy().into()).unwrap();
    let published = publisher.publish(vec![file.to_string_lossy().into()], "clip.mp4".into()).unwrap();

    // A server's node: pins the post's torrent from its info dictionary, serves node.json and status.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (origin, _server) = rt.block_on(async {
        let store = Store::open(root.join("server")).unwrap();
        let server = Node::start(NodeConfig { store: store.clone(), peer_id: node::random_peer_id(), upload_slots: 8, extensions: vec![], seed: 1 });
        let meta = Metainfo::from_info(Info::parse(&published.info).unwrap());
        store.create(&meta).unwrap();
        let n = meta.info.total_pieces() as usize;
        server.add(meta, Bitfield::new(n), Fetch::Everything).await;
        let tcp = hm_net::tcp::listen(server.clone(), "127.0.0.1:0".parse().unwrap(), Default::default()).await.unwrap();
        let ih = published.infohash.clone();
        let s = server.clone();
        let app = axum::Router::new()
            .route("/media/node.json", get(move || async move { format!("{{\"tcp\":[\"{tcp}\"]}}") }))
            .route(
                &format!("/media/{ih}.json"),
                get(move || {
                    let s = s.clone();
                    async move { format!("{}", s.shared.torrents.read().unwrap().len()) }
                }),
            );
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", http.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(http, app).await.unwrap() });
        (origin, server)
    });

    let heard = Arc::new(Heard(Mutex::new(Vec::new()), tokio::sync::Notify::new()));
    publisher.seed_to(published.infohash.clone(), vec![origin.clone()], heard.clone()).unwrap();
    rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while heard.0.lock().unwrap().is_empty() {
                heard.1.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let held = _server.shared.torrents.read().unwrap().values().map(|v| (v.have.count(), v.have.len())).collect::<Vec<_>>();
            panic!("the server's node did not complete: server holds {held:?}, publisher {:?}", publisher.progress(published.infohash.clone()))
        });
    });
    assert_eq!(*heard.0.lock().unwrap(), vec![origin.clone()]);

    // A viewer plays from the server's node through its loopback endpoint.
    let viewer = HarborMedia::new(root.join("viewer").to_string_lossy().into()).unwrap();
    let ih = viewer.watch(published.info.clone(), vec![origin], published.files[0].clone(), 10_000).unwrap();
    assert_eq!(ih, published.infohash);
    let url = viewer.media_url(ih, published.files[0].clone());
    rt.block_on(async {
        let http = reqwest::Client::new();
        for (start, end) in [(0u64, 999_999u64), (3_500_000, 3_600_000), (4_990_000, 4_999_999)] {
            let r = http.get(&url).header("Range", format!("bytes={start}-{end}")).send().await.unwrap();
            assert_eq!(r.status().as_u16(), 206);
            assert_eq!(r.headers()["content-range"].to_str().unwrap(), format!("bytes {start}-{end}/5000000"));
            let body = r.bytes().await.unwrap();
            assert!(body[..] == video[start as usize..=end as usize], "range {start}-{end}");
        }
        // A web page reaching the port under another name (DNS rebinding) is refused.
        let r = http.get(&url).header("Host", "attacker.example").send().await.unwrap();
        assert_eq!(r.status().as_u16(), 421);
    });
}
