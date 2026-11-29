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
use hm_polycentric::{
    EXPLORE_FEED, GET_POST, GetExploreFeedRequest, GetFeedResponse, GetPostRequest, GetPostResponse, PageParams, grpc_web_message, grpc_web_request,
    media_post,
};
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
    /// Bytes pinned across every identity; `None` sizes it from the store's free space.
    pub capacity: Option<u64>,
    /// How often pinned posts are checked against the server: a post its
    /// author deleted or its operator removed stops being seeded here.
    pub recheck: Duration,
    pub db: Arc<Client>,
    pub http: reqwest::Client,
}

/// Feed pages read per poll while every post on them is new (posts arriving
/// faster than one page per poll are caught up this way).
const MAX_PAGES: usize = 10;
const PAGE: i32 = 100;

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

/// Bytes free on the filesystem holding `path`.
fn free_bytes(path: &std::path::Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path and `st` a properly sized out-parameter.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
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
        let sweep = this.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(sweep.recheck);
            interval.tick().await;
            loop {
                interval.tick().await;
                if let Err(err) = sweep.sweep().await {
                    tracing::warn!(%err, "checking pinned posts");
                }
            }
        });
    }

    async fn feed_page(&self, after: Option<String>) -> Result<GetFeedResponse> {
        let request = GetExploreFeedRequest { page_params: Some(PageParams { limit: Some(PAGE), backward_token: None, forward_token: after }) };
        let response = self
            .http
            .post(format!("{}{}", self.polycentric, EXPLORE_FEED))
            .header("content-type", "application/grpc-web+proto")
            .header("x-grpc-web", "1")
            .body(grpc_web_request(&request))
            .send()
            .await?
            .bytes()
            .await?;
        Ok(GetFeedResponse::decode(grpc_web_message(&response).context("empty feed response")?)?)
    }

    /// Reads the server's newest posts, paging back while every post is new,
    /// and pins new media within quota and capacity.
    async fn poll(&self, seen: &mut HashSet<[u8; 32]>) -> Result<()> {
        let mut after = None;
        for _ in 0..MAX_PAGES {
            let feed = self.feed_page(after).await?;
            let mut all_new = !feed.event_bundles.is_empty();
            for bundle in &feed.event_bundles {
                let Some(post) = media_post(bundle) else { continue };
                let Ok(info) = Info::parse(&post.media.info) else { continue };
                if seen.contains(&info.infohash) || self.node.view(&info.infohash).is_some() {
                    all_new = false;
                    continue;
                }
                let ih = info.infohash;
                if self.pin(&post, info).await? {
                    seen.insert(ih);
                }
            }
            match feed.page_info {
                Some(page) if all_new && page.has_next_page && !page.end_cursor.is_empty() => after = Some(page.end_cursor),
                _ => break,
            }
        }
        Ok(())
    }

    /// Pins one post's media if its author's quota and this node's capacity
    /// allow; false leaves it to be tried again on a later poll.
    async fn pin(&self, post: &hm_polycentric::MediaPost, info: Info) -> Result<bool> {
        let bytes = info.total_len();
        let row = self
            .db
            .query_one(
                "SELECT coalesce(sum(bytes) FILTER (WHERE identity = $1), 0)::bigint, coalesce(sum(bytes), 0)::bigint, coalesce(sum(bytes) FILTER (WHERE complete), 0)::bigint FROM media",
                &[&post.identity],
            )
            .await?;
        let (used, total, complete): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
        if used as u64 + bytes > self.quota {
            tracing::debug!(identity = %post.identity, bytes, used, quota = self.quota, "media over the identity's quota; not pinned");
            return Ok(false);
        }
        // Every pinned byte counts against capacity, whether it has arrived yet or not.
        let capacity = match self.capacity {
            Some(c) => c,
            None => (free_bytes(self.node.store.root())? + complete as u64).saturating_sub(1 << 30),
        };
        if total as u64 + bytes > capacity {
            tracing::warn!(bytes, pinned = total, capacity, "media over this node's capacity; not pinned");
            return Ok(false);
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
        Ok(true)
    }

    /// Whether the server still serves the post `identity`/`sequence`.
    async fn post_exists(&self, identity: &str, sequence: u64) -> Result<bool> {
        let request = GetPostRequest { identity: identity.to_owned(), sequence };
        let response = self
            .http
            .post(format!("{}{}", self.polycentric, GET_POST))
            .header("content-type", "application/grpc-web+proto")
            .header("x-grpc-web", "1")
            .body(grpc_web_request(&request))
            .send()
            .await?;
        let status = response.headers().get("grpc-status").and_then(|v| v.to_str().ok()).map(str::to_owned);
        let body = response.bytes().await?;
        // NOT_FOUND (5) in the headers or the trailer frame; anything else unexpected keeps the pin.
        if status.as_deref() == Some("5") || trailer_status(&body).as_deref() == Some("5") {
            return Ok(false);
        }
        let Some(message) = grpc_web_message(&body) else { return Ok(true) };
        let found = GetPostResponse::decode(message)?;
        Ok(found.candidates.iter().any(|b| media_post(b).is_some_and(|p| p.identity == identity && p.sequence == sequence)))
    }

    /// Unpins media whose post the server no longer serves.
    async fn sweep(&self) -> Result<()> {
        let rows = self.db.query("SELECT infohash, identity, sequence FROM media", &[]).await?;
        for row in rows {
            let (ih, identity, sequence): (Vec<u8>, String, i64) = (row.get(0), row.get(1), row.get(2));
            let Ok(ih) = <[u8; 32]>::try_from(ih.as_slice()) else { continue };
            if self.post_exists(&identity, sequence as u64).await? {
                continue;
            }
            self.node.remove(ih);
            self.node.store.remove(&ih)?;
            self.db.execute("DELETE FROM media WHERE infohash = $1", &[&ih.as_slice()]).await?;
            tracing::info!(infohash = %hm_core::metainfo::hex(&ih), %identity, sequence, "unpinned: the post is gone from the server");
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

/// `grpc-status` from a gRPC-web trailer frame (flag bit 7), if the body has one.
fn trailer_status(body: &[u8]) -> Option<String> {
    let mut at = 0;
    while at + 5 <= body.len() {
        let len = u32::from_be_bytes(body[at + 1..at + 5].try_into().ok()?) as usize;
        let frame = body.get(at + 5..at + 5 + len)?;
        if body[at] & 0x80 != 0 {
            let text = std::str::from_utf8(frame).ok()?;
            return text.lines().find_map(|l| l.strip_prefix("grpc-status:").map(|v| v.trim().to_owned()));
        }
        at += 5 + len;
    }
    None
}
