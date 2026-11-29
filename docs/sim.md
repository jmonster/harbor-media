# Churn simulator

`hm-sim` (`crates/hm-sim`) runs hundreds of viewers and a few servers on the real `hm-core` engine in one deterministic process: a virtual clock, a seeded random number generator, ordered maps only, so a run repeats exactly.

## Model

- One 10-minute video at 2.5 Mbit/s (187 MB, 64 KiB pieces), BitTorrent v2 with real Merkle verification.
- Two servers (12.5 MB/s up each) that viewers treat as servers; they leave at minutes 20 and 40.
- 500 viewers arriving uniformly over the hour, each watching an exponentially distributed time (mean 4 minutes), 30% seeking once; uplinks 0.25–2.5 MB/s, downlinks 6.25 MB/s, 10–80 ms latency to the network.
- Each uplink is shared equally among its connections with data queued (processor sharing, as competing TCP/SCTP flows behave); a connection stops being served past 1 MiB queued and resumes below 256 KiB, as `hm-node` does.
- A newcomer connects to every online server and is introduced to the 10 newest online viewers (`hm_signal`), at most 30 peers each.
- The player starts once 2 s are buffered, reads ahead up to 60 s, stalls when the playhead reaches unverified bytes, and reports its playhead to the engine every 250 ms.

## Results (seed 1, 500 viewers, 1 hour)

| Setting | First frame p50 / p95 | Time stalled | Server share of bytes | Pieces available without seeds |
|---|---|---|---|---|
| No background replication | 1.40 s / 3.17 s | 4.5% | 5.2% | 54% |
| Replicate 2 pieces at once | 1.39 s / 3.63 s | 3.0% | 7.3% | 79% |
| Replicate 4 | 1.44 s / 4.01 s | 3.2% | 7.3% | 76% |
| **Replicate 8 (default)** | **1.42 s / 4.14 s** | **2.4%** | **6.7%** | **99%** |
| Replicate 16 | 1.39 s / 4.22 s | 1.5% | 7.2% | 99% |
| Replicate 2, server horizon 4 s | 1.39 s / 3.72 s | 2.1% | 6.8% | 81% |
| Replicate 2, server horizon 12 s | 1.41 s / 3.81 s | 1.5% | 8.1% | 82% |

About 5,400 connections are created per hour. Servers send one copy of what viewers lack and the urgent deadline pieces; viewers send the rest, so the server share stays near 7% however many watch.

## Tuning that came from it

- **Processor-sharing uplinks** in the model: with one FIFO uplink a newcomer's handshake waited seconds behind other peers' data, which real flow-controlled connections do not do.
- **Deadline-aware assignment**: a window piece goes to a peer only if a block requested now would arrive before its deadline (the peer's queue over its measured rate; an unmeasured peer is assumed to sustain the stream's rate).
- **Rates measured every second** rather than every choke round.
- **Background replication while streaming**, 8 pieces at once, rarest first, never asking servers for what viewers hold: availability without seeds rose from 54% to 99%. Off on metered connections (`Config::replicate = 0`).
- **Initial request depth stays at 16 blocks**: 64 halved the median first frame in small runs but raised the p95 and stalls, because new peers' rates are unknown.
- **Server horizon stays at 8 s**: 4 s and 12 s moved stalls and server share in opposite directions within noise of each other.

Run `scripts/hm demo d6` for the default scenario's report and `scripts/hm check d6` for the check, which asserts the default's figures stay within their bounds.
