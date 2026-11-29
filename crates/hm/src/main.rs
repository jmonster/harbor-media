//! `hm`: make v2 torrents, publish media posts and seed them.

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use hm_core::bitfield::Bitfield;
use hm_core::merkle::FileHasher;
use hm_core::metainfo::{self, Metainfo, NewFile};
use hm_core::picker::Fetch;
use hm_net::node::{self, Node, NodeConfig, NodeEvent};
use hm_net::store::Store;
use hm_net::tcp;

#[derive(Parser)]
#[command(name = "hm", about = "Harbor media: BitTorrent v2 torrents for Polycentric posts")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Hash files into a v2 .torrent (one file, or several under --name).
    Make {
        files: Vec<PathBuf>,
        /// Torrent name; defaults to the single file's name.
        #[arg(long)]
        name: Option<String>,
        /// Where to write the .torrent; defaults to <infohash>.torrent.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Also place the torrent and its files in this node store, complete.
        #[arg(long)]
        store: Option<PathBuf>,
        /// Piece length in bytes (a power of two from 16 KiB); chosen from the size by default.
        #[arg(long)]
        piece_len: Option<u64>,
    },
    /// Download a torrent completely from the given peers into a node store.
    Get {
        torrent: PathBuf,
        /// Peers to dial over TCP.
        #[arg(long, required = true)]
        peer: Vec<std::net::SocketAddr>,
        /// Dial them over uTP instead.
        #[arg(long)]
        utp: bool,
        /// Node store the download lands in (`<store>/<infohash>/files/...`).
        #[arg(long)]
        store: PathBuf,
    },
    /// Publish media: make the torrent, post it to Polycentric servers, and
    /// seed it to each server's node until that node holds every piece.
    Publish {
        files: Vec<PathBuf>,
        /// Torrent name; defaults to the single file's name.
        #[arg(long)]
        name: Option<String>,
        /// The post's text.
        #[arg(long, default_value = "")]
        text: String,
        /// The Polycentric identity directory (`polycentric-identity --dir`).
        #[arg(long)]
        identity: PathBuf,
        /// The `polycentric-identity` program.
        #[arg(long, default_value = "polycentric-identity")]
        polycentric_identity: PathBuf,
        /// A server as `<polycentric url>[,<media origin>]`; the media origin
        /// (where its hm-node serves /media/*) defaults to the server's.
        #[arg(long, required = true)]
        server: Vec<String>,
        /// The publisher's node store (the torrent and its files land here).
        #[arg(long)]
        store: PathBuf,
        /// DHT bootstrap nodes for the author's BEP 44 list (default: the public ones).
        #[arg(long)]
        dht_bootstrap: Vec<String>,
    },
    /// Seed a torrent whose complete files are in a node store, over TCP.
    Seed {
        torrent: PathBuf,
        #[arg(long)]
        store: PathBuf,
        #[arg(long, default_value = "127.0.0.1:0")]
        tcp: std::net::SocketAddr,
        /// Peers to dial as well.
        #[arg(long)]
        peer: Vec<std::net::SocketAddr>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Make { files, name, output, store, piece_len } => make(files, name, output, store, piece_len),
        Command::Get { torrent, peer, store, utp } => get(torrent, peer, store, utp).await,
        Command::Seed { torrent, store, tcp, peer } => seed(torrent, store, tcp, peer).await,
        Command::Publish { files, name, text, identity, polycentric_identity, server, store, dht_bootstrap } => {
            publish(files, name, text, identity, polycentric_identity, server, store, dht_bootstrap).await
        }
    }
}

fn client_node(store: &Store) -> Node {
    Node::start(NodeConfig {
        store: store.clone(),
        peer_id: node::random_peer_id(),
        upload_slots: 8,
        extensions: vec!["hm_signal".into(), "hm_dht".into()],
        seed: node::random_u64(),
    })
}

async fn get(torrent: PathBuf, peers: Vec<std::net::SocketAddr>, store: PathBuf, utp: bool) -> Result<()> {
    let meta = Metainfo::parse(&std::fs::read(&torrent)?)?;
    let ih = meta.info.infohash;
    let store = Store::open(store)?;
    store.create(&meta)?;
    let have = store.load(&ih)?.map(|e| e.have).unwrap_or_default();
    let node = client_node(&store);
    let mut events = node.events.subscribe();
    node.add(meta.clone(), have.clone(), Fetch::Everything).await;
    if have.all() && have.len() > 0 {
        println!("complete");
        return Ok(());
    }
    let utp = if utp { Some(hm_net::utp::Utp::listen(node.clone(), "0.0.0.0:0".parse()?, tcp::Limits::default()).await?) } else { None };
    for p in &peers {
        match &utp {
            Some(u) => u.connect(&node, ih, *p).await?,
            None => tcp::connect(&node, ih, *p).await?,
        }
    }
    loop {
        match events.recv().await {
            Ok(NodeEvent::Complete { infohash }) if infohash == ih => break,
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(e) => bail!("node stopped: {e}"),
        }
    }
    store.save_have(&ih, &Bitfield::full(meta.info.total_pieces() as usize))?;
    println!("complete");
    Ok(())
}

async fn seed(torrent: PathBuf, store: PathBuf, tcp_addr: std::net::SocketAddr, peers: Vec<std::net::SocketAddr>) -> Result<()> {
    let meta = Metainfo::parse(&std::fs::read(&torrent)?)?;
    let ih = meta.info.infohash;
    let store = Store::open(store)?;
    let entry = store.load(&ih)?.context("torrent is not in the store")?;
    let node = client_node(&store);
    node.add(entry.meta, entry.have, Fetch::Everything).await;
    let limits = tcp::Limits::default();
    let addr = tcp::listen(node.clone(), tcp_addr, limits.clone()).await?;
    // uTP on the same port number.
    hm_net::utp::Utp::listen(node.clone(), addr, limits).await?;
    for p in &peers {
        tcp::connect(&node, ih, *p).await?;
    }
    println!("seeding {} on {addr}", metainfo::hex(&ih));
    std::future::pending::<()>().await;
    Ok(())
}

fn file_name(p: &std::path::Path) -> Result<String> {
    Ok(p.file_name().and_then(|n| n.to_str()).context("file name is not UTF-8")?.to_owned())
}

fn make(files: Vec<PathBuf>, name: Option<String>, output: Option<PathBuf>, store: Option<PathBuf>, piece_len: Option<u64>) -> Result<()> {
    let meta = make_torrent(&files, name, store, piece_len)?;
    let hex = metainfo::hex(&meta.info.infohash);
    let out = output.unwrap_or_else(|| PathBuf::from(format!("{hex}.torrent")));
    std::fs::write(&out, meta.to_torrent())?;
    println!("{hex}");
    for f in &meta.info.files {
        eprintln!("  {} ({} bytes)", f.path_string(), f.len);
    }
    eprintln!("piece length {} bytes, {} pieces, wrote {}", meta.info.piece_len, meta.info.total_pieces(), out.display());
    Ok(())
}

/// Hashes `files` into a v2 torrent, placing it complete in `store` when given.
fn make_torrent(files: &[PathBuf], name: Option<String>, store: Option<PathBuf>, piece_len: Option<u64>) -> Result<Metainfo> {
    if files.is_empty() {
        bail!("no files");
    }
    let total: u64 = files.iter().map(|f| f.metadata().map(|m| m.len())).sum::<std::io::Result<u64>>()?;
    let piece_len = piece_len.unwrap_or_else(|| metainfo::choose_piece_len(total));
    let single = files.len() == 1;
    let name = match name {
        Some(n) => n,
        None if single => file_name(&files[0])?,
        None => bail!("several files need --name"),
    };
    let mut new = Vec::with_capacity(files.len());
    let mut buf = vec![0u8; 1 << 20];
    for path in files {
        let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut hasher = FileHasher::new(piece_len);
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let (root, len, piece_layer) = hasher.finish();
        let components = if single { Vec::new() } else { vec![file_name(path)?] };
        new.push(NewFile { components, len, root: (len > 0).then_some(root), piece_layer });
    }
    let meta = metainfo::build(&name, piece_len, new)?;
    if let Some(root) = store {
        // Order sources by the torrent's file order.
        let sources: Vec<PathBuf> = meta
            .info
            .files
            .iter()
            .map(|f| {
                let leaf = f.path.last().unwrap();
                files.iter().find(|p| file_name(p).is_ok_and(|n| &n == leaf)).cloned().context("file missing")
            })
            .collect::<Result<_>>()?;
        Store::open(root)?.import(&meta, &sources)?;
    }
    Ok(meta)
}

/// What `ffprobe` reports about a media file, as `MediaFile` fields.
fn probe(path: &std::path::Path, file: &mut hm_polycentric::MediaFile) {
    let Ok(out) = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_streams", "-show_format"])
        .arg(path)
        .output()
    else {
        return;
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { return };
    if let Some(d) = json["format"]["duration"].as_str().and_then(|d| d.parse::<f64>().ok()) {
        file.duration_ms = (d * 1000.0).round() as i64;
    }
    let mut codecs = Vec::new();
    for stream in json["streams"].as_array().into_iter().flatten() {
        match stream["codec_name"].as_str().unwrap_or("") {
            "h264" => {
                let profile = match stream["profile"].as_str().unwrap_or("") {
                    "Baseline" | "Constrained Baseline" => "42",
                    "Main" => "4d",
                    "High 10" => "6e",
                    _ => "64",
                };
                let level = stream["level"].as_i64().unwrap_or(40);
                codecs.push(format!("avc1.{profile}00{level:02x}"));
                file.width = stream["width"].as_i64().unwrap_or(0) as i32;
                file.height = stream["height"].as_i64().unwrap_or(0) as i32;
            }
            "aac" => codecs.push("mp4a.40.2".into()),
            "opus" => codecs.push("opus".into()),
            "flac" => codecs.push("flac".into()),
            "mp3" => codecs.push("mp4a.6b".into()),
            _ => {}
        }
    }
    file.codecs = codecs.join(", ");
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "opus" | "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

async fn publish(
    files: Vec<PathBuf>,
    name: Option<String>,
    text: String,
    identity: PathBuf,
    tool: PathBuf,
    servers: Vec<String>,
    store: PathBuf,
    dht_bootstrap: Vec<String>,
) -> Result<()> {
    let meta = make_torrent(&files, name, Some(store.clone()), None)?;
    let ih = meta.info.infohash;
    // The post: the info dictionary and what each file is.
    let media = hm_polycentric::Media {
        info: meta.info.raw.clone(),
        files: meta
            .info
            .files
            .iter()
            .map(|f| {
                let leaf = f.path.last().unwrap();
                let source = files.iter().find(|p| file_name(p).is_ok_and(|n| &n == leaf));
                let mut file = hm_polycentric::MediaFile {
                    path: f.path_string(),
                    role: "original".into(),
                    mime_type: mime(leaf).into(),
                    ..Default::default()
                };
                if let Some(source) = source {
                    probe(source, &mut file);
                }
                file
            })
            .collect(),
    };
    let media_path = store.join(format!("{}.media", metainfo::hex(&ih)));
    std::fs::write(&media_path, prost::Message::encode_to_vec(&media))?;
    let run = |args: &[&std::ffi::OsStr]| -> Result<String> {
        let out = std::process::Command::new(&tool).arg("--dir").arg(&identity).args(args).output().with_context(|| format!("run {}", tool.display()))?;
        if !out.status.success() {
            bail!("{} failed: {}", tool.display(), String::from_utf8_lossy(&out.stderr));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let pointer = run(&["post".as_ref(), "--text".as_ref(), text.as_ref(), "--media".as_ref(), media_path.as_os_str()])?;
    println!("post {pointer}");
    let servers: Vec<(String, String)> = servers
        .iter()
        .map(|s| match s.split_once(',') {
            Some((p, m)) => (p.trim_end_matches('/').to_owned(), m.trim_end_matches('/').to_owned()),
            None => (s.trim_end_matches('/').to_owned(), s.trim_end_matches('/').to_owned()),
        })
        .collect();
    for (polycentric, _) in &servers {
        run(&["publish".as_ref(), polycentric.as_ref()])?;
    }
    // The author's newest media in the DHT (BEP 44, signed with the post's key),
    // so it resolves with every server gone.
    let seed: [u8; 32] = metainfo::parse_hex(&run(&["private-key".as_ref()])?).context("private key")?;
    let dht = hm_net::dht::Dht::start("0.0.0.0:0".parse()?, (!dht_bootstrap.is_empty()).then_some(&dht_bootstrap[..]), false)?;
    if dht.bootstrapped().await {
        let key = hm_core::sign::public_key(&seed);
        let previous = dht.get(&key).await;
        let value = hm_net::dht::with_newest(&previous.as_ref().map(|i| hm_net::dht::infohashes(&i.value)).unwrap_or_default(), ih);
        let seq = previous.map_or(1, |i| i.seq + 1);
        let signature = hm_core::sign::sign(&seed, &hm_net::dht::Item::signable(seq, &value));
        dht.put(&hm_net::dht::Item { key, seq, value, signature }).await?;
        println!("dht {} seq {seq}", metainfo::hex(&key));
    } else {
        eprintln!("the DHT is unreachable; the author's list was not published");
    }
    // Seed to each server's node: once it pins the post, dial it over TCP.
    let store = Store::open(store)?;
    let node = client_node(&store);
    let mut events = node.events.subscribe();
    let entry = store.load(&ih)?.context("torrent missing from the store")?;
    node.add(entry.meta, entry.have, Fetch::Everything).await;
    let http = reqwest::Client::new();
    let hex = metainfo::hex(&ih);
    let mut pending: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (polycentric, origin) in &servers {
        let contact: serde_json::Value = serde_json::from_slice(&http.get(format!("{origin}/media/node.json")).send().await?.bytes().await?)?;
        let tcp = contact["tcp"][0].as_str().context("the node advertises no TCP address")?.to_owned();
        // The node pins after reading the post from its server's feed.
        let mut wait = std::time::Duration::from_millis(100);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !http.get(format!("{origin}/media/{hex}.json")).send().await.is_ok_and(|r| r.status().is_success()) {
            if std::time::Instant::now() > deadline {
                bail!("{polycentric} did not pin the post");
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(std::time::Duration::from_secs(1));
        }
        tcp::connect(&node, ih, tcp.parse()?).await?;
        pending.insert(tcp, polycentric.clone());
    }
    while !pending.is_empty() {
        match events.recv().await {
            Ok(NodeEvent::PeerSeed { infohash, label, .. }) if infohash == ih => {
                if let Some(server) = pending.remove(&label) {
                    println!("Published to {server}");
                }
            }
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(e) => bail!("node stopped: {e}"),
        }
    }
    println!("Published {hex}");
    Ok(())
}
