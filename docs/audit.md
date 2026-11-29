# Production audit

An audit of harbor-media and its Polycentric changes for correctness, security, resource bounds and unfinished work, with the fixes made and how each was proven. Findings are ranked by severity. "Proven" names the check that fails without the fix and passes with it, or the milestone check that exercises it.

## Fixed

### Critical: remote resource exhaustion

| # | Finding | Fix | Proven |
|---|---|---|---|
| 1 | An info dictionary (it travels in any post) could claim up to 2^32 pieces. Every viewer and pinning node then allocates per piece: 4 bytes in the picker, 64 bytes of Merkle layers, a bit per remote peer. A 1 MiB post made each reader allocate hundreds of GB. | `Info::parse` refuses more than 2^20 pieces (256 GiB at 256 KiB pieces; the bitfield fits one wire message). | `metainfo::refuses_torrents_with_more_pieces_than_peers_should_track` |
| 2 | A 48-byte BEP 52 hash request could ask for 2^20 hashes: a 32 MiB reply queued per request, unbounded in count. The reply also exceeded our own 512 KiB message limit, so honest peers dropped it. | Requests are capped at 8192 hashes (256 KiB reply). | `merkle::hash_requests_are_bounded` |
| 3 | Bytes queued to a peer that stops reading grew without bound (hash replies, haves and protocol messages keep coming while uploads pause). | A connection whose queue passes 16 MiB is closed, and its writer abandons the pending write. | `hm-net/tests/limits.rs`: fails with the cap raised, passes with it |
| 4 | Transports handed received bytes to the node task through an unbounded channel: a fast sender outran the single node task. | Each connection's reader waits while the node is more than 1 MiB behind on it (TCP, uTP and WebRTC data channels). | `scripts/hm test native`, D2, D5 |
| 5 | TCP and uTP accepted unlimited connections; a torrent took unlimited peers (its availability counters are `u16`). | 2048 incoming connections, 16 per address, 400 peers per torrent. | `limits.rs::incoming_connections_are_capped_per_address` |
| 6 | Pinning enforced only a per-identity quota. Identities are free, so any number of them could fill a node's disk. | `--capacity` (default: free space plus pinned media already stored, less 1 GiB) bounds all pinned bytes; posts over quota or capacity are retried on later polls. | D4 (pins within both limits) |

### High: abuse of the swarm's relays

| # | Finding | Fix | Proven |
|---|---|---|---|
| 7 | `hm_signal` relayed any number of offers from a browser to any other browser, each making the target create an RTCPeerConnection, and relayed answers from anyone. | 40 relayed messages per browser in a burst, then 4 per second; an answer is relayed only to a browser that sent an offer to its sender. The browser also accepts an answer only from the token it offered to. | `signal::tests` (unit), D3 |
| 8 | Each `hm_dht` request made the node run a full DHT lookup in a new task: browsers could drive unbounded lookups against the public DHT. | 30 requests per connection per minute, 8 lookups at once, results cached for 60 s. | D5 |
| 9 | Every torrent was announced to the DHT every 30 s, one after another, with each dial awaited in the loop. | Announces every 15 minutes per torrent, peer lookups every 2 minutes for incomplete torrents, dials spawned. | D5 |

### High: product behavior

| # | Finding | Fix | Proven |
|---|---|---|---|
| 10 | A post deleted by its author, or removed by the server's operator, kept being seeded by that server's node forever. | Nodes check pinned posts against their server every `--recheck-secs` (default 600) and unpin, delete the files and drop the index row of posts the server no longer serves. The identity tool gained `delete <sequence>`. | D4: after the author deletes the post on server A, node A unpins it, node B keeps it, and a browser plays it from node B |
| 11 | A hash request a peer ignored or rejected was never sent again: pieces fetched from other sources waited on it forever. The shortest-queue choice made choking peers the likeliest target. | Unanswered requests expire after 15 s; rejections, invalid replies and departures retry at once; peers that miss are asked last. | `swarm::a_peer_that_never_answers_hash_requests_does_not_stall_verification`: fails without the expiry |
| 12 | When the tab owning connections closed while the player's range waited on it, the player hung forever (Chrome stayed at readyState 0). | The service worker notices the closed window and resumes the range on the next owner from the byte already delivered, inside the same response. | D1 "a range waiting in the owner tab moves to the next owner": fails in Chrome with the old worker |
| 13 | Without OPFS (Safari and WebKit private sessions, Firefox private windows) every piece write failed and playback broke. | The owner probes OPFS; without it pieces live in memory (256 MiB, least recently used out). An evicted piece is forgotten by its swarm (`Torrent::forget_piece`, `Picker::unhave`) and fetched again if wanted; background replication is off. | D1 "plays and seeks with no OPFS" in a WebKit ephemeral session; `picker::an_evicted_piece_rejoins_its_availability_bucket` |
| 14 | Publishing worked only from the tab that owned connections. | Other tabs ask the owner over the BroadcastChannel to hash and seed their files; requests are resent to the next owner, which takes over seeding from the files. | D7 now publishes from a second tab and checks the first tab seeds |
| 15 | The browser's connection budget counted RTCPeerConnections ever created: a long-lived Harbor tab lost peer-to-peer after 400 sessions. | The budget counts open connections. | D3 |
| 16 | The node served `.torrent` files `immutable` for a year before it knew their piece layers, so caches kept the copy without them. | `immutable` only once every piece layer is known; `no-cache` before. | D4 |
| 17 | Pinning read only the newest 100 posts every 2 s, and a post refused for quota was never tried again. | The feed is paged back while every post on a page is new (up to 10 pages per poll); refused posts are retried. | D4 |

### Medium and low

| # | Finding | Fix |
|---|---|---|
| 18 | `node.key` (the node's Ed25519 private key, which also fixes its DTLS fingerprint) was written world-readable, and a damaged key was silently replaced, changing the node's identity. | Written `0600` with `create_new`; existing keys are set to `0600`; a damaged key is an error. |
| 19 | The `--upstream` proxy forwarded hop-by-hop headers both ways and hid the client address. | `Connection`, the headers it names, `Keep-Alive`, `Upgrade`, `Transfer-Encoding` and proxy headers are stripped both ways (`TE: trailers` stays for gRPC); `X-Forwarded-For` is appended. Unit test `hop_by_hop_headers_are_not_forwarded`; D7 runs Harbor through it. |
| 20 | A failed store read for an upload left its read slot taken; eight failures stalled the peer. | The connection is closed. |
| 21 | The browser kept unanswered offers forever. | Dropped when their session ends. |
| 22 | The native loopback endpoint answered any `Host`: a web page could read it through DNS rebinding. | Requests must carry `Host: 127.0.0.1:<port>`; others get 421. `hm-ffi/tests/native.rs` |
| 23 | `scripts/hm`'s exit trap ran under `set -e`: once one started process was already gone (checks kill nodes on purpose), the trap stopped, left the rest running and turned a passing check's exit status into 1. | The trap runs without errexit and keeps the command's status. |
| 25 | Publishing a video whose torrent this browser already had open to watch (the same file is in a post on screen, or the author re-posts it) left that swarm non-seeding, and a node already complete when seeding began was never reported: "Published" did not arrive for that server. | The open swarm takes the picked files and marks every piece verified (`Torrent::have_everything`); `seedTo` reports nodes that are already seeds. `swarm::a_viewer_that_gains_the_files_seeds_every_piece`; D7 in WebKit, whose author sees Chromium's identical post first, failed before and passes. |
| 24 | D2 required every piece fetched after the web seed died to come from node B alone; a piece node A had partly delivered and node B finished is correctly "mixed". | The check allows up to 8 such pieces and requires the rest from node B. |

## Remaining

Ranked; none is fixed in this pass.

1. **Pinning follows a feed ordered by client-claimed `created_at`.** Polycentric's explore feed sorts by the time the author's client put in the signed event. A backdated post lands below posts the node has seen, and paging stops there, so it is not pinned. A feed ordered by the time the server received events (or a subscription to new events) would close this.
2. **No TURN.** Browser-to-browser connections use host candidates and the nodes' STUN. Two viewers behind symmetric NATs cannot connect and both fall back to servers (correct, but servers carry that load).
3. **Viewer addresses are visible to other viewers.** Inherent to WebRTC between browsers. Harbor should let people turn peer-to-peer sharing off (servers only), as metered connections already turn background replication off.
4. **Node side tasks read a lossy broadcast channel** (4096 events). Under sustained load the signaling relay, pinner and DHT task can miss `PeerClosed` and keep stale entries until restart.
5. **The node task writes verified pieces synchronously.** Correct (a piece is stored before any peer can request it) but each write blocks the task; a busy seeder should write on the blocking pool and announce the piece when the write lands.
6. **`seedTo` waits for a node to pin forever**, polling once a second; a node that refuses the post (over quota) leaves the publisher waiting with no error.
7. **Paths differing only in case collide** on case-insensitive filesystems (macOS nodes, iOS). Data stays verified, but one file's bytes overwrite the other's and uploads of it fail verification at peers.
8. **Memory storage is fixed at 256 MiB** and lost on reload.

## Unproven

| Area | State |
|---|---|
| D8 (iOS) | Automated: `scripts/hm check d8` (XCUITest in the iOS 27 simulator) publishes a video from Harbor's development build until "Published" with both nodes holding all 540 pieces, then reinstalls Harbor with nothing stored and checks the post's video plays from the network (its frames keep changing; without pressing Play the same check fails). Not covered: a physical iPhone, seeking, and the release build. The run takes about 12 minutes, most of it Metro bundling Harbor cold. |
| Android | Not built: this Mac has no Android SDK. `hm-ffi` builds for Apple targets only so far. |
| Safari (the app) | `scripts/hm safari <milestone>` drives it through safaridriver; sessions time out while Safari is already running on the test Mac, so these were not run. WebKit (Playwright) passes every check. |
| Firefox | `scripts/hm firefox <milestone>` drives the installed Firefox through geckodriver. On this Mac Firefox 153.0.3 never opens its Marionette port: run directly (headless or not) it spins at 100% CPU in its main event loop and writes nothing to its profile (sampled). Playwright's own Firefox build (1532) is older than Playwright 1.64 expects (1555). |
| Scale | The D6 simulator covers 500 viewers on the real engine; no test runs real NATs, the public DHT or a node under thousands of connections. |
