# harbor-media

Peer-to-peer distribution of large media (video, music, other files) for [Harbor](https://github.com/futo-org/Harbor), the social network built on the Polycentric protocol.

A post carries a BitTorrent v2 info dictionary inside its signed Polycentric event. The bytes travel as a torrent among the seeders that run beside Polycentric servers, viewers' browsers and native apps.

- A person attaches a video to a post in Harbor. Their client hashes it, posts the event and seeds the file to each of their servers' seeders. The post says "Published" once a seeder holds every piece.
- A viewer's `<video>` element plays the post. A service worker turns the player's range requests into piece requests, and every 16 KiB block is checked against the Merkle roots in the signed post before the player receives it.
- Browsers fetch from seeders over WebRTC Direct and HTTP, and from each other over WebRTC, with offers relayed by a seeder both are connected to.
- A post deleted on one server plays from the others. With every Polycentric server offline, a browser finds the author's media through the mainline DHT (BEP 44, signed with the author's Polycentric key).

## Demo

![Three browsers in Harbor: the author and two viewers, each with a panel of piece sources and peers](docs/demo.gif)

An 81-second recording of three browsers in Harbor web ([download the video](https://github.com/jmonster/harbor-media/raw/main/docs/demo.mp4), 4 MB). A new account posts a 1 GB video, which its browser seeds to two servers' seeders. Two more browsers play it and seek, and keep playing after the author's tab closes. The panel under each browser is drawn by the recorder from that page's swarm state: a strip coloring every piece by its source, and the bytes exchanged with each seeder and browser. `scripts/hm record` makes the recording.

## Parts

| Path | What it is |
|---|---|
| `crates/hm-core` | The engine, with no sockets, clock or randomness in it: bencode, BitTorrent v2 metainfo and Merkle trees, the wire protocol, choking, and a piece picker driven by the player's position. It runs natively, as WebAssembly and in the simulator. |
| `crates/hm-net` | Native transports: TCP, uTP, the mainline DHT, and a WebRTC Direct listener. |
| `crates/hm-node` | The seeder that runs beside a Polycentric server: pins the media in that server's posts within a quota, serves it to peers and as a web seed, and indexes it in PostgreSQL. |
| `crates/hm` | The command line: `hm make`, `hm publish`, `hm seed`. |
| `crates/hm-wasm`, `web/` | The browser package: the engine as WebAssembly, WebRTC and `fetch` transports, pieces stored in OPFS, and the service worker. |
| `crates/hm-ffi` | The native API for Harbor's apps (uniffi), with a loopback HTTP Range endpoint for the platform player. |
| `crates/hm-sim` | A deterministic simulator that runs hundreds of viewers on the engine. |

The changes to Harbor and Polycentric are on the [`harbor-media` branch](https://github.com/jmonster/Harbor/tree/harbor-media) of a fork of `futo-org/Harbor` ([compare](https://github.com/futo-org/Harbor/compare/develop...jmonster:Harbor:harbor-media)): one addition to the post proto, the composer and player in Harbor web, and an Expo module for Harbor on iOS.

## Run it

These commands run on macOS with Homebrew. They need Rust 1.95 with the `wasm32-unknown-unknown` target, `wasm-bindgen-cli` 0.2.126, Bun, Node.js, FFmpeg, Google Chrome and `postgresql@18`. The demos from D4 on also need the fork cloned beside this repository as `../polycentric`.

```bash
scripts/hm demo d7
```

This starts PostgreSQL, two Polycentric servers, a seeder beside each, and Harbor web. When it prints `D7: open http://127.0.0.1:8100/`:

1. Open that address, create an identity, attach an H.264 MP4 to a new post and post it. A toast says "Published".
2. Open the same address in two more browser profiles and play the post in each.
3. In any of the browsers' consoles, run `harborMedia.report()`. It prints how many pieces came from other browsers, from seeders and over HTTP, and a table of peers with the bytes exchanged with each.

Other demos, each printing the address to open:

| Command | Shows |
|---|---|
| `scripts/hm demo d3` | Two browsers trading pieces, on a page that colors each piece by its source. |
| `scripts/hm demo d4` | A post published to two servers, then played with both Polycentric servers stopped. |
| `scripts/hm demo d6` | The simulator's report for 500 viewers over one hour. |

Build output, demo data and browser profiles go under `~/.cache/harbor-media`; set `HM_TMP` to use another directory.

## Test

| Command | Runs |
|---|---|
| `scripts/hm test native` | Every native crate's tests. |
| `scripts/hm check d1` … `d7` | That milestone's check in Google Chrome and WebKit through Playwright. `d2` also exchanges files with libtorrent 2.x. |
| `scripts/hm check d8` | Publishing and playback in Harbor's iOS app in the simulator. |

## Documents

- [`AGENTS.md`](AGENTS.md): the architecture, each milestone and how its demo and check are set up.
- [`docs/sim.md`](docs/sim.md): the simulator's model, its results and the tuning they led to.
- [`docs/audit.md`](docs/audit.md): an audit of resource bounds, abuse and unfinished work, with each fix and the test that proves it.

## License

[PolyForm Noncommercial License 1.0.0](LICENSE.md)
