//! `hm`: make v2 torrents, publish media posts and seed them.

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use hm_core::merkle::FileHasher;
use hm_core::metainfo::{self, NewFile};
use hm_net::store::Store;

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
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Make { files, name, output, store, piece_len } => make(files, name, output, store, piece_len),
    }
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
