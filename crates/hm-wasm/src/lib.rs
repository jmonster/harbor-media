//! `hm-core` for the browser's owner window. Times, offsets and ids cross as
//! `f64` (exact below 2^53); events become plain objects.

use hm_core::bitfield::Bitfield;
use hm_core::metainfo::{self, Info, Metainfo};
use hm_core::picker::Fetch;
use hm_core::torrent::{Config, Event, PeerId, Source, Torrent};
use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::prelude::*;

fn set(o: &Object, k: &str, v: impl Into<JsValue>) {
    Reflect::set(o, &JsValue::from_str(k), &v.into()).unwrap();
}

fn source(s: Source) -> JsValue {
    match s {
        Source::Peer(p) => JsValue::from_str(&format!("peer:{}", p.0)),
        Source::WebSeed(i) => JsValue::from_str(&format!("web:{i}")),
        Source::Mixed => JsValue::from_str("mixed"),
    }
}

/// Verifies an author's BEP 44 list (salt `harbor-media`, value = their
/// newest infohashes as one byte string) and returns the infohashes as hex.
#[wasm_bindgen(js_name = verifyAuthorList)]
pub fn verify_author_list(key: &[u8], seq: f64, value: &[u8], signature: &[u8]) -> Result<Array, JsError> {
    let key: [u8; 32] = key.try_into().map_err(|_| JsError::new("key must be 32 bytes"))?;
    let signature: [u8; 64] = signature.try_into().map_err(|_| JsError::new("signature must be 64 bytes"))?;
    let mut v = hm_core::bencode::Encoder::new();
    v.bytes(value);
    let message = hm_core::sign::bep44_message(b"harbor-media", seq as i64, &v.finish());
    if !hm_core::sign::verify(&key, &message, &signature) || value.len() % 32 != 0 {
        return Err(JsError::new("the author's list does not verify"));
    }
    Ok(value.chunks(32).map(|c| JsValue::from_str(&metainfo::hex(c))).collect())
}

/// The infohash of an info dictionary (checks a dictionary a peer sent).
#[wasm_bindgen(js_name = infohashOf)]
pub fn infohash_of(info: &[u8]) -> Result<String, JsError> {
    Ok(metainfo::hex(&Info::parse(info)?.infohash))
}

/// Hashes one file incrementally (BEP 52 Merkle tree), for publishing from the browser.
#[wasm_bindgen]
pub struct Hasher {
    inner: Option<hm_core::merkle::FileHasher>,
}

#[wasm_bindgen]
impl Hasher {
    #[wasm_bindgen(constructor)]
    pub fn new(piece_len: f64) -> Hasher {
        Hasher { inner: Some(hm_core::merkle::FileHasher::new(piece_len as u64)) }
    }
    pub fn update(&mut self, data: &[u8]) {
        if let Some(h) = self.inner.as_mut() {
            h.update(data);
        }
    }
    /// `{root, length, layer}`: the file root, its length and its piece layer (concatenated hashes).
    pub fn finish(&mut self) -> Result<JsValue, JsError> {
        let h = self.inner.take().ok_or_else(|| JsError::new("already finished"))?;
        let (root, len, layer) = h.finish();
        let o = Object::new();
        set(&o, "root", Uint8Array::from(&root[..]));
        set(&o, "length", len as f64);
        set(&o, "layer", Uint8Array::from(&layer.concat()[..]));
        Ok(o.into())
    }
}

/// The piece length for a torrent of `total` bytes.
#[wasm_bindgen(js_name = choosePieceLength)]
pub fn choose_piece_length(total: f64) -> f64 {
    metainfo::choose_piece_len(total as u64) as f64
}

/// Builds a v2 torrent from hashed files `[{name, root, length, layer}]` (one
/// file: the torrent is that file; several: they sit under `name`).
/// Returns `{infohash, info, torrent, files: [path]}`.
#[wasm_bindgen(js_name = makeTorrent)]
pub fn make_torrent(name: &str, piece_len: f64, files: Array) -> Result<JsValue, JsError> {
    let get = |o: &JsValue, k: &str| Reflect::get(o, &JsValue::from_str(k)).map_err(|_| JsError::new("bad file entry"));
    let single = files.length() == 1;
    let mut new = Vec::new();
    for f in files.iter() {
        let file_name = get(&f, "name")?.as_string().ok_or_else(|| JsError::new("file name"))?;
        let root: Vec<u8> = Uint8Array::new(&get(&f, "root")?).to_vec();
        let len = get(&f, "length")?.as_f64().ok_or_else(|| JsError::new("file length"))? as u64;
        let layer: Vec<u8> = Uint8Array::new(&get(&f, "layer")?).to_vec();
        new.push(metainfo::NewFile {
            components: if single { Vec::new() } else { vec![file_name] },
            len,
            root: (len > 0).then(|| root.as_slice().try_into()).transpose().map_err(|_| JsError::new("root"))?,
            piece_layer: layer.chunks(32).map(|c| c.try_into().unwrap()).collect(),
        });
    }
    let meta = metainfo::build(name, piece_len as u64, new)?;
    let o = Object::new();
    set(&o, "infohash", metainfo::hex(&meta.info.infohash));
    set(&o, "info", Uint8Array::from(&meta.info.raw[..]));
    set(&o, "torrent", Uint8Array::from(&meta.to_torrent()[..]));
    set(&o, "files", meta.info.files.iter().map(|f| JsValue::from_str(&f.path_string())).collect::<Array>());
    Ok(o.into())
}

/// A gRPC-web `FeedsService/GetPost` request body.
#[wasm_bindgen(js_name = getPostRequest)]
pub fn get_post_request(identity: &str, sequence: f64) -> Vec<u8> {
    hm_polycentric::grpc_web_request(&hm_polycentric::GetPostRequest { identity: identity.to_owned(), sequence: sequence as u64 })
}

/// The media post in a gRPC-web `GetPost` response body:
/// `{identity, sequence, text, infohash, info, files: [{path, role, mimeType, codecs, width, height, durationMs}]}`.
#[wasm_bindgen(js_name = parsePost)]
pub fn parse_post(body: &[u8]) -> Result<JsValue, JsError> {
    use prost::Message;
    let message = hm_polycentric::grpc_web_message(body).ok_or_else(|| JsError::new("empty response"))?;
    let response = hm_polycentric::GetPostResponse::decode(message)?;
    let post = response.candidates.iter().find_map(hm_polycentric::media_post).ok_or_else(|| JsError::new("no media post"))?;
    let info = Info::parse(&post.media.info)?;
    let o = Object::new();
    set(&o, "identity", post.identity.clone());
    set(&o, "authorKey", metainfo::hex(&post.author_key));
    set(&o, "sequence", post.sequence as f64);
    set(&o, "text", post.text.clone());
    set(&o, "infohash", metainfo::hex(&info.infohash));
    set(&o, "info", Uint8Array::from(&post.media.info[..]));
    let files: Array = post
        .media
        .files
        .iter()
        .map(|f| {
            let e = Object::new();
            set(&e, "path", f.path.clone());
            set(&e, "role", f.role.clone());
            set(&e, "mimeType", f.mime_type.clone());
            set(&e, "codecs", f.codecs.clone());
            set(&e, "width", f.width);
            set(&e, "height", f.height);
            set(&e, "durationMs", f.duration_ms as f64);
            JsValue::from(e)
        })
        .collect();
    set(&o, "files", files);
    Ok(o.into())
}

#[wasm_bindgen]
pub struct Swarm {
    t: Torrent,
}

#[wasm_bindgen]
impl Swarm {
    /// From `.torrent` bytes (with or without piece layers) or, when
    /// `info_only`, a bare info dictionary. `have` is a stored BEP 3 bitfield.
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8], info_only: bool, have: Option<Vec<u8>>, streaming: bool, seed: f64, peer_id: &[u8]) -> Result<Swarm, JsError> {
        let meta = if info_only { Metainfo::from_info(Info::parse(bytes)?) } else { Metainfo::parse(bytes)? };
        let n = meta.info.total_pieces() as usize;
        // An empty `have` (zero bytes) means every piece: the publisher's own files.
        let have = match have {
            Some(b) if b.is_empty() => Bitfield::full(n),
            Some(b) => Bitfield::from_wire(&b, n).unwrap_or_else(|| Bitfield::new(n)),
            None => Bitfield::new(n),
        };
        let peer_id: [u8; 20] = peer_id.try_into().map_err(|_| JsError::new("peer id must be 20 bytes"))?;
        let config = Config {
            peer_id,
            fetch: if streaming { Fetch::Streaming } else { Fetch::Everything },
            seed: seed as u64,
            upload_slots: 8,
            extensions: vec!["hm_signal".into(), "hm_dht".into()],
            ..Config::default()
        };
        Ok(Swarm { t: Torrent::new(meta, have, config) })
    }

    /// The publisher's own files back every piece: mark them all verified.
    #[wasm_bindgen(js_name = haveEverything)]
    pub fn have_everything(&mut self, now: f64) {
        self.t.have_everything(now as u64);
    }

    /// Pieces replicated in the background while streaming; 0 when storage is bounded.
    #[wasm_bindgen(js_name = setReplicate)]
    pub fn set_replicate(&mut self, pieces: u32) {
        self.t.set_replicate(pieces as usize);
    }

    /// The piece's bytes were evicted from bounded storage: fetch it again when wanted.
    #[wasm_bindgen(js_name = forgetPiece)]
    pub fn forget_piece(&mut self, now: f64, piece: u32) {
        self.t.forget_piece(now as u64, piece);
    }

    pub fn infohash(&self) -> String {
        metainfo::hex(&self.t.meta().info.infohash)
    }
    pub fn name(&self) -> String {
        self.t.meta().info.name.clone()
    }
    #[wasm_bindgen(js_name = pieceLength)]
    pub fn piece_length(&self) -> f64 {
        self.t.meta().info.piece_len as f64
    }
    #[wasm_bindgen(js_name = pieceCount)]
    pub fn piece_count(&self) -> u32 {
        self.t.meta().info.total_pieces()
    }
    /// `[{path, length, firstPiece, pieces}]`.
    pub fn files(&self) -> Array {
        self.t
            .meta()
            .info
            .files
            .iter()
            .map(|f| {
                let o = Object::new();
                set(&o, "path", f.path_string());
                set(&o, "length", f.len as f64);
                set(&o, "firstPiece", f.first_piece);
                set(&o, "pieces", f.pieces);
                JsValue::from(o)
            })
            .collect()
    }
    #[wasm_bindgen(js_name = urlList)]
    pub fn url_list(&self) -> Array {
        self.t.meta().url_list.iter().map(|u| JsValue::from_str(u)).collect()
    }
    /// The `.torrent` with every piece layer learned so far.
    #[wasm_bindgen(js_name = torrentBytes)]
    pub fn torrent_bytes(&self) -> Vec<u8> {
        self.t.meta().to_torrent()
    }
    pub fn bitfield(&self) -> Vec<u8> {
        self.t.have().to_wire()
    }
    #[wasm_bindgen(js_name = havePiece)]
    pub fn have_piece(&self, piece: u32) -> bool {
        self.t.have_piece(piece)
    }
    #[wasm_bindgen(js_name = haveCount)]
    pub fn have_count(&self) -> u32 {
        self.t.have().count() as u32
    }
    pub fn complete(&self) -> bool {
        self.t.complete()
    }
    #[wasm_bindgen(js_name = verifiedRun)]
    pub fn verified_run(&self, file: usize, start: f64) -> f64 {
        self.t.verified_run(file, start as u64) as f64
    }
    #[wasm_bindgen(js_name = setStreaming)]
    pub fn set_streaming(&mut self, streaming: bool) {
        self.t.set_fetch(if streaming { Fetch::Streaming } else { Fetch::Everything });
    }

    #[wasm_bindgen(js_name = addWebSeed)]
    pub fn add_web_seed(&mut self, now: f64) -> usize {
        self.t.add_web_seed(now as u64)
    }
    #[wasm_bindgen(js_name = webSeedData)]
    pub fn web_seed_data(&mut self, now: f64, id: f64, data: &[u8]) {
        self.t.web_seed_data(now as u64, id as u64, data);
    }
    #[wasm_bindgen(js_name = webSeedDone)]
    pub fn web_seed_done(&mut self, now: f64, id: f64, ok: bool) {
        self.t.web_seed_done(now as u64, id as u64, ok);
    }

    #[wasm_bindgen(js_name = setByterate)]
    pub fn set_byterate(&mut self, file: usize, bytes_per_sec: f64) {
        self.t.set_byterate(file, bytes_per_sec as u64);
    }
    #[wasm_bindgen(js_name = openStream)]
    pub fn open_stream(&mut self, now: f64, id: f64, file: usize, offset: f64) {
        self.t.open_stream(now as u64, id as u64, file, offset as u64);
    }
    #[wasm_bindgen(js_name = advanceStream)]
    pub fn advance_stream(&mut self, now: f64, id: f64, offset: f64) {
        self.t.advance_stream(now as u64, id as u64, offset as u64);
    }
    #[wasm_bindgen(js_name = closeStream)]
    pub fn close_stream(&mut self, now: f64, id: f64) {
        self.t.close_stream(now as u64, id as u64);
    }
    #[wasm_bindgen(js_name = setPlayhead)]
    pub fn set_playhead(&mut self, now: f64, file: usize, offset: f64) {
        self.t.set_playhead(now as u64, file, offset as u64);
    }
    pub fn tick(&mut self, now: f64) {
        self.t.tick(now as u64);
    }

    /// `server`: a seeder viewers should spare (asked only for what no
    /// viewer offers and for urgent deadlines).
    #[wasm_bindgen(js_name = addPeer)]
    pub fn add_peer(&mut self, now: f64, server: bool) -> f64 {
        self.t.add_peer_as(now as u64, server).0 as f64
    }
    #[wasm_bindgen(js_name = peerData)]
    pub fn peer_data(&mut self, now: f64, peer: f64, data: &[u8]) {
        self.t.peer_data(now as u64, PeerId(peer as u64), data);
    }
    #[wasm_bindgen(js_name = peerClosed)]
    pub fn peer_closed(&mut self, now: f64, peer: f64) {
        self.t.peer_closed(now as u64, PeerId(peer as u64));
    }
    #[wasm_bindgen(js_name = blockRead)]
    pub fn block_read(&mut self, now: f64, peer: f64, piece: u32, begin: u32, data: &[u8]) {
        self.t.block_read(now as u64, PeerId(peer as u64), piece, begin, data);
    }
    #[wasm_bindgen(js_name = setPeerBlocked)]
    pub fn set_peer_blocked(&mut self, now: f64, peer: f64, blocked: bool) {
        self.t.set_peer_blocked(now as u64, PeerId(peer as u64), blocked);
    }
    #[wasm_bindgen(js_name = sendExtension)]
    pub fn send_extension(&mut self, now: f64, peer: f64, name: &str, payload: &[u8]) -> bool {
        self.t.send_extension(now as u64, PeerId(peer as u64), name, payload)
    }
    /// `[{id, downloaded, uploaded, seed, pieces}]`.
    #[wasm_bindgen(js_name = peerStats)]
    pub fn peer_stats(&self) -> Array {
        self.t
            .peer_stats()
            .into_iter()
            .map(|s| {
                let o = Object::new();
                set(&o, "id", s.id.0 as f64);
                set(&o, "downloaded", s.downloaded as f64);
                set(&o, "uploaded", s.uploaded as f64);
                set(&o, "seed", s.seed);
                set(&o, "pieces", s.pieces as u32);
                JsValue::from(o)
            })
            .collect()
    }

    /// The next event as `{type, ...}`, or `undefined`.
    pub fn poll(&mut self) -> JsValue {
        let Some(ev) = self.t.poll() else { return JsValue::UNDEFINED };
        let o = Object::new();
        match ev {
            Event::Send { peer, data } => {
                set(&o, "type", "send");
                set(&o, "peer", peer.0 as f64);
                set(&o, "data", Uint8Array::from(&data[..]));
            }
            Event::Close { peer, reason } => {
                set(&o, "type", "close");
                set(&o, "peer", peer.0 as f64);
                set(&o, "reason", reason);
            }
            Event::Read { peer, piece, begin, len } => {
                set(&o, "type", "read");
                set(&o, "peer", peer.0 as f64);
                set(&o, "piece", piece);
                set(&o, "begin", begin);
                set(&o, "length", len);
            }
            Event::PieceVerified { piece, file, offset, data, source: s } => {
                set(&o, "type", "piece");
                set(&o, "piece", piece);
                set(&o, "file", file as u32);
                set(&o, "offset", offset as f64);
                set(&o, "data", Uint8Array::from(&data[..]));
                set(&o, "source", source(s));
            }
            Event::HashFailed { piece, source: s } => {
                set(&o, "type", "hashFailed");
                set(&o, "piece", piece);
                set(&o, "source", source(s));
            }
            Event::HttpGet { id, seed, file, start, end } => {
                set(&o, "type", "httpGet");
                set(&o, "id", id as f64);
                set(&o, "seed", seed as u32);
                set(&o, "file", file as u32);
                set(&o, "start", start as f64);
                set(&o, "end", end as f64);
            }
            Event::HttpCancel { id } => {
                set(&o, "type", "httpCancel");
                set(&o, "id", id as f64);
            }
            Event::PeerReady { peer, extensions, peer_id } => {
                set(&o, "type", "peerReady");
                set(&o, "peer", peer.0 as f64);
                set(&o, "extensions", extensions.into_iter().map(|e| JsValue::from_str(&e)).collect::<Array>());
                set(&o, "peerId", Uint8Array::from(&peer_id[..]));
            }
            Event::Extension { peer, name, payload } => {
                set(&o, "type", "extension");
                set(&o, "peer", peer.0 as f64);
                set(&o, "name", name);
                set(&o, "payload", Uint8Array::from(&payload[..]));
            }
            Event::Complete => set(&o, "type", "complete"),
            Event::PeerSeed { peer } => {
                set(&o, "type", "peerSeed");
                set(&o, "peer", peer.0 as f64);
            }
        }
        o.into()
    }
}
