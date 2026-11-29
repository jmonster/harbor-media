//! The loopback HTTP endpoint native players read: `GET /media/<infohash>/<path>`
//! with Range, answered with verified bytes as the swarm delivers them. Each
//! request is a player read: it drives the deadline window, and closing it
//! (the player seeking away) closes the window.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use hm_core::metainfo;

use crate::node::{Node, StreamOp};

/// Largest chunk handed to the player at once.
const CHUNK: u64 = 256 * 1024;

struct Loopback {
    node: Node,
    next: AtomicU64,
    /// The `Host` header the platform player sends; any other (a web page
    /// reaching this port through DNS rebinding) is refused.
    host: String,
}

/// Serves the endpoint on `127.0.0.1` and returns its address.
pub async fn serve(node: Node, port: u16) -> Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    let addr = listener.local_addr()?;
    let state = Arc::new(Loopback { node, next: AtomicU64::new(1 << 40), host: addr.to_string() });
    let app = Router::new().route("/media/{infohash}/{*path}", get(media).head(media)).with_state(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(addr)
}

fn range(headers: &HeaderMap, len: u64) -> Option<(u64, u64, bool)> {
    let Some(value) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else { return Some((0, len, false)) };
    let spec = value.trim().strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => (len.saturating_sub(n.parse().ok()?), len),
        (a, "") => (a.parse().ok()?, len),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.saturating_add(1).min(len)),
    };
    (start < end).then_some((start, end, true))
}

/// Closes the player read's window when the response is dropped.
struct ReadGuard {
    node: Node,
    infohash: [u8; 32],
    id: u64,
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.node.stream(self.infohash, StreamOp::Close { id: self.id });
    }
}

async fn media(State(lb): State<Arc<Loopback>>, method: Method, Path((ih, path)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if headers.get(header::HOST).and_then(|h| h.to_str().ok()) != Some(lb.host.as_str()) {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    let Some(infohash) = metainfo::parse_hex::<32>(&ih) else { return StatusCode::NOT_FOUND.into_response() };
    let Some(view) = lb.node.view(&infohash) else { return StatusCode::NOT_FOUND.into_response() };
    let meta = view.meta.clone();
    let Some(file) = meta.info.file_by_path(&path) else { return StatusCode::NOT_FOUND.into_response() };
    let len = meta.info.files[file].len;
    let Some((start, end, partial)) = range(&headers, len) else {
        let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{len}")).unwrap());
        return r;
    };
    let mut response = if method == Method::HEAD {
        Response::new(Body::empty())
    } else {
        let id = lb.next.fetch_add(1, Ordering::Relaxed);
        lb.node.stream(infohash, StreamOp::Open { id, file, offset: start });
        let guard = ReadGuard { node: lb.node.clone(), infohash, id };
        let node = lb.node.clone();
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
        tokio::spawn(async move {
            let _guard = guard;
            let f = &meta.info.files[file];
            let pl = meta.info.piece_len;
            let mut pos = start;
            while pos < end {
                let piece = f.first_piece + (pos / pl) as u32;
                if !node.wait_piece(infohash, piece).await {
                    let _ = tx.send(Err(std::io::Error::other("torrent removed"))).await;
                    return;
                }
                let run_end = (u64::from(piece - f.first_piece + 1) * pl).min(f.len);
                let n = (run_end - pos).min(end - pos).min(CHUNK) as usize;
                let (store, m) = (node.store.clone(), meta.clone());
                let data = match tokio::task::spawn_blocking(move || store.read(&m, file, pos, n)).await {
                    Ok(Ok(d)) => d,
                    _ => {
                        let _ = tx.send(Err(std::io::Error::other("read failed"))).await;
                        return;
                    }
                };
                pos += n as u64;
                node.stream(infohash, StreamOp::Advance { id, offset: pos });
                if tx.send(Ok(Bytes::from(data))).await.is_err() {
                    return;
                }
            }
        });
        Response::new(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)))
    };
    let h = response.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime(&path)));
    if partial {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        response.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{}/{len}", end - 1)).unwrap());
    }
    response
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}
