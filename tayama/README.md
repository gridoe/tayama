# Tayama

Native Rust Discord music bot: one small process that replaces a Node.js bot +
Lavalink (Java) on the Orange Pi.

Playback is resolved through the VISIONOS `player` endpoint and re-served by a
local range proxy, so there is no external service and no ffmpeg. Search, radio
and playlist lookups are hand-written calls to YouTube Music's own API over the
same HTTP client, so the whole bot runs one TLS stack.

A manual pass through every command is in [CHECKLIST.md](CHECKLIST.md).

## What it does

- Connects with `serenity`, joins voice with `songbird` (DAVE-capable).
- Sources: direct HTTP(S) audio URL, YouTube / YouTube Music URLs, YouTube
  Music search (`/play <words>`), and uploaded audio files. `/search` opens a
  picker so a result can be queued without copying a link. A playlist or album link queues
  the whole thing (first 50 tracks); `watch?v=…&list=…` starts at the video and
  continues down the list. Spotify track, album and playlist links are matched
  on YouTube Music, first 50 tracks, no API key.
- `/next <song>` puts something ahead of the queue; `/remove`, `/move` and
  `/skipto` edit it. `/skipto 4` plays the fourth queued track now but keeps the
  ones it skips over. The panel's jump menu drops them by default; `/jumpsongs
  off` makes a jump keep them (like `/skipto`). The setting is per guild and
  remembered across restarts.
- `/seek 1:30` jumps within the current track; `+15` / `-15` move relative to
  where it is now. `/stay` keeps the bot in voice after the channel empties and
  rejoins it after a restart (`/leave` turns stay off).
- `/djrole role:@Role` sets the role and turns DJ mode on; `/djmode` flips the
  restriction without forgetting the role. Administrators always pass, and
  requests/searches stay open to everyone. With DJ mode off the bot behaves as
  before.
- Drop an audio file into the managed channel and it queues, using the filename
  as the title. It is streamed to the data directory in chunks, so a large file
  never sits in memory, and it still plays when queued behind other tracks.
- `/setup` creates a managed `#music` channel whose only message is a pinned panel.
  Everything else in that channel is deleted; the panel is edited in place.
- Panel: previous / play-pause / next, then loop / autoplay / stop, plus a
  queue-jump menu, with the current track, progress bar, album art and `Up Next`.
- Autoplay continues with the YouTube Music radio for the last track once the
  queue runs out, adding up to ten related tracks per refill (one radio request;
  `/stop` ends the session instead of starting the radio). The on/off choice is
  saved, so a restart keeps it.
- `/teardown` undoes it: the panel goes, the channel stops being managed, and
  `delete_channel:true` removes the channel as well.
- `/playlist save name:<name>` keeps the current queue under a name;
  `/playlist play`, `add`, `show`, `list` and `delete` manage it. Playlists are
  per guild, hold up to 200 YouTube tracks, and live in `playlists.json`, so they
  survive restarts.
- Requests can also be typed in the channel: a song name queues the best match,
  `!song name` opens a picker with the top ten results, and
  `skip`, `stop`, `pause`, `resume`, `np`, `queue`, `loop`, `shuffle` act as controls.
  `remove 3`, `move 1 3` and `skipto 4` take 1-based queue positions,
  `seek 1:30` jumps within the track, and `jumpsongs` turns skipping on or off
  for the panel's jump menu.
  Feedback appears briefly inside the panel instead of as extra messages.

## The panel

One embed, up to three component rows, entirely derived from queue state:

| state | accent | header |
|---|---|---|
| playing | Apple Music red `#FA233B` | `Now Playing` |
| paused | system orange `#FF9F0A` | `Paused` |
| idle | system grey `#8E8E93` | none — the footer signs the bot |

The renderer lives in `src/panel.rs`; colours, glyphs, queue length and timings are
constants at the top of that file. A reconciler ticks every second and edits the
panel only when the rendered payload changed. The clock advances in 2 s steps, and
edits are capped at three per five seconds. If Discord starts throttling a message
that has been edited for a long time, the slow edits are noticed and the panel is
re-posted once (at most every half hour), which resets the message's edit budget.
Every five minutes the bot also checks that the panel still exists, so one deleted
while idle comes back. A track change names the next track immediately and shows
`Loading` until its stream is ready, so the previous track's progress never
lingers under the new title. Control clicks bypass the reconciler gap; the card follows
as soon as the edit budget allows.

`/setup` options: `channel` (adopt an existing text channel) and `name`
(default `music`). There is no configured voice channel: the bot joins whoever
asks for a song, and leaves again after the channel has been empty for fifteen
minutes. It is idempotent:
running it again repairs the panel instead of creating a second one. The bot
re-posts the panel if it is deleted and stops tracking it if the channel is.

## Configuration (env)

| Variable | Meaning |
|---|---|
| `TAYAMA_TOKEN` | bot token (required) |
| `TAYAMA_GUILD_ID` | guild used by the measurement path (`TAYAMA_VOICE_ID`); commands register in every guild regardless |
| `TAYAMA_VOICE_ID` | if set, joins this channel on ready (measurement path) |
| `TAYAMA_FILE` | measurement path only: if set with `TAYAMA_VOICE_ID`, queues this host file on ready |
| `TAYAMA_SECONDS` | exit after N seconds (for measurement runs) |
| `ENABLE_TEXT_REQUESTS` | `true` to enable the message intents, typed requests and the panel |
| `TAYAMA_DATA_DIR` | where `settings.json`, `playlists.json` and downloaded `attachments/` live (default `/opt/tayama/data`) |
| `ALLOWED_ROLES` | comma-separated role ids allowed to control the bot (empty = everyone) |
| `RUST_LOG` | `info` by default |

`/setup` needs the Manage Server permission; plain requests in the managed channel
need none.

## Build

```bash
# host build (x86_64) — for the probes and tests
cargo test
cargo run --example resolve_probe -- "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
cargo run --example playlist_probe -- "https://music.youtube.com/playlist?list=OLAK5uy_…"

# Pi build (aarch64), from this machine
../scripts/cross-build.sh
```

The cross-build needs either `cargo-zigbuild` + `zig`, or `cross` (Docker).
`cross` works here with the rustup toolchain first on `PATH`:

```bash
PATH="$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin:$PATH" \
  cross build --release --target aarch64-unknown-linux-gnu
```

## Run on the Pi

The bot runs as a systemd service, so it comes back on boot and after a crash:

```bash
../scripts/deploy.sh          # build, upload, restart, tail the log
```

First install, on the Pi:

```bash
cp scripts/tayama.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now tayama
journalctl -u tayama -f
```

The unit reads `/opt/tayama/tayama.env`, runs `/opt/tayama/tayama`, restarts
after 5 s, and is enabled for `multi-user.target`. Measurement runs still use
`run-tayama.sh`, which refuses to start while the service is active.

`scripts/tayama.env` holds `TAYAMA_TOKEN` and friends and is never committed.

## Layout

| file | role |
|---|---|
| `src/main.rs` | gateway, slash commands, message lifecycle, interaction routing |
| `src/panel.rs` | panel renderer, reconciler, `/setup`, component handling |
| `src/queue.rs` | per-guild queue, history, snapshot, volume, jump, reordering |
| `src/actions.rs` | behaviour shared by commands, text and the panel |
| `src/resolve.rs` | VISIONOS player resolution |
| `src/proxy.rs` | ranged re-serving of YouTube streams |
| `src/ytmusic.rs` | hand-written YouTube Music (Innertube) search, radio and playlist lookups |
| `src/search.rs` | the names the rest of the bot uses for those lookups |
| `src/spotify.rs` | Spotify links resolved through the public embed page |
| `src/settings.rs` | persisted per-guild settings |
| `src/playlists.rs` | saved playlists, persisted as `playlists.json` |
| `src/permissions.rs` | `ALLOWED_ROLES` gate |
| `src/stats.rs` | RSS/CPU logging |

## Known limits

- Discord components v2 (containers, separators) is not in a released serenity yet;
  the panel uses embeds plus action rows, which is the current ceiling.
- One managed channel and one panel per guild.
- A pasted playlist queues at most its first 50 tracks; the reply says how many
  the playlist holds when YouTube reports a total.
- The queue itself is in memory; per-guild settings (autoplay, jump mode, DJ
  role/mode, stay, channel and panel ids) survive a restart.
- The bot leaves voice after 15 minutes alone unless `/stay` is on; it never joins
  a channel on its own.
- Spotify matching uses YouTube Music search, so obscure or region-locked tracks
  can be skipped; private playlists may not resolve at all.
