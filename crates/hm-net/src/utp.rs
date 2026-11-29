//! BitTorrent over uTP (BEP 29), through `librqbit-utp`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use hm_core::merkle::Hash;
use librqbit_utp::UtpSocketUdp;

use crate::node::Node;
use crate::tcp::{Limits, read_handshake, run_stream};

#[derive(Clone)]
pub struct Utp {
    socket: Arc<UtpSocketUdp>,
}

impl Utp {
    /// Binds a uTP socket and accepts peers for the node's torrents.
    pub async fn listen(node: Node, addr: SocketAddr, limits: Limits) -> Result<Self> {
        let socket = UtpSocketUdp::new_udp(addr).await.map_err(|e| anyhow::anyhow!("bind uTP {addr}: {e}"))?;
        let accepting = socket.clone();
        tokio::spawn(async move {
            loop {
                let Ok(mut stream) = accepting.accept().await else { continue };
                let Some(admitted) = limits.admit(stream.remote_addr().ip()) else {
                    tracing::debug!(from = %stream.remote_addr(), "uTP peer refused: connection limits");
                    continue;
                };
                let node = node.clone();
                tokio::spawn(async move {
                    let label = format!("utp:{}", stream.remote_addr());
                    match read_handshake(&node, &mut stream).await {
                        Ok((infohash, head)) => {
                            let (read, write) = stream.split();
                            run_stream(node, read, write, infohash, label, Some(head), Some(admitted));
                        }
                        Err(err) => tracing::debug!(%err, "uTP peer refused"),
                    }
                });
            }
        });
        Ok(Self { socket })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.socket.bind_addr()
    }

    /// Dials a peer for `infohash` over uTP.
    pub async fn connect(&self, node: &Node, infohash: Hash, addr: SocketAddr) -> Result<()> {
        let stream = tokio::time::timeout(Duration::from_secs(10), self.socket.connect(addr))
            .await
            .context("uTP connect timed out")?
            .map_err(|e| anyhow::anyhow!("uTP connect {addr}: {e}"))?;
        let (read, write) = stream.split();
        run_stream(node.clone(), read, write, infohash, addr.to_string(), None, None);
        Ok(())
    }
}
