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
        /// Node store the download lands in (`<store>/<infohash>/files/...`).
        #[arg(long)]
        store: PathBuf,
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
        Command::Get { torrent, peer, store } => get(torrent, peer, store).await,
        Command::Seed { torrent, store, tcp, peer } => seed(torrent, store, tcp, peer).await,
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

async fn get(torrent: PathBuf, peers: Vec<std::net::SocketAddr>, store: PathBuf) -> Result<()> {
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
    for p in &peers {
        tcp::connect(&node, ih, *p).await?;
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
    let addr = tcp::listen(node.clone(), tcp_addr).await?;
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
    for path in &files {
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
    let hex = metainfo::hex(&meta.info.infohash);
    let out = output.unwrap_or_else(|| PathBuf::from(format!("{hex}.torrent")));
    std::fs::write(&out, meta.to_torrent())?;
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
    println!("{hex}");
    for f in &meta.info.files {
        eprintln!("  {} ({} bytes)", f.path_string(), f.len);
    }
    eprintln!("piece length {} bytes, {} pieces, wrote {}", piece_len, meta.info.total_pieces(), out.display());
    Ok(())
}
