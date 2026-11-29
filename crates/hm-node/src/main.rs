//! `hm-node`: seeds Harbor media beside a Polycentric server.

mod http;
mod pin;
mod signal;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use hm_core::picker::Fetch;
use hm_net::node::{self, Node, NodeConfig};
use hm_net::store::Store;
use hm_net::webrtc_direct::{Listener, ListenerConfig};
use hm_net::{rtc, tcp};

#[derive(Parser)]
#[command(name = "hm-node", about = "Harbor media seeder")]
pub struct Args {
    /// Node store: one directory per torrent, and the node key.
    #[arg(long)]
    store: PathBuf,
    /// HTTP listen address (web seed, .torrent files, tracker, node contact).
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// The origin clients reach this node's HTTP at, through the reverse proxy.
    #[arg(long)]
    public_url: Option<String>,
    /// BitTorrent TCP listen address.
    #[arg(long, default_value = "0.0.0.0:6881")]
    tcp: SocketAddr,
    /// WebRTC Direct UDP listen address.
    #[arg(long, default_value = "0.0.0.0:6882")]
    rtc: SocketAddr,
    /// Addresses browsers dial for WebRTC Direct (IPv4); defaults to the HTTP listen address.
    #[arg(long)]
    advertise: Vec<IpAddr>,
    /// Run no WebRTC Direct listener (browsers then use the web seed only).
    #[arg(long)]
    no_rtc: bool,
    /// Do not serve the HTTP web seed (peers and .torrent files only).
    #[arg(long)]
    no_web_seed: bool,
    /// Static files served at `/` (the demo page).
    #[arg(long)]
    web: Option<PathBuf>,
    /// The Polycentric server this node runs beside: its posts' media are pinned.
    #[arg(long)]
    polycentric: Option<String>,
    /// Postgres for the media index (required with --polycentric).
    #[arg(long)]
    database: Option<String>,
    /// Bytes of media pinned per identity.
    #[arg(long, default_value_t = 50 << 30)]
    quota: u64,
    /// Peers unchoked at once per torrent.
    #[arg(long, default_value_t = 16)]
    upload_slots: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let store = Store::open(&args.store)?;
    let seed = node::node_key(&store)?;
    let node = Node::start(NodeConfig {
        store: store.clone(),
        peer_id: node::random_peer_id(),
        upload_slots: args.upload_slots,
        extensions: vec!["hm_signal".into(), "hm_dht".into()],
        seed: node::random_u64(),
    });
    let torrents = node.load_store(Fetch::Everything).await?;
    signal::spawn(node.clone());
    if let Some(polycentric) = &args.polycentric {
        let database = args.database.as_deref().ok_or_else(|| anyhow::anyhow!("--polycentric needs --database"))?;
        pin::Pinner {
            node: node.clone(),
            polycentric: polycentric.trim_end_matches('/').to_owned(),
            quota: args.quota,
            db: pin::connect(database).await?,
            http: reqwest::Client::new(),
        }
        .spawn();
    }
    let tcp_addr = tcp::listen(node.clone(), args.tcp).await?;
    let listener = if args.no_rtc {
        None
    } else {
        Some(
            Listener::bind(ListenerConfig {
                bind: args.rtc,
                node_seed: seed,
                on_channel: rtc::channel_handler(node.clone()),
                max_sessions: 4096,
            })
            .await?,
        )
    };
    let advertise = if args.advertise.is_empty() {
        vec![if args.listen.ip().is_unspecified() { IpAddr::from([127, 0, 0, 1]) } else { args.listen.ip() }]
    } else {
        args.advertise.clone()
    };
    let contact = listener.as_ref().map(|listener| http::Contact {
        key: hm_core::metainfo::hex(&hm_core::sign::public_key(&seed)),
        fingerprint: listener.fingerprint().to_owned(),
        addresses: advertise.iter().map(|ip| SocketAddr::new(*ip, listener.port()).to_string()).collect(),
        tcp: advertise.iter().map(|ip| SocketAddr::new(*ip, tcp_addr.port()).to_string()).collect(),
    });
    let public = args.public_url.clone().unwrap_or_else(|| format!("http://{}", args.listen));
    let state = Arc::new(http::AppState { node, public, contact, web_seed: !args.no_web_seed });
    let http_listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(http = %http_listener.local_addr()?, tcp = %tcp_addr, rtc = ?listener.as_ref().map(Listener::port), torrents, "hm-node listening");
    axum::serve(http_listener, http::router(state, args.web)).await?;
    Ok(())
}
