# Manual test checklist

Use this after a deploy or a cluster of changes. Tick each line; add a note when
the result is not what the arrow says.

## Test setup

- Two accounts: one **admin** (Manage Server + Administrator) and one **member**.
- A voice channel, and a **DJ role** for the member tests.
- A scratch guild for the setup/teardown tests if you do not want to tear down the
  real panel.
- Sample material: one YouTube video, one playlist/album, one Spotify
  track/album/playlist, one short track, one audio attachment, one non-audio file.
- For stay/idle tests: a 15-minute window.

## Command coverage

| Command | Covered by |
|---|---|
| `/setup` (`channel`, `name`) | Setup |
| `/teardown` (`delete_channel`) | Setup |
| `/join` | Playback |
| `/leave` | Playback |
| `/stay` (`enabled`) | Stay |
| `/djrole` (`role`) | DJ |
| `/djmode` (`enabled`) | DJ |
| `/play` (`source`) | Playback, Sources |
| `/next` (`source`) | Playback |
| `/search` (`query`) | Search |
| `/playlist save` | Playlists |
| `/playlist add` | Playlists |
| `/playlist play` | Playlists |
| `/playlist show` | Playlists |
| `/playlist list` | Playlists |
| `/playlist delete` | Playlists |
| `/pause` / `/resume` | Playback |
| `/skip` | Playback |
| `/stop` | Playback |
| `/queue` | Playback |
| `/nowplaying` | Playback |
| `/volume` (`percent`) | Playback |
| `/loop` | Playback |
| `/shuffle` | Playback |
| `/jumpsongs` (`enabled`) | Queue |
| `/back` | Playback |
| `/clear` | Playback |
| `/remove` (`position`) | Queue |
| `/move` (`from`, `to`) | Queue |
| `/skipto` (`position`) | Queue |
| `/seek` (`position`) | Playback |
| `/requestchannel` (`channel`) | Legacy |

## 1. Setup and teardown (admin only)

- [ ] `/setup` with no options creates `#music`, pins the panel, and leaves the
      panel as the only message in the channel.
- [ ] `/setup` again repairs the existing panel instead of posting a second one.
- [ ] `/setup channel:#existing` adopts that channel and purges its history
      (up to 200 messages); the panel is pinned.
- [ ] `/setup name:test-channel` uses the custom name.
- [ ] Dropping an audio file into the channel `/setup` just created queues and
      plays it (the channel must allow Attach Files).
- [ ] Deleting the panel while playing brings it back within a couple of ticks.
- [ ] Deleting the panel while idle brings it back within 5 minutes (periodic
      existence check).
- [ ] `/teardown` removes the panel and stops managing the channel.
- [ ] `/teardown delete_channel:true` deletes the channel too.
- [ ] A non-admin cannot run `/setup`, `/teardown`, `/djrole`, `/djmode`, or
      `/requestchannel`.
- [ ] `/teardown` does not disconnect the bot from voice; use `/leave` for that.

## 2. Playback and transport

- [ ] `/join` joins your voice channel; with no voice channel it says to join one.
- [ ] `/play <song name>` joins if needed, plays the best match, and shows a
      confirmation/flash.
- [ ] `/play <YouTube video URL>` shows the title, artist and thumbnail.
- [ ] `/play <YouTube playlist or album URL>` queues up to the server limit (500
      by default, adjustable via `/playlist limit`) and says how many it took /
      how many were left.
- [ ] `/play <watch?v=…&list=…>` starts at the video and continues down the list.
- [ ] `/play <direct audio URL>` plays it.
- [ ] `/next <song>` goes ahead of the queue and plays next.
- [ ] `/next <playlist>` puts up to the server limit ahead of the queue.
- [ ] `/pause` pauses and the panel switches to the paused state.
- [ ] `/resume` resumes.
- [ ] `/skip` starts the next track and the panel names it immediately.
- [ ] `/stop` stops playback, clears the queue, and shows the idle panel.
- [ ] `/stop` prevents autoplay from restarting the radio.
- [ ] `/back` returns to the previous track; with no history it errors.
- [ ] `/loop` toggles looping and answers `Repeat on` / `Repeat off`; the
      repeat button lights up.
- [ ] `/shuffle` shuffles the queue; with fewer than 2 tracks it errors.
- [ ] `/clear` empties the queue but leaves the current track playing.
- [ ] `/queue` shows the current track, the next 10, and the remaining count.
- [ ] `/nowplaying` shows title, artist, position, volume and loop state.
- [ ] `/volume 0`, `/volume 50`, `/volume 200` apply to the current and following
      tracks; values outside 0–200 are rejected by Discord.
- [ ] `/seek 1:30`, `/seek 90`, `/seek +15`, `/seek -15` work; a position past the
      end clamps to the last second; with nothing playing it errors.
- [ ] `/seek` works in a queued attachment (local file).
- [ ] `/leave` disconnects, clears the queue, and turns stay off.
- [ ] After `/leave`, `/play` rejoins your voice channel.

## 3. Queue editing and jumps

- [ ] Queue four tracks, then `/remove 2` removes the right one.
- [ ] `/move 1 3` moves the first track to the third position.
- [ ] `/skipto 3` plays the third track now and keeps the two it skipped.
- [ ] Invalid positions (`0`, `99`) give a helpful error.
- [ ] The panel jump menu is hidden with **one** queued track and appears once
      two or more are queued.
- [ ] With `/jumpsongs on`, a panel jump drops the tracks in between.
- [ ] With `/jumpsongs off`, a panel jump keeps them (like `/skipto`).
- [ ] Typing `jumpsongs` in the channel toggles the same setting.
- [ ] `/queue` numbering matches `/remove`, `/move`, `/skipto` and the panel menu.

## 4. Search

- [ ] `/search <query>` opens the top-ten picker; choosing a result queues it and
      the picker closes after a few seconds.
- [ ] The `/search` picker Cancel button closes it.
- [ ] `/search` with no results says so; an empty query shows usage.
- [ ] `!<query>` in the channel posts an in-channel picker headed
      `Search by **name** · query`. Everyone sees it; only the person who
      searched can pick or cancel. Anyone else is told privately whose search
      it is, and the picker stays as it was.
- [ ] Selecting a result while not in voice says to join a voice channel; the
      picker stays open, and selecting again after joining works.
- [ ] Open a `!` picker, restart the bot, then select it: it still queues the
      chosen video (the selected option carries the video id). After a restart
      the bot no longer knows who searched, so anyone can pick from it.
- [ ] `/search` and picker selection are allowed to non-DJ members when DJ mode is
      on (requests are open).
- [ ] A search failure is now logged with the query and error in
      the log (`docker compose logs` in `/opt/tayama`).

## 5. Text-channel mode

Type these in the managed channel (each message is deleted; feedback appears in the
panel):

- [ ] A plain `song name` queues the best match.
- [ ] `!song name` opens the in-channel picker.
- [ ] `skip`, `next`, `s` → skip.
- [ ] `stop` → stop and clear.
- [ ] `pause` / `resume`.
- [ ] `np` / `nowplaying` and `queue` / `q` are readable by everyone.
- [ ] `loop` and `shuffle`.
- [ ] `jumpsongs` toggles the jump setting.
- [ ] `remove 3` / `rm 3`, `move 1 3` / `mv 1 3`, `skipto 3` / `sk 3`.
- [ ] `seek 1:30`.
- [ ] Extra words (`stop this train`) are treated as a search request, not a
      command.
- [ ] `back`, `clear`, `volume` are **not** text controls; they are searched as
      song names.
- [ ] Rapid messages are rate-limited with a "Slow down" flash.
- [ ] A message over 500 characters is rejected.
- [ ] A non-DJ cannot use the control words when DJ mode is on; `np`/`queue` still
      work.
- [ ] The panel and open pickers are kept; other messages are deleted.

## 6. Attachments

- [ ] Upload an `.mp3`; it queues, plays, uses the filename as the title, and the
      message is deleted.
- [ ] Try at least `.m4a`/`.ogg`/`.opus`/`.webm`/`.flac`.
- [ ] Multiple audio attachments in one message all queue.
- [ ] A non-audio file is rejected with a flash.
- [ ] A file over 50 MB is rejected.
- [ ] The file still plays when it is behind another track (copied locally).
- [ ] Seeking inside an attachment works.

## 7. Playlists

- [ ] `/playlist save name:test` saves the **queued** tracks (the current track is
      not included); an empty queue errors.
- [ ] Saving a queue with local files/direct URLs skips them and reports how many
      were skipped.
- [ ] `/playlist add name:test` with no `track` saves what is playing.
- [ ] `/playlist add name:test track:<song / URL / playlist>` adds the resolved
      YouTube tracks.
- [ ] `/playlist play name:test` queues the saved tracks and joins voice if needed.
- [ ] `/playlist show name:test` shows up to 15 tracks and "…and N more".
- [ ] `/playlist list` shows up to 25 playlists and "…and N more"; with no
      playlists it explains how to save one.
- [ ] `/playlist delete name:test` deletes it; an unknown name errors.
- [ ] `/playlist limit` shows the current limit; `/playlist limit count:100`
      changes it (DJ-restricted) and survives a restart.
- [ ] The 500-track cap drops overflow instead of failing.
- [ ] At most 50 playlists per guild; names are capped at 50 characters.
- [ ] Playlists survive a bot restart.

## 8. Sources

- [ ] Spotify **track** link queues the matched YouTube track.
- [ ] Spotify **album** queues its tracks (up to 100), starting playback right
      away while matching the rest in the background.
- [ ] Spotify **playlist** queues up to 100 and notes the 100-track cap when
      Spotify's embed hits its ceiling.
- [ ] `spotify:track:…` URIs and `/intl-xx/` links work.
- [ ] A private/invalid Spotify or YouTube playlist gives an error.
- [ ] YouTube Music album links work like playlists.
- [ ] Direct audio URLs work.
- [ ] A live YouTube link (a channel's `/live` page names one) plays. The panel
      heading reads `Live` and the line under the artist reads `0:05 · Live`,
      counting up; `/nowplaying` says `Live` too.
- [ ] `/seek 1:00` on a live stream answers `Can't seek in a live stream.`
- [ ] Skipping off a live stream plays the next track, and the log shows
      `live fetch stopped` at debug level.
- [ ] Note the bot's CPU while live (STATS lines); it is higher than for a
      normal track, since the AAC is re-encoded.
- [ ] `cargo run --example live_probe -- <id>` decodes about 20 s of audio.
- [ ] Typing `/etc/passwd` or `data` searches for that text; it is never treated
      as a path on the Pi.

## 9. Panel controls and refresh

- [ ] Starts log `panel icons ready` with `found=7 uploaded=0 removed=0` (the
      first start on a new application, or after `scripts/icons.sh` redraws
      them, uploads them and removes the old ones).
- [ ] Every button is grey with a white icon; repeat and autoplay turn blue when
      on. No emoji anywhere on the panel.
- [ ] Two even rows of three icon buttons: previous, play/pause, next; repeat,
      autoplay, stop. All of them work.
- [ ] The card is red while playing and grey when paused or idle; the author line
      reads Now Playing, Paused or Loading.
- [ ] The bar line shows elapsed time on the left and the track's length on the
      right. "Requested by" sits under it.
- [ ] Up Next shows three tracks, one line each (`Title - Artist · 2:31`), then
      "and N more".
- [ ] The jump menu is absent with one queued track and works once a second track
      is queued. It sits above the buttons.
- [ ] Click the jump menu right after a track change: it plays the track named in
      the menu, not whatever has since moved into that position.
- [ ] The clock advances about every 5 seconds while playing.
- [ ] The buttons and jump menu remain after several clock ticks (progress edits
      no longer resend unchanged components).
- [ ] Idle and paused states do not produce constant edits.
- [ ] Text-request feedback appears in the footer and clears after ~8 seconds,
      without the card changing height. A button press shows no text unless
      it is refused (for example, not the DJ).
- [ ] The idle card says "Type a song name" in the panel channel and "Use /play"
      on the floating player.
- [ ] The panel stays pinned and is the only message in the managed channel.
- [ ] Deleting the panel while playing restores it; deleting while idle restores
      it within 5 minutes.
- [ ] Repeat and autoplay show only as lit buttons; the footer never names them.
- [ ] With nothing playing, the transport buttons are dimmed but autoplay remains
      usable.

## 10. Autoplay

- [ ] Turn autoplay on, queue one short track, and let the queue drain: up to
      fifty related tracks are added (default) and the log says `autoplay queued
      related tracks`.
- [ ] `/autoplay count:10` then draining again adds ten; `/autoplay window:0`
      allows a track to come back.
- [ ] `/stop` during autoplay ends the session instead of starting the radio.
- [ ] With autoplay off, draining the queue leaves the panel idle.
- [ ] Autoplay persists across a restart (saved in settings; queued radio tracks
      are in memory).

## 11. DJ and permissions

- [ ] `/djrole role:@DJ` sets the role and turns DJ mode on.
- [ ] As a non-DJ: `/pause`, `/resume`, `/skip`, `/stop`, `/back`, `/clear`,
      `/leave`, `/remove`, `/move`, `/skipto`, `/seek`, `/loop`, `/shuffle`,
      `/volume`, `/jumpsongs`, `/stay` and all panel controls are blocked.
- [ ] As a non-DJ, requests stay open: `/play`, `/next`, `/search`, and the
      `/playlist` commands work.
- [ ] Administrators bypass the DJ restriction.
- [ ] `/djmode false` lets everyone control playback but keeps the role;
      `/djmode true` turns the restriction back on.
- [ ] `/djmode` with no argument flips the current mode.
- [ ] `/djmode true` with no DJ role errors and asks for `/djrole`.
- [ ] `/djrole` with no role clears the role and turns DJ mode off.
- [ ] With DJ mode on, a member without the DJ role is blocked from typing
      `skip`, while a server administrator without the DJ role can still type it.

## 12. Stay and idle leave

- [ ] `/stay` keeps the bot in its current voice channel and reports where it is
      staying.
- [ ] With stay on, empty the voice channel and wait 15 minutes: the bot stays.
- [ ] With stay off, empty the voice channel and wait 15 minutes: the bot leaves.
- [ ] Someone else in the voice channel prevents the idle leave.
- [ ] Restart the bot with stay on: it rejoins the saved channel.
- [ ] `/stay false` and `/leave` turn stay off.
- [ ] A new request joins the requester's voice channel.
- [ ] Disconnect the bot from the voice channel by hand, then request a song:
      it joins again, and the log says `dropping a voice call the bot is no
      longer connected through`.

## 13. Floating player

In a server without `/setup`, from `#general`:

- [ ] `/play` posts a public `**name** · Added …` message, with the player under
      it. The private reply is gone.
- [ ] A second `/play` or `/skip` deletes the previous public answer; only the
      latest one stays, and it disappears by itself after 10 seconds.
- [ ] Chat in `#general`: once it has been quiet for about 2 seconds the player
      is posted again at the bottom and the old one deleted, never more than once
      every 5 seconds.
- [ ] The buttons and jump menu work on the floating player.
- [ ] `/play` from another channel answers there but keeps the player in
      `#general`.
- [ ] `/queue`, `/nowplaying`, `/search` and errors stay private.
- [ ] Delete the player by hand while the bot is in voice: it comes back.
- [ ] `/stop` leaves the idle card in place.
- [ ] `/leave` answers privately. It, the 15-minute idle leave and disconnecting
      the bot by hand each delete the player and the last public answer.
- [ ] Restart the service while it plays: the old player and answer are deleted
      and nothing new appears until the next command.

In a server with `/setup`:

- [ ] `/play` in `#general` answers privately and brings up no floating player.
- [ ] Running `/setup` while a floating player is up deletes it.

## 14. Persistence and recovery

- [ ] After a restart: settings survive (`autoplay` on/off, `jumpsongs`, DJ
      role/mode, stay, request channel, panel ids), and the panel's autoplay and
      loop buttons show the saved state.
- [ ] Saved playlists survive.
- [ ] The queue, current track, history and the queued radio tracks do **not**
      survive; autoplay itself comes back on if it was on.
- [ ] The panel is restored and still pinned; no duplicate panel.
- [ ] Both guilds still have all 31 commands; a newly joined guild gets them.
- [ ] The panel keeps its buttons and jump menu after a restart.
- [ ] A search picker opened before a restart can still queue its selected video.
- [ ] Attachments from the previous run are cleaned from the data directory.
- [ ] `systemctl is-enabled docker` says `enabled`, and the container has `restart: unless-stopped`, so it starts on boot.

## 15. Errors and edge cases

- [ ] No answer, error or confirmation contains an emoji or a raw library error.
- [ ] `/play` with an unavailable or private video link answers `Can't play that
      track:` with YouTube's reason.
- [ ] A queued track that cannot be played is skipped, and the panel says
      `Skipped <title> · <reason>`.
- [ ] A track refused by YouTube's bot check stays first in the queue, the panel
      says `Waiting for YouTube`, and the log shows it tried again after 30
      seconds. `/skip` drops it, `/resume` tries at once, `/stop` ends the wait.
- [ ] After a restart, `visitors.json` is in the data folder once a track has
      played after a refusal.

- [ ] No voice channel: `/join`, `/play`, `/next`, `/stay`, `/playlist play`
      explain what is missing.
- [ ] Nothing playing: `/pause`, `/resume`, `/skip`, `/seek`, `/loop`, `/back`
      error cleanly.
- [ ] Empty queue: `/remove`, `/move`, `/skipto`, `/shuffle`, `/clear`,
      `/playlist save` behave sensibly.
- [ ] `/seek` on a live/non-seekable track fails without breaking the panel.
- [ ] Private/region-locked YouTube or Spotify links show an error.
- [ ] Search with no results and search failure are distinguishable.
- [ ] Oversized/non-audio attachments are rejected.
- [ ] The cooldown and 500-character limits work in text mode.
- [ ] A deleted panel comes back; a deleted channel stops being managed.
- [ ] Repeated long playback does not leave the panel frozen (self-heal may
      replace the message if Discord throttles it).

## 16. Automated / operations

- [ ] `cargo test` — all tests pass (1 ignored).
- [ ] `cargo clippy` shows only the repository's pre-existing lints.
- [ ] On the Pi, `docker compose ps` in `/opt/tayama` shows it up, and the
      `tayama` systemd unit is disabled (`TAYAMA_DEPLOY=service` reverses both).
- [ ] `docker compose logs` shows `connected as Tayama`, registered commands, no
      panics or repeated warnings.
- [ ] Idle RSS ~9–11 MB and CPU ~0–0.2 %; it returns near that after playback.
- [ ] `scripts/deploy.sh` completes, restarts the container, and leaves the panel
      in place.
- [ ] `docker compose up -d --build` with a token in `.env` builds, starts, and
      logs `connected as` and `panel icons ready`.
- [ ] After `docker compose down` and `up -d`, the settings and playlists are
      still there (the `data` volume).
- [ ] With the Message Content intent off in the portal, the bot stops on start
      and says how to fix it.

## Known limits (do not count as failures)

- The queue, current track and history are in memory; settings (including
  autoplay on/off), playlists and panel ids persist.
- The panel may re-post itself (new pinned message) when Discord throttles a
  long-lived message; that is the self-heal, at most every 30 minutes.
- `/search` is ephemeral to the person who ran it; the `!` picker is the shared
  in-channel one.
- Text `next` means skip; `/next` means queue ahead. `back`, `clear` and `volume`
  are not text controls.
- `jumpsongs` typed alone toggles; use `/jumpsongs enabled:true|false` for an
  explicit value.
