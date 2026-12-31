<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/hero-dark.webp">
    <img src="docs/images/hero-light.webp" alt="tayama, a small Discord music bot with its own channel: the pinned control panel playing a track and showing the Up Next jump menu">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/gridoe/tayama/releases/latest"><img src="https://img.shields.io/github/v/release/gridoe/tayama" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-GPL--3.0--or--later-blue" alt="Licence: GPL-3.0-or-later"></a>
  <a href="https://github.com/gridoe/tayama/actions/workflows/ci.yml"><img src="https://github.com/gridoe/tayama/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/runs%20on-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey" alt="Runs on: Linux, macOS, Windows">
</p>

tayama plays music in your Discord voice channels. You give it a song name or a link, and it plays it, with a control panel you can use from the chat.

I wrote it to replace a Node.js bot running on Lavalink, on an Orange Pi with 2 GB of RAM. tayama is a single Rust program, with no Lavalink, Java, Node.js, ffmpeg or yt-dlp to run beside it.

## Performance

Measured on an Orange Pi 3 LTS (4× Cortex-A53 @ 1.8 GHz, 2 GB RAM), streaming YouTube Music to one server:

| Metric | tayama |
|---|---|
| Idle memory | **9–11 MB** *(replaced Node.js + Lavalink stack: 235 MB idle — over 20× more)* |
| Playing memory | **~15 MB** |
| Playing CPU | **~2.8%** of one Cortex-A53 core |
| Track transition gap | **0.46–0.62 s** |
| Runtime dependencies | **None** (single binary; no Lavalink, Java, Node.js, ffmpeg or yt-dlp) |

YouTube already serves Opus, which is what Discord plays, so tayama passes audio straight through without decoding it. Changing the volume, fades, live streams and non-Opus files do need decoding and use more CPU.

Docker and the systemd unit set `MALLOC_ARENA_MAX=2`; set it yourself to get close to these numbers with the standalone Linux binary. The full runs are in [docs/RESULTS.md](docs/RESULTS.md).

## What it does

- Plays YouTube links, playlists, albums and live streams, Spotify links, direct audio links and uploaded audio files, or searches by name.
- Gives each server a pinned control panel in its own channel. You type a song name there and it plays.
- Shows a floating player at the bottom of the chat in servers without a panel channel, and cleans up after itself.
- Carries on with related tracks when the queue runs out, if autoplay is on.
- Saves playlists, limits controls to a DJ role, stays in voice when asked, and keeps each server's settings over a restart.

> [!NOTE]
> tayama is a personal bot. It is used every day on one Orange Pi 3 LTS in a handful of servers, and hasn't been tried much anywhere else.

> [!IMPORTANT]
> tayama is not affiliated with or endorsed by Discord, YouTube or Spotify. It gets music through YouTube's unofficial client endpoints and Spotify's public embed page, not official APIs. That can break or be rate-limited at any time, and probably goes against their terms of service. It is meant for personal use in your own servers. You run it at your own risk, and following the law and those terms is up to you.

## Getting started

### 1. Make a Discord bot

1. Open the [Discord developer portal](https://discord.com/developers/applications), create an application, open the **Bot** page, click **Reset Token**, and copy the bot's token.
2. On the same **Bot** page, turn on **Message Content Intent** under Privileged Gateway Intents and click **Save Changes**. The panel needs it to read typed song names.
3. Invite the bot to your server with this link, replacing `YOUR_APP_ID` with your Application ID (from **General Information**):

   ```
   https://discord.com/oauth2/authorize?client_id=YOUR_APP_ID&scope=bot+applications.commands&permissions=2251800085392400
   ```

   It asks only for what the bot uses: seeing and sending messages, embeds, attaching files, reading history, managing and pinning messages for the panel, creating the panel channel and setting its permissions, and connecting and speaking in voice.

### 2. Run it

#### Docker (recommended)

Works on x86_64 servers/PCs and ARM64 boards like a Raspberry Pi or Orange Pi:

```sh
mkdir tayama && cd tayama
curl -fsSLO https://raw.githubusercontent.com/gridoe/tayama/master/compose.yaml
curl -fsSL https://raw.githubusercontent.com/gridoe/tayama/master/.env.example -o .env
# paste your bot token into .env
docker compose up -d
```

`docker compose logs -f` shows the log, and the bot says `connected` once it is online. To update later, run `docker compose pull && docker compose up -d`. Settings and playlists live in a Docker volume, so updating keeps them.

#### Standalone binary (Linux, macOS, Windows)

Download the archive for your system from the [latest release](https://github.com/gridoe/tayama/releases/latest) — Linux (`x86_64`, `aarch64`), macOS (Apple Silicon), or Windows (`x86_64`). For example, on x86_64 Linux:

```sh
tar -xzf tayama-26.12.3-x86_64-linux.tar.gz
cd tayama-26.12.3-x86_64-linux
cp .env.example .env
# paste your bot token into .env
./tayama
```

On Windows, extract the `.zip`, copy `.env.example` to `.env`, paste your token, and run `tayama.exe`. tayama loads `.env` from its working directory and stores its data in `./data` by default.

- The x86_64 Linux binary needs glibc 2.34 or newer (Ubuntu 22.04+, Debian 12+) and does not run on Alpine (`aarch64` needs glibc 2.18+).
- The macOS and Windows builds aren't signed, so your system may warn you on first run.

#### From source

With Docker:

```sh
docker build -t tayama .
TAYAMA_IMAGE=tayama docker compose up -d
```

Or with Rust 1.89 or newer, CMake and a C compiler:

```sh
cargo build --release
```

A small board doesn't have the memory to build it; `scripts/deploy.sh` builds on a PC and sends it over, as explained in [docs/HOW-IT-WORKS.md](docs/HOW-IT-WORKS.md#deploying-to-a-small-board).

### 3. Set up the panel

In your server, run `/setup` (needs Manage Server). It creates a `#music` channel with the panel pinned in it. Join a voice channel and type a song name in `#music` to start playing.

`/setup channel:` adopts a channel you already have, but **deletes up to 200 of its existing messages**, so pick an empty one.

## Using it

### The panel

The panel shows what's playing, with its cover and a progress bar, and the next three tracks, numbered. Below it are the buttons: previous, play/pause and next, then repeat, autoplay and stop. Once two or more tracks are queued, a menu lets you jump to any of the next 25.

In the panel channel, just type:

| Type | What happens |
|---|---|
| A song name or a link | Queues it |
| `!song name` | Shows the top ten results to pick from |
| `skip`, `stop`, `pause`, `resume`, `loop`, `shuffle` | Controls playback |
| `remove 3`, `remove 1-5`, `move 1 3`, `skipto 4` | Changes the queue, using the numbers shown on the panel |
| `seek 1:30` | Jumps to a time in the track |
| An audio file | Plays it |

Your message is deleted once it's done, so the channel only ever holds the panel. The answer shows in the panel's footer for a few seconds.

`/setup` again repairs the panel, and `/teardown` removes it.

### Without a panel channel

In a server without `/setup`, the first command that plays something brings up a floating player in that channel. It moves itself back to the bottom when the chat pushes it up, and only the latest answer to a command is kept, for ten seconds. When the bot leaves voice, the player goes too.

### Commands

These are the main ones. `/commands` sends you the full list in a direct message, and it's also in [docs/COMMANDS.md](docs/COMMANDS.md).

| Command | What it does |
|---|---|
| `/play`, `/next` | Queue a song name, link or playlist, at the end or next in line |
| `/search` | Search and pick from a menu |
| `/pause`, `/resume`, `/skip`, `/back`, `/stop` | Control playback. `/stop` also clears the queue |
| `/queue`, `/nowplaying` | See what's playing and what's next |
| `/remove`, `/move`, `/skipto`, `/clear`, `/shuffle` | Change the queue |
| `/seek` | Jump to `1:30`, `90`, or `+15` and `-15` seconds |
| `/loop`, `/volume`, `/autoplay` | Repeat the track, set the volume (0 to 200%), carry on with related tracks |
| `/fade` | Fade each track in and out, over 1 to 10 seconds (off by default) |
| `/playlist` | Save, play and manage playlists for the server (up to 500 tracks each), or set the playlist import limit with `/playlist limit` (changing it needs DJ) |
| `/join`, `/leave`, `/stay` | Voice. `/stay` keeps the bot in its channel when everyone leaves |
| `/djrole`, `/djmode` | Limit playback controls to a role. Anyone can still request songs |
| `/setup`, `/teardown` | The panel channel. Needs Manage Server |

### Good to know

- The bot joins whoever asks for a song, and leaves after fifteen minutes alone unless `/stay` is on.
- A YouTube playlist or album link queues up to 500 tracks by default. `/playlist limit count:` raises or lowers that per server (up to 2,000).
- Spotify links work without an API key, loading up to 100 tracks (Spotify's public embed limit) and starting playback right away while the rest match in the background. Rare tracks can be missed, and private playlists don't work.
- Autoplay adds 50 related tracks at a time and won't repeat any of the last 50 played. `/autoplay count:` (up to 50) and `/autoplay window:` (up to 100) change that.
- Live streams start where the broadcast is now and can't be seeked. They use more CPU than normal tracks.
- The queue is kept in memory, so a restart clears it. Settings and playlists are saved.

## Configuration

Everything is set through environment variables. Docker Compose reads them from `.env`, and the standalone binary loads a `.env` file from the folder you run it in.

| Variable | What it does |
|---|---|
| `TAYAMA_TOKEN` | The bot token. Required |
| `ENABLE_TEXT_REQUESTS` | On by default. `false` turns off typed requests and the panel channel (the floating player still works, and the bot doesn't need Message Content) |
| `TAYAMA_DATA_DIR` | Where settings, playlists and uploads are kept. `/data` in Docker, `./data` otherwise |
| `RUST_LOG` | How much the log says. `info` by default |
| `TAYAMA_STATS` | Optional. `true` logs RSS/CPU stats every 5 seconds on Linux |

The data folder holds `settings.json`, `playlists.json`, `visitors.json` (the anonymous visitor ids YouTube gave the bot) and `attachments/`, where uploads wait to be played. Uploads are deleted after six hours, or once they pass 100 MB in total.

The bot only talks to Discord, to YouTube and YouTube Music, to Spotify when given a Spotify link, and to the site a direct audio link points at.

## Status

Versions are named after the year and month they come out: `26.12.3` is the third release of December 2026.

| Platform | State |
|---|---|
| Linux aarch64 (Orange Pi 3 LTS, Ubuntu 22.04) | Used every day, in Docker |
| Linux x86_64 | Built and tested in CI; released as binary and Docker image |
| macOS (Apple Silicon), Windows (x86_64) | Built in release workflow; untested on hardware |

- YouTube changes its private API without warning. When it does, playback or search can break until `src/resolve.rs` or `src/ytmusic.rs` is updated.
- YouTube sometimes takes the bot's address for a robot and refuses every track. The bot then keeps the queue and tries again after 30 seconds, 2 minutes and 5 minutes; after that, press play or use `/resume`.
- The panel is an embed with buttons. Discord's newer message layouts aren't in a released serenity yet.
- One panel channel per server.
- While a live stream waits for new audio, the panel and its buttons don't respond. The bot checks after 10 seconds whether the broadcast has ended, and moves on if it has.

## Development

```sh
cargo build --release
cargo test
cargo clippy --all-targets
```

[docs/HOW-IT-WORKS.md](docs/HOW-IT-WORKS.md) explains how playback and live streams work, what each file does, the probes for checking YouTube and Spotify without Discord, and deploying to a small board. [docs/CHECKLIST.md](docs/CHECKLIST.md) is the manual Discord test checklist for releases, and [docs/RESULTS.md](docs/RESULTS.md) has the measurements on the Pi.

It is built on [`serenity`](https://github.com/serenity-rs/serenity) and [`songbird`](https://github.com/serenity-rs/songbird) for Discord and voice, [`symphonia`](https://github.com/pdeljanov/Symphonia) for reading audio, libopus through `opus2`, and `tokio` and `reqwest` with `rustls`. The calls to YouTube and YouTube Music are written by hand, with no yt-dlp, ffmpeg or Lavalink.

## Credits

- **[`ytmusic-rs`](https://github.com/sonorahq/ytmusic-rs)**: how streams are found, and retrying with the visitor id YouTube gives on a refusal.
- **[ytmusicapi](https://github.com/sigma67/ytmusicapi)**: the client version scheme and the songs-only search filter.

## See also

**[refryt](https://github.com/gridoe/refryt)** is a desktop music client for Linux, Windows and macOS, also written in Rust, by the same author. Most of what tayama knows about streaming was worked out there first.

## Licence

[GPL-3.0-or-later](LICENSE).
