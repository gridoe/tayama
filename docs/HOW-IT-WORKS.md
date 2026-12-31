# How tayama works

Notes for anyone reading or changing the code.

## Playback

A track is turned into a direct stream URL by `src/resolve.rs`. YouTube throttles those URLs when they are read in one long request, so `src/proxy.rs` serves each one from a local port and reads it upstream in 1 MiB pieces, passing the bytes on as they arrive. songbird reads from that port. If a URL expires halfway through a track, it is resolved again and the same piece is asked for again.

The audio is Opus in WebM, which symphonia unpacks and songbird sends to Discord as it is, without decoding it. That is why a normal track costs so little CPU.

Resolved streams are kept until shortly before their URL expires, about six hours, and the next track's is asked for five seconds into the current one. Every `player` request counts towards YouTube's bot check, so a track that is named, played and repeated should cost one.

## The bot check

YouTube sometimes answers every request from an address with "Sign in to confirm you're not a bot". It often lets go within minutes, and asking more often prolongs it. `src/queue.rs` therefore puts the refused track back at the front and tries again after 30 seconds, 2 minutes and 5 minutes. Meanwhile new requests join the queue without setting off another round, unless what plays next needs nothing from the player; nothing is prefetched; and play, `/skipto` and a jump still try at once. After the last wait the queue stays as it is until someone presses play.

A refusal comes with a visitor id, and asking again with it often works. The one that worked last is kept per client, in `visitors.json`, so a restart doesn't begin as a stranger.

## Live streams

The usual client refuses live streams, so `src/resolve.rs` asks YouTube's iOS client instead. It serves a live stream as 5-second MP4 segments. `src/live.rs` fetches a few of them ahead and joins them into one fragmented MP4: the first segment's header, then the audio of every segment. songbird reads that straight from memory, without the proxy.

Live audio is AAC, so unlike a normal track it is decoded and encoded again as Opus. That costs about 15 to 20% of one core on the Orange Pi, against 2 to 3% for a normal track. A live stream starts at its newest segment and can't be seeked. If no new segment has come for 10 seconds, the bot asks YouTube whether the video is still live, and moves on if it isn't; after 30 seconds without one it moves on anyway. songbird waits on the stream while no segment comes, so the controls don't answer during that time, which is why the check comes early.

## Voice

A request joins the requester's channel when songbird has no live call for the server. Songbird keeps a call after a failed join or a lost connection, and its `current_channel` keeps answering, so `src/actions.rs` trusts a call only when Discord's own voice state for the bot agrees. One that does not is dropped (`dropping a voice call the bot is no longer connected through`) and the join is tried again; a join that fails takes its call with it. Joins are serialised per server, so a second request never judges a join that is still being set up.

## The code

| File | What it does |
|---|---|
| `src/main.rs` | Gateway events, slash commands, typed requests, pickers |
| `src/panel.rs` | The panel and the floating player: drawing them, the edit loop, `/setup` and `/teardown`, buttons |
| `src/icons.rs` | The button icons, drawn by `scripts/icons.sh` and uploaded as the bot's own emojis; a redrawn icon replaces the old one on the next start |
| `src/queue.rs` | Each server's queue and history, starting the next track, autoplay |
| `src/actions.rs` | What commands, typed requests and the panel have in common |
| `src/resolve.rs`, `src/proxy.rs`, `src/live.rs` | Finding the stream, the range proxy, live streams |
| `src/ytmusic.rs` | Search, related tracks and playlists |
| `src/spotify.rs` | Spotify links, through Spotify's public embed page |
| `src/settings.rs`, `src/playlists.rs` | Their two JSON files, read once and kept in memory |
| `src/help.rs` | `/commands`, which sends `docs/COMMANDS.md` as direct messages |
| `src/permissions.rs`, `src/voice.rs`, `src/attachments.rs`, `src/stats.rs` | Roles, leaving empty channels, uploads, memory and CPU logging |

## Probes

The `examples/` directory has small programs that call YouTube and Spotify without Discord. When something stops working, they are the quickest way to tell whether the bot or the service changed.

```sh
cargo run --example search_probe -- "hana ni natte"
cargo run --example resolve_probe -- "<track link>"
cargo run --example playlist_probe -- "<playlist link>"
cargo run --example radio_probe -- voAu0YRWUNE
cargo run --example spotify_probe -- "https://open.spotify.com/track/…"
cargo run --example live_probe -- "<id of a stream that is live now>" [seconds]
```

## Deploying to a small board

Compiling on a small ARM board is slow and needs more memory than it has, so `scripts/deploy.sh` builds on an x86_64 machine and sends the result over ssh. `scripts/cross-build.sh` builds for `aarch64-unknown-linux-gnu` with either `cargo-zigbuild` and `zig`, or `cross`, and pins glibc 2.35.

By default the board runs the bot in Docker. `deploy.sh` copies the binary, `scripts/Dockerfile.prebuilt` and `compose.yaml` to `/opt/tayama`, builds a small image around the binary there and restarts it with `docker compose`. The board needs Docker with the compose plugin, and the token in `/opt/tayama/tayama.env`, which becomes the compose file's `.env`. Settings and playlists live in the `tayama_data` volume. `deploy.sh` also adds `TAYAMA_IMAGE=tayama` to that file once, so compose runs the image built there instead of the released one.

With `TAYAMA_DEPLOY=service` it runs as a systemd service instead. `scripts/tayama.service` runs `/opt/tayama/tayama` with the same env file, restarts it after 5 seconds and limits glibc's malloc arenas. The data then lives in `/opt/tayama/data`. Either way, `deploy.sh` stops the other one first, since one token can't be connected twice.

`TAYAMA_HOST` names the board, such as `root@raspberrypi.local`, and `TAYAMA_SSH_KEY` the key to log in with. Either can be kept in `scripts/deploy.env`, which git ignores. `scripts/tayama.env` is the local copy of the env file. It can start as a copy of `.env.example`, and git ignores it because it holds the token.

## Releases

Versions are named year, month and release: 26.11.1 is the first of November 2026. To release one, set `version` in `Cargo.toml`, commit, and push a tag of the same name:

```sh
git tag 26.11.1 && git push origin 26.11.1
```

`.github/workflows/release.yml` then checks the tag matches `Cargo.toml`, builds the binaries for Linux (`x86_64` and `aarch64`), macOS (`aarch64`) and Windows (`x86_64`), publishes the multi-arch Docker image as `ghcr.io/gridoe/tayama` with the version and `latest` tags, and makes a GitHub release with the archives and notes made from the commits.

## Measuring

`TAYAMA_GUILD_ID`, `TAYAMA_VOICE_ID`, `TAYAMA_FILE` or `TAYAMA_PLAY`, and `TAYAMA_SECONDS` start an unattended run: the bot joins a voice channel, plays what it was given and exits after that many seconds. `scripts/run-tayama.sh` uses them. The results on the Pi are in [RESULTS.md](RESULTS.md).
