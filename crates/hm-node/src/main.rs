//! `hm-node`: seeds Harbor media beside a Polycentric server.

mod http;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use hm_net::store::Store;

#[derive(Parser)]
#[command(name = "hm-node", about = "Harbor media seeder")]
pub struct Args {
    /// Node store: one directory per torrent.
    #[arg(long)]
    store: PathBuf,
    /// HTTP listen address (web seed, .torrent files, tracker).
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// The origin clients reach this node's HTTP at, through the reverse proxy.
    #[arg(long)]
    public_url: Option<String>,
    /// Static files served at `/` (the demo page).
    #[arg(long)]
    web: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let store = Store::open(&args.store)?;
    let public = args.public_url.clone().unwrap_or_else(|| format!("http://{}", args.listen));
    let library = Arc::new(http::Library::load(store, public)?);
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(addr = %listener.local_addr()?, torrents = library.len(), "hm-node listening");
    axum::serve(listener, http::router(library, args.web)).await?;
    Ok(())
}
