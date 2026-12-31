# Measurements

Numbers from the Orange Pi 3 LTS (4× Cortex-A53 @ 1.8 GHz, 1.9 GB RAM,
Ubuntu 22.04, glibc 2.35) that tayama runs on.

After dependency and allocation slimming (M4), tayama uses **9–11 MB RSS idle**
and **~15 MB RSS / ~2.8% of one core while playing** YouTube Music audio with
**0.46–0.62 s track gaps** — **over 20× less memory at idle** than the
235 MB Node.js + Lavalink stack it replaced (~220 MB freed).

M1–M3 below are kept as historical runs from the first prototype before search,
the panel and M4 slimming existed.

---

## Baseline — the stack being replaced

Measured 2026-10-20 ~23:05 EEST, idle (nobody playing).

| Container | RSS | CPU |
|---|---|---|
| Bot (Node, discord.js) | 31 MB | 0.01 % |
| Lavalink (Java) | 204 MB | 0.12 % |
| **total** | **235 MB** | ~0.13 % |

## The first build

- `serenity 0.12.5` (gateway) + `songbird 0.6.1` (voice, DAVE via `davey`).
- libopus vendored through `opus2/bundled` — no system libopus, no ffmpeg, no Java, no Node.
- YouTube Music resolved through the **VISIONOS `player`** endpoint (the approach from
  `ytmusic-rs`, as used in refryt):
  one HTTPS request, direct stream URLs, no cipher/`n`/PO-token work.
- Those URLs are throttled in a single GET, so they are re-served by a **local range
  proxy** that reads upstream in 1 MiB ranges.
- Cross-built on the x86_64 desktop with `cross`; artifact is 15 MB,
  `ELF 64-bit ... ARM aarch64`, highest glibc symbol `GLIBC_2.18`.
- 12 unit tests (URL shapes, video-id extraction, range parsing) pass.

## M1 — voice + Opus passthrough (local file)

2026-10-20 20:53:56–20:54:20 UTC, in a test voice channel.

| Metric | Result |
|---|---|
| Gateway connect | OK |
| Voice crypto | negotiated `Aes256Gcm` (`aead_aes256_gcm_rtpsize`) |
| Codec path | symphonia OGG demuxer → Opus passthrough |
| Playback | 20 s track ran to the end, `End` fired, queue drained |
| RSS while playing | **11–12 MB** |
| CPU while playing | **1.4–2.0 % of one core** |

## M2 — YouTube Music resolve + proxy

**Desktop probe** (x86_64, `cargo run --example resolve_probe`):

| Step | Result |
|---|---|
| VISIONOS `player` resolve | **419 ms**, one HTTPS request |
| Stream | `audio/webm`, 3 433 755 bytes |
| Proxy range read | `206 Partial Content`, 65 536 bytes, EBML header `1a45dfa3` |

**On the Pi** (Tayama, 2026-10-20 21:13 UTC):

| Metric | Result |
|---|---|
| Resolve after join | **~0.3 s** |
| Decoder | symphonia WebM demuxer → Opus passthrough, no ffmpeg |
| `Playable` after enqueue | 0.34 s |
| RSS while streaming | **17–18 MB** |
| CPU while streaming | **2.0–3.2 % of one core** |
| Proxy/upstream errors (2 min) | **0** |

**Audio confirmed by ear**: the track was clearly audible in the channel.

## M3 — 11-minute continuous run

2026-10-20 21:16:45–21:27:44 UTC, four queued tracks, three transitions.

| Metric | Result |
|---|---|
| Tracks completed | 3 full tracks, 4th started |
| Track gap (End → next `Playable`) | **0.29 s / 0.30 s / 0.32 s** |
| RSS over the run | 16 → 17 → 19 → 20 → 21 → 20 MB (plateau ~20–21) |
| CPU | 1.8–4.6 %, roughly 2.7 % average |
| Errors / warnings in 11 min | **0** |
| Exit | clean, `TAYAMA_SECONDS` elapsed |

### Memory trend

```
21:16  16 MB   track 1 start
21:17  17 MB
21:18  17 MB
21:19  17 MB
21:20  19 MB   track 2 start
21:21  19 MB
21:22  20 MB
21:23  20 MB
21:24  21 MB   track 3 start
21:25  21 MB
21:26  21 MB
21:27  20 MB   track 4, then exit
```

The step at each transition is the un-reclaimed proxy listener plus fresh decode
buffers, but it plateaus around 20–21 MB rather than growing linearly — so it is
allocator retention, not an unbounded leak. Worth reclaiming per-track in the real
bot, but not a blocker.

---

## M4 — dependency and allocation slimming

2026-10-22, same Pi. Two identical 600 s runs, three YouTube tracks queued at
start (`TAYAMA_SECONDS=600`): before at 21:41–21:51 UTC, after at 22:21–22:31 UTC.
Both played all three tracks with no warnings or errors.

| Metric | Before | After |
|---|---|---|
| aarch64 binary (stripped) | 19.3 MiB / 20,234,096 B | **12.9 MiB / 13,538,368 B** (14.6 MiB / 15,352,896 B with unwinding restored, see below) |
| `Cargo.lock` packages | 491 | **448** |
| `cargo tree` lines | 1086 | **959** |
| RSS over the run | 22.6 MB avg / 24 MB max | **14.8 MB avg / 15 MB max** |
| CPU over the run | 2.81 % avg | 2.79 % avg |
| Track gap (`End` → `Playable`) | 0.70 s / 0.86 s | **0.46 s / 0.62 s** |
| Idle service RSS | ~13 MB | **~9–11 MB** |

Live probe latency on the desktop, same queries:

| Probe | Before | After |
|---|---|---|
| `search_probe "hana ni natte"` | 949 ms | **485 ms** |
| `radio_probe voAu0YRWUNE` | 1121 ms | **734 ms** |
| `playlist_probe` album (`OLAK5uy_…`) | 698 ms | **225 ms** |
| `playlist_probe` playlist (`PL…`) | 1491 ms | **652 ms** |
| `spotify_probe` track | 394 ms | 447 ms (network variance) |

Search, radio, album and playlist results matched the pre-change output (top hits,
album title and track count, playlist title/count/50 tracks).

What changed:

- **One HTTP client and TLS stack.** `ytmapi-rs` and the aliased `reqwest 0.13`
  are gone; `src/ytmusic.rs` makes the WEB_REMIX `search`, `next` and `browse`
  calls itself over `resolve.rs`'s shared client. The old library downloaded the
  YouTube Music homepage to bootstrap on *every* lookup. `aws-lc-rs` disappeared
  with it, so the forced `rustls` provider install is gone too.
- **Settings and playlists are parsed once** instead of on every message, command,
  click and 30 s idle check.
- **The proxy streams each upstream chunk** as it arrives instead of buffering a
  whole 1 MiB range before writing.
- **`MALLOC_ARENA_MAX=2`** in the unit and **fat LTO** in the release profile.
- `panic = "abort"` was tried and then reverted. Under abort, one user-triggerable
  panic (an overflowing `seek`, since fixed, or a decoder panic on an uploaded
  file) killed the whole process and every queue. Unwinding keeps the panic inside
  that event or that guild's mixer. The cost is +1.8 MB on disk (13,550,656 →
  15,352,896 B, same commit); the unwind tables are not loaded into memory unless
  a panic happens.

---

## What this proves

- A Rust bot is viable on this Pi: **voice, DAVE, YouTube Music playback**, all working.
- The heavyweight part of the old stack (Lavalink's 204 MB JVM) is buying YouTube
  extraction, and the VISIONOS endpoint plus a 150-line range proxy covers that case
  for a music bot.
- The saving is real and large: **~220 MB** freed at idle (235 MB down to
  9–11 MB idle / ~15 MB playing), which the Pi needs — it was running 545 MB
  into swap with the old stack.

## Historical gaps after M3 (since addressed)

These were the open items right after the initial M3 prototype; search,
proxy cleanup, URL re-resolution, permissions, multi-guild settings and
Docker/systemd deployment have all been implemented since.

| Gap | Impact |
|---|---|
| No search — `/play` needs a URL | Text queries and text-channel requests need an Innertube search call |
| Proxy listeners accumulate per track | Plateaued at ~1 MB/track in testing; reclaim on `End` |
| No re-resolve if a stream URL expires mid-track | URLs last ~6 h; irrelevant for normal tracks |
| Single guild, single voice channel tested | Multi-guild state exists but is untested |
| No queue persistence, no permissions, no web panel | Out of scope for the first build |
| `nohup` under root | Needs a proper systemd unit for production |

## Reproduce

```bash
cargo test
cargo run --example resolve_probe -- "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
scripts/cross-build.sh            # aarch64 build (cross or zigbuild)
scripts/run-tayama.sh 600         # a bounded run on the Pi with STATS logging
```
