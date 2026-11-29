//! HTTP under `/media/*`: `.torrent` files with piece layers and this node's
//! web seed URL, and the web seed itself (BEP 19, single byte ranges), served
//! only from verified pieces.

use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use hm_core::metainfo;
use hm_net::node::Node;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

/// How browsers reach this node without its HTTP: WebRTC Direct addresses,
/// the DTLS fingerprint they pin, and the node's Ed25519 key that names it.
#[derive(Clone)]
pub struct Contact {
    pub key: String,
    pub fingerprint: String,
    pub addresses: Vec<String>,
    pub tcp: Vec<String>,
}

pub struct AppState {
    pub node: Node,
    pub public: String,
    pub contact: Option<Contact>,
    pub web_seed: bool,
    pub upstream: Option<String>,
    pub proxy: Proxy,
}

/// Clients for the upstream: HTTP/1.1, and HTTP/2 without TLS (prior
/// knowledge) for gRPC, whose trailers pass through untouched.
pub struct Proxy {
    http1: hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>,
    http2: hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>,
}

impl Proxy {
    pub fn new() -> Self {
        use hyper_util::client::legacy::Client;
        use hyper_util::rt::TokioExecutor;
        Self {
            http1: Client::builder(TokioExecutor::new()).build_http(),
            http2: Client::builder(TokioExecutor::new()).http2_only(true).build_http(),
        }
    }
}

type Library = AppState;

pub fn router(library: Arc<Library>, web: Option<PathBuf>) -> Router {
    let proxied = library.upstream.is_some();
    let mut r = Router::new()
        .route("/media/node.json", get(node_json))
        .route("/media/{*rest}", get(media).head(media).options(preflight))
        .with_state(library.clone());
    if proxied {
        r = r.fallback(move |req: axum::extract::Request| proxy(library.clone(), req));
    } else if let Some(dir) = web {
        r = r.fallback(move |method: Method, uri: axum::http::Uri| static_file(dir.clone(), method, uri));
    }
    r
}

fn cors(h: &mut HeaderMap) {
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("Content-Range, Content-Length, Accept-Ranges"));
}

async fn preflight() -> Response {
    let mut r = StatusCode::NO_CONTENT.into_response();
    cors(r.headers_mut());
    r.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Range"));
    r.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, HEAD"));
    r.headers_mut().insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    r
}

fn status(code: StatusCode) -> Response {
    let mut r = code.into_response();
    cors(r.headers_mut());
    r
}

/// Parses a single `bytes=a-b`, `bytes=a-` or `bytes=-n` range against `len`.
/// `None` means serve the whole body; `Some(Err)` is unsatisfiable.
fn parse_range(value: &str, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            if n == 0 {
                return Some(Err(()));
            }
            (len.saturating_sub(n), len)
        }
        (a, "") => (a.parse().ok()?, len),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.saturating_add(1).min(len)),
    };
    if start >= end || start >= len {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

pub fn mime_for(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "opus" | "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

async fn node_json(State(lib): State<Arc<Library>>) -> Response {
    let Some(c) = &lib.contact else { return status(StatusCode::NOT_FOUND) };
    let list = |v: &[String]| v.iter().map(|a| format!("\"{a}\"")).collect::<Vec<_>>().join(",");
    let body = format!(
        "{{\"key\":\"{}\",\"fingerprint\":\"{}\",\"addresses\":[{}],\"tcp\":[{}]}}",
        c.key,
        c.fingerprint,
        list(&c.addresses),
        list(&c.tcp)
    );
    let mut r = Response::new(Body::from(body));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    cors(r.headers_mut());
    r
}

async fn media(State(lib): State<Arc<Library>>, method: Method, Path(rest): Path<String>, headers: HeaderMap) -> Response {
    if let Some(hex) = rest.strip_suffix(".json") {
        // How much of a torrent this node holds: a seeder is complete when have == pieces.
        let Some(ih) = metainfo::parse_hex::<32>(hex) else { return status(StatusCode::NOT_FOUND) };
        let Some(view) = lib.node.view(&ih) else { return status(StatusCode::NOT_FOUND) };
        let body = format!("{{\"pieces\":{},\"have\":{}}}", view.have.len(), view.have.count());
        let mut r = Response::new(Body::from(body));
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        cors(r.headers_mut());
        return r;
    }
    if let Some(hex) = rest.strip_suffix(".torrent") {
        let Some(ih) = metainfo::parse_hex::<32>(hex) else { return status(StatusCode::NOT_FOUND) };
        let Some(view) = lib.node.view(&ih) else { return status(StatusCode::NOT_FOUND) };
        let mut meta = (*view.meta).clone();
        meta.url_list = vec![format!("{}/media/{}/", lib.public, hex)];
        let mut r = Response::new(Body::from(meta.to_torrent()));
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-bittorrent"));
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
        cors(r.headers_mut());
        return r;
    }
    let Some((hex, path)) = rest.split_once('/') else { return status(StatusCode::NOT_FOUND) };
    let Some(ih) = metainfo::parse_hex::<32>(hex) else { return status(StatusCode::NOT_FOUND) };
    if !lib.web_seed {
        return status(StatusCode::NOT_FOUND);
    }
    let Some(view) = lib.node.view(&ih) else { return status(StatusCode::NOT_FOUND) };
    let meta = view.meta.clone();
    let Some(file) = meta.info.file_by_path(path) else { return status(StatusCode::NOT_FOUND) };
    let len = meta.info.files[file].len;
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| parse_range(v, len));
    let (start, end, partial) = match range {
        None => (0, len, false),
        Some(Ok((a, b))) => (a, b, true),
        Some(Err(())) => {
            let mut r = status(StatusCode::RANGE_NOT_SATISFIABLE);
            r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{len}")).unwrap());
            return r;
        }
    };
    // Serve only verified bytes.
    {
        let f = &meta.info.files[file];
        let pl = meta.info.piece_len;
        if end > start {
            let first = f.first_piece + (start / pl) as u32;
            let last = f.first_piece + ((end - 1) / pl) as u32;
            if !(first..=last).all(|p| view.have.get(p as usize)) {
                return status(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
    }
    let mut r = if method == Method::HEAD || end == start {
        Response::new(Body::empty())
    } else {
        let mut fh = match tokio::fs::File::open(lib.node.store.file_path(&meta, file)).await {
            Ok(f) => f,
            Err(_) => return status(StatusCode::NOT_FOUND),
        };
        if fh.seek(SeekFrom::Start(start)).await.is_err() {
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Response::new(Body::from_stream(ReaderStream::with_capacity(fh.take(end - start), 256 * 1024)))
    };
    let h = r.headers_mut();
    cors(h);
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime_for(path)));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    if partial {
        *r.status_mut() = StatusCode::PARTIAL_CONTENT;
        r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes {start}-{}/{len}", end - 1)).unwrap());
    }
    r
}

/// Forwards a request to the upstream origin and streams the answer back,
/// trailers included (gRPC over HTTP/2 needs them).
async fn proxy(lib: Arc<Library>, req: axum::extract::Request) -> Response {
    let upstream = lib.upstream.as_deref().unwrap();
    let (mut parts, body) = req.into_parts();
    let target = format!("{upstream}{}", parts.uri.path_and_query().map_or("/", |p| p.as_str()));
    let Ok(uri) = target.parse::<axum::http::Uri>() else { return status(StatusCode::BAD_GATEWAY) };
    parts.uri = uri;
    for name in [header::HOST, header::CONNECTION, header::TRANSFER_ENCODING] {
        parts.headers.remove(name);
    }
    let h2 = parts.version == axum::http::Version::HTTP_2;
    let request = axum::http::Request::from_parts(parts, body);
    let answer = if h2 { lib.proxy.http2.request(request).await } else { lib.proxy.http1.request(request).await };
    match answer {
        Ok(answer) => answer.map(Body::new),
        Err(_) => status(StatusCode::BAD_GATEWAY),
    }
}

async fn static_file(dir: PathBuf, method: Method, uri: axum::http::Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let rel = uri.path().trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.split('/').any(|c| c == ".." || c.is_empty()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = dir.join(rel);
    let Ok(mut f) = tokio::fs::File::open(&path).await else { return StatusCode::NOT_FOUND.into_response() };
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).await.is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut r = Response::new(Body::from(bytes));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime_for(rel)));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if rel == "sw.js" {
        r.headers_mut().insert("Service-Worker-Allowed", HeaderValue::from_static("/"));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 10), Some(Ok((0, 10))));
        assert_eq!(parse_range("bytes=2-4", 10), Some(Ok((2, 5))));
        assert_eq!(parse_range("bytes=-3", 10), Some(Ok((7, 10))));
        assert_eq!(parse_range("bytes=5-100", 10), Some(Ok((5, 10))));
        assert_eq!(parse_range("bytes=10-", 10), Some(Err(())));
        assert_eq!(parse_range("bytes=0-1,3-4", 10), None);
    }
}
