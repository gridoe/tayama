<h1 align="center">tayama</h1>

<p align="center">A very small Discord music bot with its own channel.</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-GPL--3.0--or--later-blue" alt="Licence: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/runs%20on-Linux%20aarch64%20%7C%20x86__64-lightgrey" alt="Runs on: Linux aarch64 and x86_64">
</p>

tayama is a Discord music bot written in Rust. It is one process: no Lavalink, no Java, no Node, no ffmpeg and no yt-dlp, and it sends Opus audio straight to Discord without re-encoding it.

It was written to replace a Node.js bot running on Lavalink, on an Orange Pi with 2 GB of RAM, where that stack held 235 MB while idle.

- Plays links, playlists and albums, live YouTube streams, Spotify links, direct audio URLs and uploaded audio files, and searches by name.
- A pinned control panel in its own channel, with typed requests and controls, a jump menu and autoplay of related tracks. Without one, a floating player that sticks to the bottom of the channel and leaves no messages behind.
- Memory use is about 15 MB while playing and 9 to 11 MB idle, on the Pi. The stripped aarch64 binary is about 15 MB.
- Saved playlists, a DJ role, stay-in-voice, and per-server settings that survive a restart.

> [!NOTE]
> tayama has only had daily use on one Orange Pi 3 LTS, in a handful of servers. It is a personal bot that happens to be tidy, not a hosted service.

## Install

There are no prebuilt binaries; it builds from source. With Docker, nothing else is needed. Without it, the build needs Rust 1.89 or newer, CMake and a C compiler, since libopus is compiled in. The finished binary needs nothing extra on the host.

### Discord application

1. Create an application and a bot in the [Discord developer portal](https://discord.com/developers/applications), and copy the token from the Bot page.
2. On the same page, turn on the **Message Content** intent. Typed requests and the panel need it; without it the bot stops on start and says so, unless `ENABLE_TEXT_REQUESTS=false` is set.
3. Invite it with this link, putting the application ID from the General Information page in place of `YOUR_APP_ID`:

   ```
   https://discord.com/oauth2/authorize?client_id=YOUR_APP_ID&scope=bot+applications.commands&permissions=2251799816924176
   ```

   That asks for View Channels, Send Messages, Embed Links, Read Message History, Manage Messages (to keep the panel channel clean), Pin Messages (for the panel), Manage Channels (for `/setup` to create its channel), Connect and Speak.

Commands register per server when the bot starts or joins one, so they appear straight away.

### With Docker

```sh
git clone https://github.com/gridoe/tayama.git
cd tayama
cp .env.example .env    # then put the token in .env
docker compose up -d --build
docker compose logs -f
```

The first build takes a few minutes. It builds for the machine it runs on, so the same steps work on an ARM board with a few gigabytes free; on a small one, the next section builds on another machine instead. Settings and playlists live in the `data` volume and survive rebuilds; `docker compose down -v` deletes them. To update, run `git pull` and `docker compose up -d --build` again.

### On a Linux host

```sh
cargo build --release
TAYAMA_TOKEN=… TAYAMA_DATA_DIR=./data ./target/release/tayama
```

### On a Raspberry Pi or similar, from another machine

Compiling on a small board is slow and needs more memory than it has, so `scripts/deploy.sh` builds on an x86_64 machine and sends the result over ssh. `scripts/cross-build.sh` does the build, for `aarch64-unknown-linux-gnu`, with either `cargo-zigbuild` and `zig`, or `cross` (Docker). It pins glibc 2.35.

By default the board runs it in Docker. `deploy.sh` copies the binary, `scripts/Dockerfile.prebuilt` and `compose.yaml` to `/opt/tayama`, builds a small image there around the binary, and restarts it with `docker compose`. The board needs Docker with the compose plugin, and `/opt/tayama/tayama.env` with the token in it; it becomes the compose file's `.env`. Settings and playlists are kept in the `tayama_data` volume.

`TAYAMA_DEPLOY=service` runs it as a systemd service instead: `scripts/tayama.service` runs `/opt/tayama/tayama`, reads the same env file, restarts after 5 seconds and caps glibc's malloc arenas. `deploy.sh` then swaps the binary in by rename and restarts the service. The data lives in `/opt/tayama/data`. Either way it stops the other one first, since the same token cannot be connected twice.

`TAYAMA_HOST` (default `root@raspberrypi.local`) and `TAYAMA_SSH_KEY` point it somewhere else. `scripts/tayama.env` is the local copy of the environment file, and can start as a copy of `.env.example`. It is ignored by git, since it holds the token.

## Configuration

Everything is set through the environment.

| Variable | Meaning |
|---|---|
| `TAYAMA_TOKEN` | The bot token. Required. |
| `ENABLE_TEXT_REQUESTS` | On by default. `false` turns off typed requests, the panel and the Message Content intent. |
| `TAYAMA_DATA_DIR` | Where the settings, playlists and uploads live. Default `/opt/tayama/data`, or `/data` in Docker. |
| `RUST_LOG` | Log filter, `info` by default. |
| `TAYAMA_GUILD_ID`, `TAYAMA_VOICE_ID`, `TAYAMA_FILE` or `TAYAMA_PLAY`, `TAYAMA_SECONDS` | The unattended measurement run: join a channel on start, queue the given sources and exit after N seconds. `scripts/run-tayama.sh` uses these. |

## Using it

### The panel

`/setup` creates a `#music` channel, or adopts an existing one with `channel:`, and pins one message to it: the panel. Everything else posted there is deleted once it has been handled, so the panel is the channel's only content. Running `/setup` again repairs the panel instead of making a second one, and `/teardown` removes it (`delete_channel:true` removes the channel too).

The panel shows the current track with its cover, a progress bar between the time played and the track's length, and the next three tracks, numbered as `remove`, `move` and `skipto` count them. Its buttons sit in two even rows of three, previous, play and pause, and next above repeat, autoplay and stop; a menu to jump to any of the next 25 tracks appears above them once two or more are queued, where a slip cannot press a button. The buttons are grey with white icons, which the bot uploads once as its own emojis, and a mode that is on turns blue. The card is Apple Music red while playing and grey otherwise. Answers to typed requests show in the footer for a few seconds; a button press needs none, since the card itself changes.

In the panel channel:

- A song name queues the best match, and `!song name` posts a picker with the top ten results.
- `skip`, `stop`, `pause`, `resume`, `np`, `queue`, `loop`, `shuffle` and `jumpsongs` work as controls; `remove 3`, `move 1 3`, `skipto 4` and `seek 1:30` take positions and times.
- An uploaded audio file is queued under its file name.

Answers appear for a few seconds in the panel's footer instead of as new messages.

### Without a dedicated channel

In a server without `/setup`, the first slash command that changes playback brings up a floating player: the same panel, unpinned, in that channel. It sticks to the bottom of the chat, and it leaves nothing behind.

- **Sticky.** When new messages push the player up, it is posted again at the bottom once the channel has been quiet for two seconds, at most every five. It stays in the channel where it started.
- **No clutter.** A command that changes playback posts what it did for everyone, under the name of whoever asked, but only the latest of those answers is kept, for ten seconds; each new one deletes the last. When the bot leaves voice, or `/setup` creates a panel channel, the player and the last answer are both deleted.

With a panel channel, answers are private wherever the command is used.

### Commands

The full list, with every option, the channel commands and what DJ mode limits, is in [docs/COMMANDS.md](docs/COMMANDS.md).

| Command | What it does |
|---|---|
| `/play`, `/next` | Queue a song name, a link or a playlist, at the end or next in line. |
| `/search` | Search and pick a result from a menu. |
| `/pause`, `/resume`, `/skip`, `/back`, `/stop` | Playback. `/stop` also clears the queue. |
| `/queue`, `/nowplaying` | What is playing and what comes next. |
| `/remove`, `/move`, `/skipto`, `/clear`, `/shuffle` | Edit the queue. `/skipto` keeps the tracks it skips over. |
| `/seek` | `1:30`, `90`, or `+15` and `-15` from the current position. |
| `/loop`, `/volume`, `/autoplay` | Loop the current track; volume from 0 to 200%; related tracks when the queue runs out. |
| `/jumpsongs` | Whether a jump from the panel drops the tracks in between (on by default). |
| `/playlist save`, `add`, `play`, `show`, `list`, `delete` | Saved playlists, per server, up to 200 tracks each. |
| `/join`, `/leave`, `/stay` | Voice. `/stay` keeps the bot in its channel after everyone leaves, and across restarts. |
| `/commands` | Sends you the full command list, [docs/COMMANDS.md](docs/COMMANDS.md), in a direct message. |
| `/djrole`, `/djmode` | Limit playback controls to a role. Requests and searches stay open to everyone. |
| `/setup`, `/teardown`, `/requestchannel` | The panel channel, or the older plain request channel without a panel. Manage Server only. |

The bot joins whoever asks for a song, and leaves after fifteen minutes alone unless `/stay` is on.

A playlist or album link queues its first 50 tracks. A `watch?v=…&list=…` link starts at that video and carries on down the list. Spotify tracks, albums and playlists are read from Spotify's public embed page, with no API key, and each track is matched by search.

Autoplay continues with tracks related to the last one when the queue runs out: up to twenty-five at a time, adjustable with `/autoplay count:` up to fifty, and it refuses to repeat any of the last fifty tracks it played, adjustable with `/autoplay window:` up to a hundred.

### Where the data lives

`TAYAMA_DATA_DIR` holds `settings.json` (per-server settings and the panel's ids), `playlists.json`, and `attachments/`, where uploads are copied before they play. Uploads older than six hours, or past 100 MB in total, are deleted, and the folder is emptied on start. Both JSON files are written to a temporary file and renamed into place.

The queue itself is in memory and does not survive a restart.

The bot connects to Discord, to the service a track or search comes from, to Spotify's embed page when given a Spotify link, and to whatever host a direct audio URL names. It sends nothing anywhere else.

## Status

The project is before 1.0 and changes when the bot needs something.

| Platform | State |
|---|---|
| Linux aarch64 (Orange Pi 3 LTS, Ubuntu 22.04) | Runs as a service and is used daily |
| Linux x86_64 | Builds, tests and the probes run here; not used as a service |
| Windows, macOS | Not tried |

- The upstream API changes without notice. A change can break playback or search until `src/resolve.rs` or `src/ytmusic.rs` is updated.
- Discord's newer message components (containers, separators) are not in a released serenity yet, so the panel is an embed with buttons.
- One panel channel per server.
- Spotify matching goes through search, so obscure or region-locked tracks can be missed, and private playlists do not resolve.

[docs/CHECKLIST.md](docs/CHECKLIST.md) is a manual pass through every command, for after a deploy. [docs/RESULTS.md](docs/RESULTS.md) has the measurements on the Pi, from the first build to the current one.

## Build from source

```sh
cargo build --release        # the bot
cargo test                   # unit tests, including the parsers against saved API answers
cargo clippy --all-targets
scripts/cross-build.sh       # aarch64 build for the Pi
```

The `examples/` directory has probes that call the live services without Discord, which is the quickest way to tell whether something upstream has changed:

```sh
cargo run --example search_probe -- "hana ni natte"
cargo run --example resolve_probe -- "<track link>"
cargo run --example playlist_probe -- "<playlist link>"
cargo run --example radio_probe -- voAu0YRWUNE
cargo run --example spotify_probe -- "https://open.spotify.com/track/…"
```

The bot is built with:

- [`serenity`](https://github.com/serenity-rs/serenity) for the gateway and [`songbird`](https://github.com/serenity-rs/songbird) for voice, including Discord's DAVE end-to-end encryption
- [`symphonia`](https://github.com/pdeljanov/Symphonia) to demux WebM and Ogg, so Opus passes through untouched, and to decode uploads
- libopus, built in through `opus2`
- Hand-written API calls for streams, search, related tracks and playlists, with no external resolver
- `tokio` and `reqwest` with `rustls`, one HTTP client and one TLS stack for the whole process

### How playback works

A track is resolved to a direct stream URL. Those URLs are throttled when read in one long request, so `src/proxy.rs` serves each one from a local port and reads upstream in 1 MiB ranges, passing bytes on as they arrive. songbird reads from that port. A URL that expires mid-track is resolved again and the same range retried.

Live streams take another route. The usual client refuses them, so `src/resolve.rs` asks YouTube's iOS client, which serves a live stream as 5-second MP4 segments. `src/live.rs` fetches them a few ahead and joins them into one fragmented MP4: the first segment's header, then each segment's audio. songbird reads that straight from memory, without the proxy. The audio is AAC, so unlike a normal track it is decoded and re-encoded to Opus, which costs more CPU. A live stream joins at its newest segment, can't be seeked, and ends when no new segment has arrived for 30 seconds.

| File | Role |
|---|---|
| `src/main.rs` | Gateway events, slash commands, typed requests, pickers |
| `src/panel.rs` | The panel and the floating player: rendering, the edit loop, `/setup` and `/teardown`, buttons |
| `src/icons.rs` | The button icons, uploaded once as the bot's own emojis |
| `src/queue.rs` | Per-server queue, history, starting the next track |
| `src/actions.rs` | Behaviour shared by commands, typed requests and the panel |
| `src/resolve.rs`, `src/proxy.rs`, `src/live.rs` | Stream resolution, the range proxy, and live streams |
| `src/ytmusic.rs` | Search, related tracks and playlists |
| `src/spotify.rs` | Spotify links through the public embed page |
| `src/settings.rs`, `src/playlists.rs` | The two JSON files, read once and kept in memory |
| `src/permissions.rs`, `src/voice.rs`, `src/attachments.rs`, `src/stats.rs` | Roles, leaving empty channels, uploads, RSS and CPU logging |

## Credits

- **[`ytmusic-rs`](https://github.com/sonorahq/ytmusic-rs)**: the stream resolver approach,
  and retrying with the visitor id a refusal issues.
- **[ytmusicapi](https://github.com/sigma67/ytmusicapi)**: the client version scheme and the
  songs-only search filter.
- **[youtui](https://github.com/nick42d/youtui)**: `ytmapi-rs`, which the bot used for
  lookups before they were written by hand.
- **[serenity](https://github.com/serenity-rs/serenity)**,
  **[songbird](https://github.com/serenity-rs/songbird)** and
  **[Symphonia](https://github.com/pdeljanov/Symphonia)**: everything between the bot and
  Discord's voice servers.
- **[Lucide](https://lucide.dev)**: the button icons (ISC licence).
- **Apple Music**: the panel's colours and layout.

## See also

**[refryt](https://github.com/gridoe/refryt)** is a native desktop music client for Linux,
Windows and macOS, also written in Rust, by the same author. It is where most of what
tayama knows about streaming was worked out first.

## Licence

[GPL-3.0-or-later](LICENSE).
