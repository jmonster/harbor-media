//! BitTorrent over TCP: accept connections for any stored torrent, and dial peers.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use hm_core::merkle::Hash;
use hm_core::wire::{HANDSHAKE_LEN, Handshake};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::node::{ConnReader, ConnWriter, Node, Out};

/// Incoming connections accepted at once over TCP and uTP together.
const MAX_INCOMING: usize = 2048;
/// Incoming connections from one IP address.
const MAX_PER_IP: usize = 16;

/// Caps incoming connections, in total and per address.
#[derive(Clone, Default)]
pub struct Limits {
    open: Arc<Mutex<(usize, HashMap<IpAddr, usize>)>>,
}

/// One admitted connection; dropping it frees its place.
pub struct Admitted {
    limits: Limits,
    ip: IpAddr,
}

impl Limits {
    pub fn admit(&self, ip: IpAddr) -> Option<Admitted> {
        let mut open = self.open.lock().unwrap();
        let per_ip = open.1.get(&ip).copied().unwrap_or(0);
        if open.0 >= MAX_INCOMING || per_ip >= MAX_PER_IP {
            return None;
        }
        open.0 += 1;
        open.1.insert(ip, per_ip + 1);
        Some(Admitted { limits: self.clone(), ip })
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut open = self.limits.open.lock().unwrap();
        open.0 -= 1;
        if let Some(n) = open.1.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                open.1.remove(&self.ip);
            }
        }
    }
}

/// Accepts peers until the listener fails; returns the bound address at once.
pub async fn listen(node: Node, addr: SocketAddr, limits: Limits) -> Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await.with_context(|| format!("bind TCP {addr}"))?;
    let local = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((stream, from)) = listener.accept().await else { continue };
            let Some(admitted) = limits.admit(from.ip()) else {
                tracing::debug!(%from, "TCP peer refused: connection limits");
                continue;
            };
            let node = node.clone();
            tokio::spawn(async move {
                if let Err(err) = accept(node, stream, from, admitted).await {
                    tracing::debug!(%from, %err, "TCP peer refused");
                }
            });
        }
    });
    Ok(local)
}

async fn accept(node: Node, mut stream: TcpStream, from: SocketAddr, admitted: Admitted) -> Result<()> {
    let (infohash, head) = read_handshake(&node, &mut stream).await?;
    run(node, stream, infohash, from.to_string(), Some(head), Some(admitted));
    Ok(())
}

/// Reads an incoming handshake and finds the torrent it names.
pub(crate) async fn read_handshake<S: tokio::io::AsyncRead + Unpin>(node: &Node, stream: &mut S) -> Result<(Hash, Vec<u8>)> {
    let mut head = [0u8; HANDSHAKE_LEN];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut head)).await??;
    let hs = Handshake::decode(&head).context("not a BitTorrent handshake")?;
    let Some(infohash) = node.shared.by_short(&hs.infohash) else { bail!("unknown infohash") };
    Ok((infohash, head.to_vec()))
}

/// Dials a peer for `infohash`.
pub async fn connect(node: &Node, infohash: Hash, addr: SocketAddr) -> Result<()> {
    let stream = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr)).await??;
    run(node.clone(), stream, infohash, addr.to_string(), None, None);
    Ok(())
}

fn run(node: Node, stream: TcpStream, infohash: Hash, label: String, first: Option<Vec<u8>>, admitted: Option<Admitted>) {
    let _ = stream.set_nodelay(true);
    let (read, write) = stream.into_split();
    run_stream(node, read, write, infohash, label, first, admitted);
}

/// Runs one torrent's wire over any byte stream (TCP or uTP); `admitted`
/// holds an incoming connection's place until it ends.
pub(crate) fn run_stream<R, W>(node: Node, mut read: R, write: W, infohash: Hash, label: String, first: Option<Vec<u8>>, admitted: Option<Admitted>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer): (ConnReader, ConnWriter) = node.connect(infohash, label);
    tokio::spawn(write_loop(write, writer));
    tokio::spawn(async move {
        let _admitted = admitted;
        if let Some(first) = first {
            if !reader.push(Bytes::from(first)).await {
                return reader.closed();
            }
        }
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let got = tokio::select! {
                got = read.read(&mut buf) => got,
                _ = reader.ended() => break,
            };
            match got {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if !reader.push(Bytes::copy_from_slice(&buf[..n])).await {
                        break;
                    }
                }
            }
        }
        reader.closed();
    });
}

async fn write_loop<W: tokio::io::AsyncWrite + Unpin>(mut write: W, mut writer: ConnWriter) {
    let abort = writer.abort_signal();
    loop {
        let out = tokio::select! {
            out = writer.rx.recv() => out,
            _ = abort.aborted() => return,
        };
        match out {
            Some(Out::Data(bytes)) => {
                let written = tokio::select! {
                    r = write.write_all(&bytes) => r.is_ok(),
                    _ = abort.aborted() => return,
                };
                if !written {
                    break;
                }
                writer.written(bytes.len());
            }
            Some(Out::Close) | None => break,
        }
    }
    let _ = write.shutdown().await;
}
