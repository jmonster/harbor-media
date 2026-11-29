//! `hm-node`: seeds Harbor media beside a Polycentric server.

mod dht_ext;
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
    /// Proxy every path outside `/media/*` to this origin (the Polycentric
    /// server), so one origin serves both, as the production reverse proxy does.
    #[arg(long)]
    upstream: Option<String>,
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
    /// Bytes of media pinned in all (default: what the store's filesystem has
    /// free, plus what pinned media already occupies, less 1 GiB).
    #[arg(long)]
    capacity: Option<u64>,
    /// Seconds between checks that pinned posts are still on the server;
    /// media of deleted or removed posts is unpinned.
    #[arg(long, default_value_t = 600)]
    recheck_secs: u64,
    /// Join the mainline DHT on this UDP address.
    #[arg(long)]
    dht: Option<std::net::SocketAddrV4>,
    /// DHT bootstrap nodes (default: the public ones).
    #[arg(long)]
    dht_bootstrap: Vec<String>,
    /// Start a private DHT (the first node others bootstrap from).
    #[arg(long)]
    dht_root: bool,
    /// Also accept and dial peers over uTP on the TCP port number.
    #[arg(long, default_value_t = true)]
    utp: bool,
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
    let db = match &args.database {
        Some(url) => Some(pin::connect(url).await?),
        None => None,
    };
    if let Some(polycentric) = &args.polycentric {
        let db = db.clone().ok_or_else(|| anyhow::anyhow!("--polycentric needs --database"))?;
        pin::Pinner { node: node.clone(), polycentric: polycentric.trim_end_matches('/').to_owned(), quota: args.quota, capacity: args.capacity, recheck: std::time::Duration::from_secs(args.recheck_secs.max(1)), db, http: reqwest::Client::new() }.spawn();
    }
    let limits = tcp::Limits::default();
    let tcp_addr = tcp::listen(node.clone(), args.tcp, limits.clone()).await?;
    if args.utp {
        hm_net::utp::Utp::listen(node.clone(), tcp_addr, limits).await?;
    }
    if let Some(bind) = args.dht {
        let bootstrap: Option<&[String]> = if args.dht_root { Some(&[]) } else if args.dht_bootstrap.is_empty() { None } else { Some(&args.dht_bootstrap) };
        let dht = hm_net::dht::Dht::start(bind, bootstrap, true)?;
        dht_ext::spawn(node.clone(), dht, tcp_addr, db.clone());
    }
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
    let state = Arc::new(http::AppState {
        node,
        public,
        contact,
        web_seed: !args.no_web_seed,
        upstream: args.upstream.as_deref().map(|u| u.trim_end_matches('/').to_owned()),
        proxy: http::Proxy::new(),
    });
    let http_listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(http = %http_listener.local_addr()?, tcp = %tcp_addr, rtc = ?listener.as_ref().map(Listener::port), torrents, "hm-node listening");
    axum::serve(http_listener, http::router(state, args.web).into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}
