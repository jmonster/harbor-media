//! BitTorrent over TCP: accept connections for any stored torrent, and dial peers.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use hm_core::merkle::Hash;
use hm_core::wire::{HANDSHAKE_LEN, Handshake};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::node::{ConnWriter, Node, Out};

/// Accepts peers until the listener fails; returns the bound address at once.
pub async fn listen(node: Node, addr: SocketAddr) -> Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await.with_context(|| format!("bind TCP {addr}"))?;
    let local = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((stream, from)) = listener.accept().await else { continue };
            let node = node.clone();
            tokio::spawn(async move {
                if let Err(err) = accept(node, stream, from).await {
                    tracing::debug!(%from, %err, "TCP peer refused");
                }
            });
        }
    });
    Ok(local)
}

async fn accept(node: Node, mut stream: TcpStream, from: SocketAddr) -> Result<()> {
    let mut head = [0u8; HANDSHAKE_LEN];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut head)).await??;
    let hs = Handshake::decode(&head).context("not a BitTorrent handshake")?;
    let Some(infohash) = node.shared.by_short(&hs.infohash) else { bail!("unknown infohash") };
    run(node, stream, infohash, from.to_string(), Some(head.to_vec()));
    Ok(())
}

/// Dials a peer for `infohash`.
pub async fn connect(node: &Node, infohash: Hash, addr: SocketAddr) -> Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr)).await??;
    run(node.clone(), stream, infohash, addr.to_string(), None);
    Ok(())
}

fn run(node: Node, stream: TcpStream, infohash: Hash, label: String, first: Option<Vec<u8>>) {
    let _ = stream.set_nodelay(true);
    let (mut read, write) = stream.into_split();
    let (id, writer) = node.connect(infohash, label);
    if let Some(first) = first {
        node.data(id, Bytes::from(first));
    }
    tokio::spawn(write_loop(write, writer));
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => node.data(id, Bytes::copy_from_slice(&buf[..n])),
            }
        }
        node.closed(id);
    });
}

async fn write_loop(mut write: tokio::net::tcp::OwnedWriteHalf, mut writer: ConnWriter) {
    while let Some(out) = writer.rx.recv().await {
        match out {
            Out::Data(bytes) => {
                if write.write_all(&bytes).await.is_err() {
                    break;
                }
                writer.written(bytes.len());
            }
            Out::Close => break,
        }
    }
    let _ = write.shutdown().await;
}
