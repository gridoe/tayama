# Commands

tayama takes commands two ways: slash commands, which work in any channel, and plain messages typed into its own channel, set up with `/setup`.

**DJ mode** is the bot's one limit. With a DJ role set and DJ mode on, only that role and administrators can change playback. Commands marked **DJ** below are the ones it limits. Requests, searches, `/queue` and `/nowplaying` stay open to everyone.

To keep someone from using the bot at all, use Discord's own settings: Server Settings → Integrations → tayama limits who can use each slash command, and the music channel's permissions decide who can type requests in it.

Positions are counted from 1, as `/queue` numbers them, so `1` is the next track.

## Slash commands

Options are given as `name:value`. Optional ones are in square brackets.

Answers are private, except in a server without a panel channel: there `/play`, `/next`, `/pause`, `/resume`, `/skip`, `/back`, `/stop`, `/seek`, `/loop`, `/volume`, `/autoplay`, the queue edits, `/join` and `/playlist play` post what they did for the whole channel, and a floating player appears under the first one. Only the latest answer is kept, for ten seconds, and it is deleted with the player when the bot leaves. Errors stay private.

### Playing

| Command | What it does |
|---|---|
| `/play source:` | Queues a song name, a link, a playlist or album link, a live YouTube stream, a Spotify link or a direct audio URL. A name plays the best match. Joins your voice channel if the bot is not in one. |
| `/next source:` | The same as `/play`, but puts it ahead of everything already queued. |
| `/search query:` | Shows the top ten results in a menu. Picking one queues it. |
| `/pause` | Pauses the current track. **DJ** |
| `/resume` | Carries on from where it paused, or starts a queue that has stopped because YouTube refused a track. **DJ** |
| `/skip` | Skips to the next track. **DJ** |
| `/back` | Plays the previous track again. **DJ** |
| `/stop` | Stops playback and clears the queue. Autoplay does not start afterwards. **DJ** |
| `/seek position:` | Jumps within the track: `1:30`, `90`, or `+15` and `-15` from where it is now. Not in a live stream. **DJ** |
| `/loop` | Turns looping of the current track on or off. **DJ** |
| `/volume percent:` | Sets the volume, 0 to 200. It stays set for the next tracks. **DJ** |

A YouTube playlist or album link queues up to 500 tracks by default (`/playlist limit count:` adjusts that per server, up to 2,000). A link to a video inside a playlist starts at that video and carries on down the list. Spotify links load up to 100 tracks (Spotify's public embed limit) without an API key, starting playback on the first track while matching the rest in the background.

### The queue

| Command | What it does |
|---|---|
| `/queue` | Shows what is playing and the next ten tracks. |
| `/nowplaying` | Shows the current track, its position and the volume. |
| `/remove position: [to:]` | Takes one track out of the queue, or every track from `position` to `to`. **DJ** |
| `/move from: to:` | Moves a track to a new position. **DJ** |
| `/skipto position:` | Plays that track now. The tracks it skips over stay queued behind it. **DJ** |
| `/clear` | Empties the queue but lets the current track finish. **DJ** |
| `/shuffle` | Shuffles the queue. **DJ** |
| `/jumpsongs [enabled:]` | Whether a jump from the panel's menu drops the tracks in between (on by default) or keeps them, like `/skipto`. Leave the option out to flip it. **DJ** |
| `/fade seconds:` | Fades each track in over its first `seconds` and out over its last ones (0 to 10; 0, the default, turns fades off). Saved per server. Live streams only fade in, and a repeating track only fades in the first time. **DJ** |
| `/autoplay [enabled:] [count:] [window:]` | When the queue runs out, carry on with related tracks, like the panel's Autoplay button. Saved per server. `count:` is how many tracks each refill queues, at most (1 to 50, 50 by default), and `window:` how many recently played ones it refuses to repeat (0 to 100, 50 by default; 0 allows repeats). With none of them, the command flips autoplay as before. **DJ** |

### Saved playlists

Saved per server, up to 500 tracks each, and kept across restarts.

| Command | What it does |
|---|---|
| `/playlist save name:` | Saves the current queue under a name, or replaces a playlist with that name. |
| `/playlist add name: [track:]` | Adds a song, link or playlist to a saved playlist. Without `track:` it adds what is playing. |
| `/playlist play name:` | Queues a saved playlist. |
| `/playlist show name:` | Lists the first fifteen tracks of a playlist. |
| `/playlist list` | Lists this server's saved playlists. |
| `/playlist delete name:` | Deletes a saved playlist. |
| `/playlist limit [count:]` | Shows or sets the maximum tracks queued from a playlist link (1 to 2,000; 500 by default; Spotify links load up to 100). Changing it needs **DJ**. |

### Voice

| Command | What it does |
|---|---|
| `/join` | Joins your voice channel. |
| `/leave` | Stops, clears the queue, turns `/stay` off and leaves. **DJ** |
| `/stay [enabled:]` | Keeps the bot in its voice channel after everyone leaves, and brings it back after a restart. Leave the option out to flip it. **DJ** |

Without `/stay`, the bot leaves after fifteen minutes alone in a channel. It never joins a channel by itself.

### Help

| Command | What it does |
|---|---|
| `/commands` | Sends you this list in a direct message. If your direct messages from the server are off, it says so instead. |

### Server settings

These need the Manage Server permission.

| Command | What it does |
|---|---|
| `/setup [channel:] [name:]` | Creates a `#music` channel with the pinned panel, or adopts an existing text channel with `channel:` (**deletes up to 200 existing messages** in an adopted channel). `name:` names the new channel. Running it again repairs the panel. |
| `/teardown [delete_channel:]` | Removes the panel and stops managing the channel. `delete_channel:true` deletes the channel as well. |
| `/djrole [role:]` | Sets the DJ role and turns DJ mode on. Without `role:` it clears the role and turns DJ mode off. |
| `/djmode [enabled:]` | Turns DJ mode on or off and keeps the role. Leave the option out to flip it. |
| `/requestchannel [channel:]` | The older setup, without a panel: plain messages in that channel are queued as songs. Without `channel:` it clears it. Not available while a panel is set up. |

## Channel commands

These are typed as ordinary messages in the bot's channel: the one `/setup` made, or the one set with `/requestchannel`. They need the Message Content intent, and `ENABLE_TEXT_REQUESTS` left on. Each message is deleted once it has been handled. The answer shows for a few seconds inside the panel, or, without a panel, as a message that deletes itself after ten seconds.

### Requests

| Type | What happens |
|---|---|
| `a song name` | Queues the best match. |
| `a link` | Queues the track, playlist, album or Spotify link, as `/play` does. |
| `!a song name` | Posts a menu with the top ten results, under your name. Only you can pick from it. It disappears after 90 seconds, or when you search again. |
| An audio file | Upload it to the channel and it is queued under its file name. MP3, M4A, AAC, Ogg, Opus, WAV, FLAC and WebM work. |

One request every five seconds per person. Messages longer than 500 characters are refused.

### Controls

A control is the whole message: `stop` stops, but `stop this train` is searched for as a song.

| Type | Also | What it does |
|---|---|---|
| `skip` | `next`, `s` | Skips to the next track. **DJ** |
| `stop` | | Stops playback and clears the queue. **DJ** |
| `pause` | | Pauses. **DJ** |
| `resume` | | Carries on. **DJ** |
| `loop` | | Turns looping of the current track on or off. **DJ** |
| `shuffle` | | Shuffles the queue. **DJ** |
| `jumpsongs` | | Flips whether panel jumps drop the tracks in between. **DJ** |
| `np` | `nowplaying` | Shows the current track. |
| `queue` | `q` | Shows how many tracks are queued. |
| `remove 3` | `rm 3` | Takes the third track out of the queue. **DJ** |
| `remove 1-5` | `rm 1-5` | Takes tracks one to five out of the queue. **DJ** |
| `move 1 3` | `mv 1 3` | Moves the first track to third. **DJ** |
| `skipto 4` | `sk 4` | Plays the fourth track now and keeps the ones before it. **DJ** |
| `seek 1:30` | `seek +15`, `seek -15` | Jumps within the track. **DJ** |

Controls are not case-sensitive.

### The panel

The panel has buttons for the same things, and they follow DJ mode too:

| Button | What it does |
|---|---|
| Previous | Previous track |
| Play / Pause | Pause and resume |
| Next | Next track |
| Repeat | Loop the current track, like `/loop` |
| Autoplay | When the queue runs out, carry on with related tracks. Saved per server. |
| Stop | Stop and clear the queue |
| Up Next menu | Appears once two tracks are queued, and lists the next 25. `/jumpsongs` decides what happens to the tracks it skips. |

The buttons show icons; if the bot could not upload them, they show these names instead.
