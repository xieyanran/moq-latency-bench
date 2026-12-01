# moq-latency-bench

Frame-level latency of Media over QUIC (IETF MoQT, draft-18) on impaired links. The question is how to map live video onto QUIC streams: one stream per group of pictures (GOP), or one stream per frame. The two are compared on the same four network conditions, both when a viewer joins a live track and once it has caught up.

The relay and the MoQT library come from [cloudflare/moq-rs](https://github.com/cloudflare/moq-rs), pinned to commit `f9d1880` and used unmodified. The probes, the impairment proxy, the experiment runner and the analysis are in this repository.

## Setup

```
probe-pub ──QUIC──▶ moq-relay-ietf ──QUIC──▶ impair ──QUIC──▶ probe-sub
 (30 fps,            (Cloudflare,             (loss, rate      (logs when each
  GOP = 30)           unmodified)              limit, delay)    frame arrives)
```

| Component | What it does | Source |
|---|---|---|
| `probe-pub` | Publishes a synthetic video track: 30 fps, one MoQT group per 30-frame GOP, 30 KB key frames and 2.5 KB delta frames (about 0.82 Mbit/s). Each frame carries its send timestamp. Logs every frame sent. | this repo, `src/bin/probe_pub.rs` |
| `probe-sub` | Subscribes through the proxy, reads every subgroup on its own task, logs when each frame has fully arrived. | this repo, `src/bin/probe_sub.rs` |
| `impair` | Userspace UDP proxy on the relay-to-subscriber link: seeded random loss, a rate limiter with a 100 KB drop-tail queue, a fixed one-way delay. Written because `tc netem` is not available on macOS. Unit-tested. | this repo, `src/bin/impair.rs` |
| `moq-relay-ietf`, `moq-transport`, `moq-native-ietf` | MoQT relay, protocol library, QUIC/TLS setup | cloudflare/moq-rs @ `f9d1880` |
| `conditions.conf` | The four network conditions | taken from [harlequix/moq-timeout-experiments](https://github.com/harlequix/moq-timeout-experiments) |

The two mappings:

- **stream per group**: the GOP is one subgroup, so one QUIC stream. This is what moq-pub does with fMP4. Frames arrive in order, and a lost packet holds back the rest of the GOP.
- **stream per frame**: every frame is its own subgroup and QUIC stream. A loss only delays the frame it hit, but frames can arrive out of order.

All subgroups use the same publisher priority (0). The relay passes that priority to the QUIC stream.

## Method

Each run starts a fresh relay, the proxy, the publisher and then the subscriber, which records for 30 s. Every condition and mapping was run 3 times (24 runs, seeds 1 to 3 for the loss pattern, the same seeds for both mappings).

| Condition | One-way delay | Loss | Rate limit |
|---|---|---|---|
| baseline | 50 ms | 0 % | none |
| lossy | 50 ms | 2 % | none |
| congested | 50 ms | 0 % | 1 Mbit/s |
| severe | 50 ms | 2 % | 1 Mbit/s |

Latency is measured two ways:

- **arrival latency**: from the send time to the full receipt of that frame.
- **decodable latency**: until that frame and every earlier frame of its GOP have arrived, which is when a decoder could show it. With one stream per GOP the two are equal. With one stream per frame, decodable latency is the one that matters, because a delta frame that arrives before its key frame cannot be used yet.

Two phases are reported separately. The **join phase** is what a viewer sees right after subscribing, when the relay replays part of the track from its cache. The **steady state** covers frames sent from 10 s after the first frame until 3 s before the subscriber stopped.

## Results

Mean over 3 repeats, min to max in brackets. Full tables: [`results/summary.md`](results/summary.md).

### Joining a live track

| Condition | Stream per | First key frame after | Its staleness | Decodable within 200 ms after |
|---|---|---|---|---|
| baseline | group | 0 ms | 1191 ms | 15 ms |
| baseline | frame | 11 ms | 165 ms | 11 ms |
| congested | group | 0 ms | 1507 ms | **7621 ms** (7585–7663) |
| congested | frame | 381 ms | 594 ms | **901 ms** (883–926) |
| severe | group | 0 ms | 1743 ms | **8360 ms** (7679–8781) |
| severe | frame | 570 ms | 778 ms | **918 ms** (903–928) |

![Join phase, congested](results/join_congested.png)

### Steady state (decodable latency)

| Condition | Stream per | p50 | p95 | p99 | On time (≤ 200 ms) | Key frame p50 | Arrival p95 |
|---|---|---|---|---|---|---|---|
| baseline | group | 53 ms | 53 ms | 54 ms | 100 % | 53 ms | 53 ms |
| baseline | frame | 53 ms | 54 ms | 55 ms | 100 % | 53 ms | 54 ms |
| lossy | group | 53 ms | 113 ms | 139 ms | 100 % | 54 ms | 113 ms |
| lossy | frame | 53 ms | 110 ms | 115 ms | 100 % | 54 ms | 110 ms |
| congested | group | 133 ms | 304 ms | 364 ms | 66.5 % | 307 ms | 304 ms |
| congested | frame | 134 ms | 357 ms | 426 ms | 66.3 % | 365 ms | 307 ms |
| severe | group | 157 ms | 367 ms | 430 ms | 61.3 % | 312 ms | 367 ms |
| severe | frame | 160 ms | 467 ms | 644 ms | 59.6 % | 432 ms | 335 ms |

Every frame was delivered in every run: QUIC retransmitted all lost packets, so loss shows up as latency.

![Steady-state CDF](results/latency_cdf.png)

## Findings

1. **The relay adds about 3 ms.** On the baseline link both mappings deliver frames 53 ms after sending, against a 50 ms link delay.

2. **The mappings differ most when a viewer joins.** With one stream per GOP, the relay replays the current GOP from its key frame, so the first picture arrives at once but is 1.2 to 1.7 s behind live. On a 1 Mbit/s link carrying 0.82 Mbit/s of video, only about 0.15 Mbit/s is left to work off that backlog, and the viewer took 7.6 to 8.4 s to get within 200 ms of live. With one stream per frame, the relay only replays the last few frames, the viewer waits 0.4 to 0.6 s for the next key frame, and it is within 200 ms of live after about 0.9 s.

3. **With loss alone, one stream per frame trims the tail.** At 2 % loss and no rate limit, p99 fell from 139 ms to 115 ms. A retransmission on a GOP stream holds back the frames behind it; on per-frame streams it only delays one frame.

4. **At the bandwidth limit, one stream per frame makes the tail worse.** In the severe condition p99 rose from 430 ms to 644 ms and key frames took 432 ms instead of 312 ms. All streams have the same priority, so the 30 KB key frame shares the link with the streams of the frames after it, and those frames cannot be decoded until the key frame has arrived. Arrival latency hides this: by arrival p95, one stream per frame looks better (335 ms vs 367 ms). Measuring only arrival latency would have pointed to the wrong mapping.

5. **One stream per frame costs about 16 % more packets** on the baseline link (4139 vs 3565 per run), from per-stream headers and smaller packets.

In short: one stream per frame joins much faster and handles random loss slightly better, but without priorities it delays key frames when bandwidth is short. Giving the key frame, or earlier frames of a GOP, a higher priority is the obvious next experiment.

## Limitations

- Everything runs on one Mac over loopback. Publisher and subscriber share a clock, which makes the latency exact, but CPU scheduling and timer resolution (about 1 ms) add noise.
- The impairment proxy is a small userspace shaper, not `tc netem` with HTB. Rate limiting and queueing are modelled, not taken from a kernel qdisc. Its unit tests check spacing, tail drop and loss rate.
- Frames are synthetic and constant in size, not the output of a real encoder. Key frames at 12x the delta size are a simplification.
- One subscriber, one relay, 3 repeats per cell, 30 s per run.
- Loss is random (Bernoulli). Bursty loss would likely hurt the per-GOP mapping more.

## Next steps

- Set subgroup priorities so key frames and earlier frames go first, and rerun the severe condition.
- Publish real video (FFmpeg fMP4 through `moq-pub`) instead of synthetic frames.
- Cross-check the proxy against `tc netem` in a Linux container, as in the delivery-timeout study.
- Several subscribers on different links behind one relay.

## Reproduce

Requires Rust 1.85 or newer (for the edition 2024 dependencies), OpenSSL, and Python with pandas and matplotlib.

```bash
scripts/setup.sh            # build probes, install the pinned relay into .tools/, make a localhost cert
scripts/run-matrix.sh       # 24 runs, about 15 minutes
python scripts/analyze.py   # writes results/summary.md and the plots
cargo test --release        # unit tests for the frame header and the impairment proxy
```

Smaller runs: `DURATION=10 REPEATS=1 CONDITIONS="severe" scripts/run-matrix.sh`.

Raw logs per run are in `results/<condition>/<mapping>/r<k>/`: `sent.csv` and `recv.csv` (one row per frame), `impair.json` (proxy counters).

## License

MIT for the code in this repository. cloudflare/moq-rs is MIT OR Apache-2.0. The network conditions follow harlequix/moq-timeout-experiments (MIT).
