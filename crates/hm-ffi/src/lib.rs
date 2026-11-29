//! Harbor media for native apps, exported through uniffi: a native node that
//! publishes media (hashing files into a v2 torrent and seeding them to the
//! author's servers until each holds every piece) and plays posts through a
//! loopback HTTP Range endpoint the platform player reads.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use hm_core::bitfield::Bitfield;
use hm_core::merkle::FileHasher;
use hm_core::metainfo::{self, Info, Metainfo, NewFile};
use hm_core::picker::Fetch;
use hm_net::node::{self, Node, NodeConfig, NodeEvent, StreamOp};
use hm_net::store::Store;
use hm_net::{loopback, tcp};

uniffi::setup_scaffolding!();

#[derive(Debug, uniffi::Error)]
pub enum MediaError {
    Failed { message: String },
}

impl std::error::Error for MediaError {}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Failed { message } = self;
        f.write_str(message)
    }
}

impl From<anyhow::Error> for MediaError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed { message: format!("{e:#}") }
    }
}

type Result<T> = std::result::Result<T, MediaError>;

/// A published torrent: the info dictionary goes in the post's `Media`.
#[derive(uniffi::Record)]
pub struct Published {
    pub infohash: String,
    pub info: Vec<u8>,
    pub files: Vec<String>,
}

/// Told once per server whose node holds every piece.
#[uniffi::export(with_foreign)]
pub trait PublishListener: Send + Sync {
    fn published(&self, origin: String);
}

#[derive(uniffi::Object)]
pub struct HarborMedia {
    runtime: tokio::runtime::Runtime,
    node: Node,
    store: Store,
    loopback_port: u16,
    http: reqwest::Client,
}

#[uniffi::export]
impl HarborMedia {
    /// Starts the node over a store directory (the app's cache or data directory).
    #[uniffi::constructor]
    pub fn new(store_dir: String) -> Result<Arc<Self>> {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().map_err(anyhow::Error::from)?;
        let store = Store::open(PathBuf::from(store_dir))?;
        let (node, port) = runtime.block_on(async {
            let node = Node::start(NodeConfig {
                store: store.clone(),
                peer_id: node::random_peer_id(),
                upload_slots: 8,
                extensions: vec!["hm_signal".into(), "hm_dht".into()],
                seed: node::random_u64(),
            });
            node.load_store(Fetch::Streaming).await?;
            let addr = loopback::serve(node.clone(), 0).await?;
            anyhow::Ok((node, addr.port()))
        })?;
        Ok(Arc::new(Self { runtime, node, store, loopback_port: port, http: reqwest::Client::new() }))
    }

    /// The loopback URL a player reads for a file of a watched torrent.
    pub fn media_url(&self, infohash: String, path: String) -> String {
        format!("http://127.0.0.1:{}/media/{infohash}/{path}", self.loopback_port)
    }

    /// Hashes local files into a torrent and holds them, complete, for seeding.
    pub fn publish(&self, paths: Vec<String>, name: String) -> Result<Published> {
        let files: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        let total: u64 = files.iter().map(|f| f.metadata().map(|m| m.len())).sum::<std::io::Result<u64>>().map_err(anyhow::Error::from)?;
        let piece_len = metainfo::choose_piece_len(total);
        let single = files.len() == 1;
        let mut new = Vec::new();
        let mut buf = vec![0u8; 1 << 20];
        for path in &files {
            let mut f = File::open(path).map_err(anyhow::Error::from)?;
            let mut hasher = FileHasher::new(piece_len);
            loop {
                let n = f.read(&mut buf).map_err(anyhow::Error::from)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            let (root, len, piece_layer) = hasher.finish();
            let leaf = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_owned();
            new.push(NewFile { components: if single { vec![] } else { vec![leaf] }, len, root: (len > 0).then_some(root), piece_layer });
        }
        let meta = metainfo::build(&name, piece_len, new).map_err(|e| anyhow::anyhow!("{e}"))?;
        let sources: Vec<PathBuf> = if single { files.clone() } else { meta.info.files.iter().map(|f| files.iter().find(|p| p.file_name().and_then(|n| n.to_str()) == f.path.last().map(String::as_str)).cloned().unwrap()).collect() };
        self.store.import(&meta, &sources)?;
        let n = meta.info.total_pieces() as usize;
        let published = Published {
            infohash: metainfo::hex(&meta.info.infohash),
            info: meta.info.raw.clone(),
            files: meta.info.files.iter().map(|f| f.path_string()).collect(),
        };
        self.runtime.block_on(self.node.add(meta, Bitfield::full(n), Fetch::Everything));
        Ok(published)
    }

    /// Seeds a published torrent to each server's node (by media origin)
    /// until it holds every piece; the listener hears each origin once.
    pub fn seed_to(&self, infohash: String, origins: Vec<String>, listener: Arc<dyn PublishListener>) -> Result<()> {
        let ih: [u8; 32] = metainfo::parse_hex(&infohash).ok_or_else(|| anyhow::anyhow!("bad infohash"))?;
        let (node, http) = (self.node.clone(), self.http.clone());
        self.runtime.spawn(async move {
            let mut events = node.events.subscribe();
            let mut by_label = std::collections::HashMap::new();
            for origin in &origins {
                match join(&node, &http, ih, origin, true).await {
                    Ok(label) => {
                        by_label.insert(label, origin.clone());
                    }
                    Err(err) => eprintln!("harbor-media: seeding to {origin}: {err:#}"),
                }
            }
            let mut told = HashSet::new();
            while told.len() < by_label.len() {
                match events.recv().await {
                    Ok(NodeEvent::PeerSeed { infohash, label, .. }) if infohash == ih => {
                        if let Some(origin) = by_label.get(&label) {
                            if told.insert(origin.clone()) {
                                listener.published(origin.clone());
                            }
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => return,
                }
            }
        });
        Ok(())
    }

    /// Opens a post's swarm from its info dictionary and joins the nodes of
    /// `origins`; returns the infohash. `duration_ms` (from the post) sizes
    /// the deadline window before the player reports positions.
    pub fn watch(&self, info: Vec<u8>, origins: Vec<String>, path: String, duration_ms: u64) -> Result<String> {
        let info = Info::parse(&info).map_err(|e| anyhow::anyhow!("{e}"))?;
        let ih = info.infohash;
        let hex = metainfo::hex(&ih);
        let (node, http, store) = (self.node.clone(), self.http.clone(), self.store.clone());
        self.runtime.block_on(async move {
            if node.view(&ih).is_none() {
                let meta = Metainfo::from_info(info);
                let file = meta.info.file_by_path(&path);
                let len = file.map(|f| meta.info.files[f].len).unwrap_or(0);
                store.create(&meta)?;
                let n = meta.info.total_pieces() as usize;
                let have = store.load(&ih)?.map(|e| e.have).unwrap_or_else(|| Bitfield::new(n));
                node.add(meta, have, Fetch::Streaming).await;
                if let (Some(file), true) = (file, duration_ms > 0) {
                    node.stream(ih, StreamOp::Byterate { file, bytes_per_sec: (len * 1000 / duration_ms).max(1) });
                }
            }
            for origin in &origins {
                let (node, http, origin) = (node.clone(), http.clone(), origin.clone());
                tokio::spawn(async move {
                    if let Err(err) = join(&node, &http, ih, &origin, false).await {
                        eprintln!("harbor-media: joining {origin}: {err:#}");
                    }
                });
            }
            anyhow::Ok(())
        })?;
        Ok(hex)
    }

    /// The player's position in `path` (seconds), so pieces are due in playback order.
    pub fn set_playhead(&self, infohash: String, path: String, seconds: f64, duration_seconds: f64) {
        let Some(ih) = metainfo::parse_hex::<32>(&infohash) else { return };
        let Some(view) = self.node.view(&ih) else { return };
        let Some(file) = view.meta.info.file_by_path(&path) else { return };
        if duration_seconds > 0.0 {
            let len = view.meta.info.files[file].len;
            self.node.stream(ih, StreamOp::Playhead { file, offset: (seconds / duration_seconds * len as f64) as u64 });
        }
    }

    /// Pieces held and in the torrent.
    pub fn progress(&self, infohash: String) -> Vec<u64> {
        let view = metainfo::parse_hex::<32>(&infohash).and_then(|ih| self.node.view(&ih));
        view.map_or(vec![0, 0], |v| vec![v.have.count() as u64, v.have.len() as u64])
    }
}

/// Dials a server's node over TCP once it holds (or, for a publisher, has pinned) the torrent.
async fn join(node: &Node, http: &reqwest::Client, ih: [u8; 32], origin: &str, wait_for_pin: bool) -> anyhow::Result<String> {
    let hex = metainfo::hex(&ih);
    let mut wait = std::time::Duration::from_millis(100);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while wait_for_pin && !http.get(format!("{origin}/media/{hex}.json")).send().await.is_ok_and(|r| r.status().is_success()) {
        anyhow::ensure!(std::time::Instant::now() < deadline, "{origin} did not pin the post");
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(std::time::Duration::from_secs(1));
    }
    let contact: serde_json::Value = serde_json::from_slice(&http.get(format!("{origin}/media/node.json")).send().await?.bytes().await?)?;
    let addr = contact["tcp"][0].as_str().ok_or_else(|| anyhow::anyhow!("no TCP address"))?.to_owned();
    tcp::connect(node, ih, addr.parse()?).await?;
    Ok(addr)
}
