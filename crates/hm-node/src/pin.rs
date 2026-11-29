//! Pinning: this node follows its Polycentric server's posts and pins the
//! media of identities that publish there, within a per-identity byte quota,
//! fetching each torrent from the swarm (the author's client, other seeders).
//! The index lives in Postgres: infohash, the post's event key, the author,
//! bytes and how many seeds the swarm has.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use hm_core::bitfield::Bitfield;
use hm_core::metainfo::{Info, Metainfo};
use hm_core::picker::Fetch;
use hm_net::node::{Node, NodeEvent};
use hm_polycentric::{EXPLORE_FEED, GetExploreFeedRequest, GetFeedResponse, PageParams, grpc_web_message, grpc_web_request, media_post};
use prost::Message;
use tokio_postgres::Client;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS media (
    infohash bytea PRIMARY KEY,
    identity text NOT NULL,
    sequence bigint NOT NULL,
    author_key bytea NOT NULL,
    bytes bigint NOT NULL,
    seed_count integer NOT NULL DEFAULT 0,
    complete boolean NOT NULL DEFAULT false,
    pinned_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS media_identity ON media (identity);
";

pub struct Pinner {
    pub node: Node,
    pub polycentric: String,
    pub quota: u64,
    pub db: Arc<Client>,
    pub http: reqwest::Client,
}

pub async fn connect(url: &str) -> Result<Arc<Client>> {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.context("connect to Postgres")?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            tracing::error!(%err, "Postgres connection");
        }
    });
    client.batch_execute(SCHEMA).await?;
    Ok(Arc::new(client))
}

impl Pinner {
    pub fn spawn(self) {
        let this = Arc::new(self);
        let follow = this.clone();
        tokio::spawn(async move {
            let mut seen: HashSet<[u8; 32]> = HashSet::new();
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            loop {
                interval.tick().await;
                if let Err(err) = follow.poll(&mut seen).await {
                    tracing::debug!(%err, "following the Polycentric feed");
                }
            }
        });
        let index = this.clone();
        tokio::spawn(async move { index.track().await });
    }

    /// Reads the server's newest posts and pins new media within quota.
    async fn poll(&self, seen: &mut HashSet<[u8; 32]>) -> Result<()> {
        let body = grpc_web_request(&GetExploreFeedRequest { page_params: Some(PageParams { limit: Some(100) }) });
        let response = self
            .http
            .post(format!("{}{}", self.polycentric, EXPLORE_FEED))
            .header("content-type", "application/grpc-web+proto")
            .header("x-grpc-web", "1")
            .body(body)
            .send()
            .await?
            .bytes()
            .await?;
        let feed = GetFeedResponse::decode(grpc_web_message(&response).context("empty feed response")?)?;
        for bundle in &feed.event_bundles {
            let Some(post) = media_post(bundle) else { continue };
            let Ok(info) = Info::parse(&post.media.info) else { continue };
            if !seen.insert(info.infohash) || self.node.view(&info.infohash).is_some() {
                continue;
            }
            let bytes = info.total_len();
            let used: i64 = self
                .db
                .query_one("SELECT coalesce(sum(bytes), 0)::bigint FROM media WHERE identity = $1", &[&post.identity])
                .await?
                .get(0);
            if used as u64 + bytes > self.quota {
                tracing::info!(identity = %post.identity, bytes, used, quota = self.quota, "media over the identity's quota; not pinned");
                continue;
            }
            let meta = Metainfo::from_info(info);
            self.node.store.create(&meta)?;
            let ih = meta.info.infohash;
            let n = meta.info.total_pieces() as usize;
            self.db
                .execute(
                    "INSERT INTO media (infohash, identity, sequence, author_key, bytes) VALUES ($1, $2, $3, $4, $5) ON CONFLICT (infohash) DO NOTHING",
                    &[&ih.as_slice(), &post.identity, &(post.sequence as i64), &post.author_key, &(bytes as i64)],
                )
                .await?;
            self.node.add(meta, Bitfield::new(n), Fetch::Everything).await;
            tracing::info!(infohash = %hm_core::metainfo::hex(&ih), identity = %post.identity, bytes, "pinned");
        }
        Ok(())
    }

    /// Keeps each pinned torrent's completion and seed count current.
    async fn track(&self) {
        let mut events = self.node.events.subscribe();
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                event = events.recv() => {
                    if let Ok(NodeEvent::Complete { infohash }) = event {
                        let _ = self.db.execute("UPDATE media SET complete = true WHERE infohash = $1", &[&infohash.as_slice()]).await;
                        self.update_seeds(infohash).await;
                    }
                }
                _ = interval.tick() => {
                    let rows = self.db.query("SELECT infohash FROM media", &[]).await.unwrap_or_default();
                    for row in rows {
                        let ih: Vec<u8> = row.get(0);
                        if let Ok(ih) = <[u8; 32]>::try_from(ih.as_slice()) {
                            self.update_seeds(ih).await;
                        }
                    }
                }
            }
        }
    }

    async fn update_seeds(&self, infohash: [u8; 32]) {
        let peers = self.node.stats(infohash).await.iter().filter(|p| p.seed).count();
        let me = self.node.view(&infohash).is_some_and(|v| v.have.all());
        let seeds = (peers + usize::from(me)) as i32;
        let _ = self.db.execute("UPDATE media SET seed_count = $2 WHERE infohash = $1", &[&infohash.as_slice(), &seeds]).await;
    }
}
