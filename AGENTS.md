# harbor-media

Peer-to-peer distribution of large media (video, music, other owned files) published on Harbor, the Polycentric client in https://github.com/futo-org/polycentric (`apps/harbor`). A post carries a BitTorrent v2 info dictionary; the bytes travel as a torrent among Polycentric servers' seeders, viewers' browsers and native apps, so media stays available without any one server.

This repository is standalone. It decorates Harbor and is not a fork: the engine, the seeder and the browser package use no Harbor or Polycentric code. Polycentric and Harbor changes live in a fork of that repository on its `harbor-media` branch, cloned beside this one as `../polycentric`.

## What a person experiences

- Posting a 2 GB video feels like posting a photo; the post says "Published" once a server peer's bitfield is complete.
- Play starts about as fast as a normal video site and seeking is instant, on web, iPhone and Android.
- A video deleted by one server still plays from the other servers and from viewers. With every server offline, it still resolves and plays from anyone who has it.
- Viewers share load with each other. Server operators cap storage with a per-identity quota.

## Fixed architecture

- **Format**: BitTorrent v2 only (BEP 52): 16 KiB Merkle leaves, power-of-two pieces, infohash = SHA-256 of the bencoded info dictionary. No v1 or hybrid torrents.
- **`crates/hm-core`**: one sans-IO crate (no sockets, clock or randomness; callers pass milliseconds and seed the picker) used natively, in WASM and in the simulator: bencode, metainfo, Merkle trees, the wire protocol (BEP 3, BEP 10, BEP 52 hash messages), choking, and the picker (deadline window from player range requests and the playhead, file head and tail first, rarest first by availability buckets, endgame, u64-word bitfields).
- **`crates/hm-net`**: native adapter: tokio TCP, uTP (`librqbit-utp`), mainline DHT and BEP 44 (`mainline`), and the WebRTC Direct ICE-lite listener.
- **`crates/hm-wasm` + `web/`**: the browser adapter. The WASM core runs in the one window that owns connections (Web Locks) with WebRTC data channels and `fetch`; pieces live in OPFS. A `<video>` plays `/media/<infohash>/<path>`; the service worker forwards each range request to the owner window and streams verified bytes back, so seeking, controls, Picture-in-Picture and AirPlay are native.
- **Servers are spared**: viewers ask servers (web seeds and native nodes reached over WebRTC Direct) only for window pieces within `server_horizon_ms` of their deadline and for pieces no viewer offers; servers are left out of availability. Nodes answer plain STUN on their WebRTC Direct port, so browsers need no third-party STUN server.
- **Browser transports**: WebRTC Direct to native nodes without signaling; browser-to-browser WebRTC with offers relayed through the `hm_signal` BEP 10 extension by a native node both use; HTTP web seeds (BEP 19) with Range; DHT through the `hm_dht` extension (the browser verifies BEP 44 signatures itself); cached native contacts (ip, UDP port, node key, DTLS fingerprint). One connection per remote node shared by every torrent, at most 30 peers per swarm, at most 400 RTCPeerConnections per page.
- **`crates/hm-node`**: the seeder beside each Polycentric server: TCP, uTP, DHT, WebRTC Direct, the web seed and `.torrent` (with piece layers) under `/media/*`, a compact HTTP tracker, pinning within a per-identity byte quota, and a Postgres index (infohash, event, author, bytes, seed count).
- **Publishing has no upload endpoint**: the author's client builds the torrent, posts the signed Polycentric event carrying the info dictionary, and seeds to its servers' seeders over the normal wire. Data checks itself against the signed Merkle roots. Seeders replicate from each other through the swarm.
- **Polycentric**: one proto addition, `Media { bytes info = 1; repeated MediaFile files = 2; }` with `MediaFile { path, role ("original" | "stream"), mime_type, codecs, width, height, duration_ms }`. One file when the original already plays in browsers (H.264/AAC MP4, MP3, AAC, Opus, FLAC); otherwise Harbor's transcoder adds a stream file. The poster image uses the post's images field.

## Layout

| Path | Owns |
|---|---|
| `crates/hm-core` | The sans-IO engine. Every SHA-256 call is in `merkle.rs`; every Ed25519 call is in `sign.rs`. |
| `crates/hm-net` | Native transports. |
| `crates/hm-node` | The seeder binary. |
| `crates/hm` | The `hm` command: `make`, `publish`, `seed`. |
| `crates/hm-wasm` | wasm-bindgen wrapper of `hm-core` for the browser. |
| `crates/hm-ffi` | The native API for Harbor's apps (uniffi): the native node, publishing until "Published", and the loopback HTTP Range endpoint the platform player reads. |
| `crates/hm-sim` | The deterministic churn simulator (D6); `docs/sim.md` holds its model, results and the tuning they drove. |
| `crates/hm-polycentric` | The subset of Polycentric's v2 protos harbor-media reads and writes (posts carrying `Media`, feed and post requests) and gRPC-web framing. |
| `web/` | Browser package (owner window, service worker, storage worker), demo page and Playwright checks. |
| `scripts/hm` | The command wrapper for building, demos and checks. |

## Commands

| Command | Purpose |
|---|---|
| `scripts/hm test core` | `hm-core` unit tests. |
| `scripts/hm build` | Native binaries, the WASM package and the web bundle. |
| `scripts/hm demo <milestone>` | Run a milestone's demo; prints the URL. |
| `scripts/hm check <milestone>` | Run a milestone's automated check (Playwright in Google Chrome and WebKit; D2 also runs `scripts/libtorrent-interop.py` with Homebrew's `libtorrent-rasterbar` under `python3.15`). |
| `scripts/hm test native` | Every native crate's tests. |
| `scripts/hm record [dir]` | Record the Harbor web demo as one video of three browsers side by side (`web/tests/record.mjs`): a new account posts a 1 GB video and two viewers play it, each pane with a panel drawn by the recorder from `harborMedia.snapshot()`. Writes `harbor-media-demo.mp4` and its log to `dir` (default `$HM_TMP/recording`). |
| `scripts/hm safari <milestone>` / `scripts/hm firefox <milestone>` | D1, D2, D4, D5 or D7 in the Safari app (safaridriver) or the installed Firefox (geckodriver, headless) through `web/tests/webdriver.mjs`. |

D4 runs real Polycentric servers built from the sibling clone `../polycentric` (its `Media` proto change, the identity tool's `post` command and `HARBOR_LISTEN` live there) over a scratch Postgres 18 cluster from Homebrew (`postgresql@18`). The servers get placeholder blob-store settings; media posts carry no blobs. `hm publish` posts through `polycentric-identity` (Polycentric's own event construction and signing) and seeds to each server's node until a `have` completes its bitfield.

D5 runs a private mainline DHT among the nodes (`--dht <addr> --dht-root` on the first, `--dht-bootstrap` on the rest; without these flags a node uses the public bootstrap nodes). An author's BEP 44 item is keyed by their Polycentric Ed25519 key with salt `harbor-media`; its value is one byte string of their newest infohashes (32 bytes each, newest first, at most 25 so it fits BEP 44's 1000 bytes), the form `mainline` signs. Pinning nodes republish their authors' items. Browsers cache native node contacts and resolved posts in IndexedDB and ask a node for BEP 44 items over `hm_dht`, verifying signatures in WASM.

D7 runs Harbor web from the clone (`npx expo start --web`) with `EXPO_PUBLIC_HARBOR_SEED_SERVERS` pointing at two nodes started with `--upstream` (each proxies everything outside `/media/*` to its Polycentric server, whose `HARBOR_SERVER_NAME` is the node's origin, as behind the production reverse proxy). `scripts/hm build` writes Harbor's copy of the browser package to `$HM_TMP/harbor-web` (`/hm-sw.js` and `/hm/*`) and the D7 commands copy it into `apps/harbor/public/`, where it is ignored. Building Harbor's web dependencies needs wasm-bindgen-cli 0.2.130 on `PATH` (installed under `$HM_TMP/../cache/wasm-bindgen-0.2.130`), separate from the 0.2.126 harbor-media uses.

D8: `crates/hm-ffi` is the native API (uniffi). `scripts/hm ios-module` builds it for iOS device and simulator into `HarborMediaFFI.xcframework`, generates its Swift bindings, and installs both into Harbor's local Expo module `apps/harbor/modules/harbor-media/ios/` (ignored build output there). Apps build `hm-net` without its default `webrtc-direct` and `utp` features: `webrtc-rs` (through `nix`) and `librqbit-utp` (through its socket crate) do not build for iOS, so apps reach nodes over TCP. Harbor iOS needs the Polycentric SDK built for iOS first (`npx ubrn build ios --and-generate` in `packages/js/react-native-sdk`), then `expo prebuild -p ios`, `pod install` (with a UTF-8 locale) and `xcodebuild`. `scripts/hm demo d8` runs the servers and Metro (port 8081) for the development build; open it in the simulator with `harbor.dev://expo-development-client/?url=http%3A%2F%2F127.0.0.1%3A8081`. Native Harbor speaks gRPC over HTTP/2 without TLS, so `--upstream` forwards HTTP/2 as HTTP/2 with trailers. This Mac has no Android SDK.

D4 also deletes the post on server A (`polycentric-identity delete`): node A, rechecking every 2 s (`--recheck-secs`), unpins it while node B keeps it and a browser plays it from node B. Nodes bound what they pin per identity (`--quota`) and in all (`--capacity`).

D8's check (`scripts/hm check d8`) rebuilds the iOS module and Harbor's development build into `$HM_TMP/../polycentric/DerivedData`, generates the XCUITest project from `ios-tests/project.yml` (xcodegen) into `$HM_TMP/ios-tests`, boots the `iPhone 17 Pro Max` simulator (`HM_D8_DEVICE`), adds the fixture to its Photos, runs the D8 servers and Metro, and runs `D8/testPublish`, then reinstalls Harbor and runs `D8/testPlayFromNetwork`.

`docs/audit.md` records the production audit: findings by severity, their fixes and proofs, what remains and what is unproven.

Browser checks drive Google Chrome (Playwright's Chromium lacks H.264/AAC) and Playwright's WebKit, each page in its own persistent profile (WebKit offers OPFS only outside ephemeral sessions). Page state for checks comes from `window.harborMedia.snapshot()`, which is synchronous: Playwright's `waitForFunction` does not await async predicates.

Scratch, build output and caches go under `HM_TMP` (`CARGO_TARGET_DIR`, demo data, browser profiles), which `scripts/hm` sets to `~/.cache/harbor-media` unless the environment or an untracked `scripts/hm.local` names another directory. Nothing there is retained.

## Rules

- Commit each finished slice and push it.
- Hashes and signatures exist only where `hash-allowlist` lists their file and reader; `.githooks/pre-commit` runs `scripts/check-hashes.py` (`git config core.hooksPath .githooks`). Copies and transfers of our own data are checked by size and bytes, never by a digest.
- Every component is built in its final form with optimal asymptotic runtime and memory. Browser checks wait on events and state, never fixed sleeps.
- Code ported from Pixel Brite's repositories (WebRTC Direct from `pixelbrite-transport`, the browser side and the service-worker forwarding from `pixelbrite`) is copied and adapted; this repository depends on none of them.

## Milestones

Each ends in a demo (`scripts/hm demo <id>`, one URL) and an automated check (`scripts/hm check <id>`).

- **D1 Web seed playback**: `hm make` writes a v2 `.torrent`; `hm-node` serves the web seed; the demo page plays through the service worker, verifying every piece before the player gets it. Check: Playwright in Chromium and WebKit plays, and a seek plays from the new position.
- **D2 Peer wire**: the browser pulls pieces from `hm-node` over WebRTC Direct. Check: killing the web seed doesn't stop playback; byte-identical downloads both ways against libtorrent 2.x over TCP.
- **D3 Browser swarm**: two browsers trade pieces through `hm_signal`; the page shows each piece's source. Check: the second browser receives most pieces from the first.
- **D4 Polycentric**: `Media` in the proto; two local Polycentric servers, each with an `hm-node`; `hm publish` posts and seeds. Check: both seeders pin and complete, the client sees "Published", playback resolves from the post alone.
- **D5 Censorship resistance**: DHT, BEP 44 (key = the author's Polycentric Ed25519 key, salt `harbor-media`, value = their 25 newest infohashes), uTP and `hm_dht`. Check: with both Polycentric servers stopped, a browser resolves the post's media through a cached native node and plays it.
- **D6 Churn simulator**: 500 peers in one deterministic process on the real core, reporting time to first frame, stalls, availability as seeds leave and connections created per hour; the picker is tuned against it.
- **D7 Harbor web**: publishing (in-browser hashing, then seeding until "Published") and the player in `apps/harbor` on the web.
- **D8 Harbor native**: an Expo module via uniffi with the native core and a loopback HTTP Range endpoint for the native player; publishing and playback on iOS and Android against the D4 setup.

Safari (the app, via Develop → Allow Remote Automation) and Firefox checks run when a host can drive them.
