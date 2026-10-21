//! Per-guild queue, history, and the single place where a track is turned into
//! audio. A track is a local file, a direct HTTP(S) URL, or a YouTube Music
//! video resolved on the fly and re-served through the range proxy.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use dashmap::DashMap;
use serenity::all::{GuildId, UserId};
use songbird::input::{File as FileInput, HttpRequest, Input};
use songbird::tracks::{LoopState, PlayMode, TrackHandle};
use songbird::{Event, EventContext, EventHandler, Songbird, TrackEvent};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::{panel, proxy, resolve};

/// Shared HTTP client handed to songbird's HTTP source. It must be the same
/// reqwest version songbird links against (0.12).
static HTTP: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

const HISTORY_LIMIT: usize = 50;
/// How many queued entries a panel snapshot carries (enough for its 25-option
/// jump menu, without cloning the whole queue on every refresh).
const SNAPSHOT_QUEUE: usize = 30;

type Queues = DashMap<GuildId, Arc<GuildState>>;

static QUEUES: LazyLock<Queues> = LazyLock::new(DashMap::new);

#[derive(Clone, Debug)]
pub enum Source {
    File(String),
    Url(String),
    Youtube(String),
}

impl Source {
    #[cfg(test)]
    pub fn parse(raw: &str) -> Self {
        if let Some(video_id) = youtube_id(raw) {
            return Self::Youtube(video_id);
        }
        if raw.starts_with("http://") || raw.starts_with("https://") {
            Self::Url(raw.to_owned())
        } else {
            Self::File(raw.to_owned())
        }
    }

    pub fn video_id(&self) -> Option<&str> {
        match self {
            Self::Youtube(id) => Some(id),
            _ => None,
        }
    }
}

/// Pull a video id out of any YouTube URL shape we expect from Discord.
pub fn youtube_id(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let known = host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host.ends_with("youtube-nocookie.com");
    if !known {
        return None;
    }

    if host == "youtu.be" {
        return url
            .path_segments()?
            .next()
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned);
    }

    if let Some((_, value)) = url.query_pairs().find(|(name, _)| name == "v") {
        return Some(value.into_owned());
    }

    let segments: Vec<&str> = url.path_segments()?.collect();
    match segments.as_slice() {
        ["shorts", id, ..] | ["embed", id, ..] | ["live", id, ..] if !id.is_empty() => {
            Some((*id).to_owned())
        }
        _ => None,
    }
}

/// Who asked for a track. The name is captured when the request arrives so the
/// panel never needs a cache lookup.
#[derive(Clone, Debug)]
pub struct RequestedBy {
    pub id: UserId,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Queued {
    pub source: Source,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
    pub requester: Option<RequestedBy>,
}

/// What is on air right now, as resolved when the track was started.
#[derive(Clone, Debug)]
pub struct Current {
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
    pub requester: Option<RequestedBy>,
    pub video_id: Option<String>,
}

/// Everything the panel needs, read without holding a lock across an await.
pub struct Snapshot {
    pub current: Option<Current>,
    /// A track handle exists, i.e. audio has actually started.
    pub active: bool,
    pub position: Duration,
    pub paused: bool,
    pub looping: bool,
    pub volume: f32,
    pub autoplay: bool,
    pub queue: Vec<Queued>,
    pub queue_len: usize,
}

pub struct GuildState {
    /// Serialises "start the next track" so two requests (or a request and a
    /// track end) can never start two tracks at once.
    pub play_lock: Mutex<()>,
    pub queue: Mutex<VecDeque<Queued>>,
    pub history: Mutex<Vec<Queued>>,
    pub current: Mutex<Option<TrackHandle>>,
    pub current_track: Mutex<Option<Current>>,
    pub volume: Mutex<f32>,
    /// Continue with the YouTube Music radio when the queue runs out.
    pub autoplay: Mutex<bool>,
    /// Bumped by `/stop`: a track that was already being prepared must not
    /// start after the user asked for silence.
    pub play_token: Mutex<u64>,
    /// Set by `/stop` so autoplay cannot resurrect a session the user ended.
    pub stop_requested: Mutex<bool>,
    pub proxy: Mutex<Option<proxy::Proxy>>,
}

impl Default for GuildState {
    fn default() -> Self {
        Self {
            play_lock: Mutex::new(()),
            queue: Mutex::new(VecDeque::new()),
            history: Mutex::new(Vec::new()),
            current: Mutex::new(None),
            current_track: Mutex::new(None),
            volume: Mutex::new(1.0),
            autoplay: Mutex::new(false),
            play_token: Mutex::new(0),
            stop_requested: Mutex::new(false),
            proxy: Mutex::new(None),
        }
    }
}

pub fn state_for(guild_id: GuildId) -> Arc<GuildState> {
    QUEUES
        .entry(guild_id)
        .or_insert_with(|| Arc::new(GuildState::default()))
        .clone()
}

pub fn forget(guild_id: GuildId) {
    QUEUES.remove(&guild_id);
}

/// Close the streaming listener for a finished or abandoned track.
pub async fn drop_proxy(guild_id: GuildId) {
    if let Some(state) = QUEUES.get(&guild_id) {
        *state.proxy.lock().await = None;
    }
}

pub async fn enqueue(guild_id: GuildId, track: Queued) {
    state_for(guild_id).queue.lock().await.push_back(track);
}

pub async fn clear(guild_id: GuildId) -> usize {
    let state = state_for(guild_id);
    let mut queue = state.queue.lock().await;
    let removed = queue.len();
    queue.clear();
    removed
}

pub async fn current_handle(guild_id: GuildId) -> Option<TrackHandle> {
    state_for(guild_id).current.lock().await.clone()
}

/// Forget the current track's card metadata while its (stopped) handle is still
/// around, so the panel can show the next track immediately.
pub async fn clear_current_track(guild_id: GuildId) {
    *state_for(guild_id).current_track.lock().await = None;
}

/// Forget the current track without touching the queue.
pub async fn reset_current(guild_id: GuildId) {
    let state = state_for(guild_id);
    *state.current.lock().await = None;
    *state.current_track.lock().await = None;
}

pub async fn snapshot(guild_id: GuildId) -> Snapshot {
    let state = state_for(guild_id);
    let current = state.current_track.lock().await.clone();
    let (queue, queue_len) = {
        let queue = state.queue.lock().await;
        (
            queue.iter().take(SNAPSHOT_QUEUE).cloned().collect::<Vec<_>>(),
            queue.len(),
        )
    };
    let volume = *state.volume.lock().await;
    let autoplay = *state.autoplay.lock().await;
    let handle = state.current.lock().await.clone();
    let active = handle.is_some();
    let (position, paused, looping) = match handle {
        Some(handle) => match handle.get_info().await {
            Ok(info) => (
                info.position,
                matches!(info.playing, PlayMode::Pause),
                info.loops != LoopState::default(),
            ),
            Err(_) => (Duration::ZERO, false, false),
        },
        None => (Duration::ZERO, false, false),
    };

    Snapshot {
        current,
        active,
        position,
        paused,
        looping,
        volume,
        autoplay,
        queue,
        queue_len,
    }
}

/// Volume survives track changes: it is stored on the guild, then applied to
/// every handle as it starts.
pub async fn set_volume(guild_id: GuildId, volume: f32) -> Result<f32, String> {
    let volume = volume.clamp(0.0, 2.0);
    let state = state_for(guild_id);
    *state.volume.lock().await = volume;
    if let Some(handle) = state.current.lock().await.clone() {
        handle
            .set_volume(volume)
            .map_err(|err| format!("could not set volume: {err}"))?;
    }
    Ok(volume)
}

/// Flip autoplay and report the new state.
pub async fn toggle_autoplay(guild_id: GuildId) -> bool {
    let state = state_for(guild_id);
    let mut autoplay = state.autoplay.lock().await;
    *autoplay = !*autoplay;
    *autoplay
}

/// Remember that the user asked for silence, so the radio does not restart.
pub async fn request_stop(guild_id: GuildId) {
    *state_for(guild_id).stop_requested.lock().await = true;
}

/// A new request cancels the silence left behind by `/stop`.
pub async fn clear_stop(guild_id: GuildId) {
    *state_for(guild_id).stop_requested.lock().await = false;
}

/// Ask any in-flight track preparation to stand down; returns the new token.
pub async fn bump_play_token(guild_id: GuildId) -> u64 {
    let state = state_for(guild_id);
    let mut token = state.play_token.lock().await;
    *token += 1;
    *token
}

/// Queue a few related tracks so playback continues after the queue empties.
async fn refill_from_radio(guild_id: GuildId) -> usize {
    let state = state_for(guild_id);
    let current = state.current_track.lock().await.clone();
    let seed = match current.as_ref().and_then(|track| track.video_id.clone()) {
        Some(seed) => Some(seed),
        None => state
            .history
            .lock()
            .await
            .iter()
            .rev()
            .find_map(|entry| entry.source.video_id().map(str::to_owned)),
    };
    let Some(seed) = seed else {
        return 0;
    };

    // Avoid looping the same handful of tracks forever.
    let mut seen: Vec<String> = state
        .history
        .lock()
        .await
        .iter()
        .rev()
        .take(12)
        .filter_map(|entry| entry.source.video_id().map(str::to_owned))
        .collect();
    seen.push(seed.clone());

    let hits = match crate::search::related(&seed, 8).await {
        Ok(hits) => hits,
        Err(err) => {
            warn!(%guild_id, error = %err, "autoplay radio lookup failed");
            return 0;
        }
    };

    let mut added = 0;
    for hit in hits {
        if seen.iter().any(|id| id == &hit.video_id) {
            continue;
        }
        seen.push(hit.video_id.clone());
        state.queue.lock().await.push_back(Queued {
            source: Source::Youtube(hit.video_id),
            title: hit.title,
            artist: (!hit.artist.trim().is_empty()).then_some(hit.artist),
            duration: parse_clock(&hit.duration),
            requester: None,
        });
        added += 1;
    }
    added
}

/// Toggle track looping. Returns the new state (true = looping).
pub async fn toggle_loop(guild_id: GuildId) -> Result<bool, String> {
    let handle = current_handle(guild_id)
        .await
        .ok_or_else(|| "Nothing is playing.".to_owned())?;
    let info = handle
        .get_info()
        .await
        .map_err(|err| format!("could not read the track state: {err}"))?;
    let looping = info.loops != LoopState::default();
    if looping {
        handle
            .disable_loop()
            .map_err(|err| format!("could not disable loop: {err}"))?;
        Ok(false)
    } else {
        handle
            .enable_loop()
            .map_err(|err| format!("could not enable loop: {err}"))?;
        Ok(true)
    }
}

pub async fn shuffle(guild_id: GuildId) -> usize {
    let state = state_for(guild_id);
    let mut queue = state.queue.lock().await;
    let count = queue.len();
    if count > 1 {
        let mut items: Vec<Queued> = queue.drain(..).collect();
        fastrand::shuffle(&mut items);
        queue.extend(items);
    }
    count
}

/// Put the previously played track back at the front and stop the current one.
/// Returns its title, or `None` when there is no history to walk back to.
pub async fn back(guild_id: GuildId) -> Option<String> {
    let state = state_for(guild_id);
    let previous = {
        let mut history = state.history.lock().await;
        if history.len() < 2 {
            None
        } else {
            history.pop(); // the track playing now
            history.pop() // the one before it
        }
    }?;

    if let Some(handle) = current_handle(guild_id).await {
        let _ = handle.stop();
    }
    state.queue.lock().await.push_front(previous.clone());
    Some(previous.title)
}

/// Drop everything queued before `index`, then play that entry next. Returns its
/// title so the panel can confirm the jump.
pub async fn jump(guild_id: GuildId, index: usize) -> Result<String, String> {
    let state = state_for(guild_id);
    let target = {
        let mut queue = state.queue.lock().await;
        if index >= queue.len() {
            return Err("That track is no longer queued.".to_owned());
        }
        let mut tail = queue.split_off(index);
        let target = tail.pop_front();
        // The entries before the target were skipped on purpose.
        *queue = tail;
        target
    };
    let Some(target) = target else {
        return Err("That track is no longer queued.".to_owned());
    };
    state.queue.lock().await.push_front(target.clone());

    if let Some(handle) = current_handle(guild_id).await {
        let _ = handle.stop();
    }
    clear_current_track(guild_id).await;
    Ok(format!("Jumped to · {}", target.title))
}

/// `3:45`, or `1:02:03` once a track is an hour long.
pub fn format_clock(duration: Duration) -> String {
    let total = duration.as_secs();
    if total >= 3600 {
        format!("{}:{:02}:{:02}", total / 3600, (total % 3600) / 60, total % 60)
    } else {
        format!("{}:{:02}", total / 60, total % 60)
    }
}

/// Parse the `3:45` / `1:02:03` strings YouTube Music returns.
pub fn parse_clock(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let mut seconds = 0u64;
    for part in raw.split(':') {
        seconds = seconds.checked_mul(60)?.checked_add(part.trim().parse().ok()?)?;
    }
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

struct Prepared {
    input: Input,
    title: String,
    artist: Option<String>,
    duration: Option<Duration>,
    proxy: Option<proxy::Proxy>,
}

/// Turn a queued entry into playable audio. For YouTube the title, artist and
/// duration arrive with the resolved metadata.
async fn build_input(track: &Queued) -> Result<Prepared, String> {
    match &track.source {
        Source::File(path) => Ok(Prepared {
            input: Input::from(FileInput::new(path.clone())),
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration: track.duration,
            proxy: None,
        }),
        Source::Url(url) => Ok(Prepared {
            input: Input::Lazy(Box::new(HttpRequest::new(HTTP.clone(), url.clone()))),
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration: track.duration,
            proxy: None,
        }),
        Source::Youtube(video_id) => {
            let resolved = resolve::resolve(video_id)
                .await
                .map_err(|err| format!("resolve {video_id}: {err}"))?;
            let stream = proxy::Proxy::start(
                resolved.url.clone(),
                resolved.mime.clone(),
                resolved.length,
                Some(video_id.clone()),
            )
            .await
            .map_err(|err| format!("stream proxy: {err}"))?;
            info!(
                %video_id,
                bytes = stream.length(),
                mime = %resolved.mime,
                author = %resolved.author,
                "resolved stream"
            );
            let input = Input::Lazy(Box::new(HttpRequest::new(HTTP.clone(), stream.url())));
            Ok(Prepared {
                input,
                title: resolved.title,
                artist: if resolved.author.is_empty() {
                    track.artist.clone()
                } else {
                    Some(resolved.author)
                },
                duration: resolved.duration.or(track.duration),
                proxy: Some(stream),
            })
        }
    }
}

/// Start the next track, unless something is already playing. Callers hold the
/// guild's play lock, so the check and the start are one atomic step.
pub async fn ensure_playing(songbird: Arc<Songbird>, guild_id: GuildId) {
    let state = state_for(guild_id);
    let _lock = state.play_lock.lock().await;
    if state.current.lock().await.is_none() {
        play_next(songbird, guild_id).await;
    }
}

/// Plays the next queued track, skipping any that cannot be prepared.
pub async fn play_next(songbird: Arc<Songbird>, guild_id: GuildId) {
    let state = state_for(guild_id);
    // Remember which "run" this is; a stop bumps the token and makes this run
    // drop whatever it had already begun preparing.
    let token = *state.play_token.lock().await;

    loop {
        let next = state.queue.lock().await.pop_front();
        let Some(track) = next else {
            let stopped = *state.stop_requested.lock().await;
            if !stopped && *state.autoplay.lock().await {
                let added = refill_from_radio(guild_id).await;
                if added > 0 {
                    info!(%guild_id, added, "autoplay queued related tracks");
                    continue;
                }
            }
            *state.stop_requested.lock().await = false;
            *state.current.lock().await = None;
            *state.current_track.lock().await = None;
            info!(%guild_id, "queue drained");
            return;
        };

        let Some(call_lock) = songbird.get(guild_id) else {
            warn!(%guild_id, "no active call; dropping queued track");
            return;
        };

        // Name the track on the panel while its stream is still being prepared.
        *state.current_track.lock().await = Some(Current {
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration: track.duration,
            requester: track.requester.clone(),
            video_id: track.source.video_id().map(str::to_owned),
        });

        match build_input(&track).await {
            Ok(prepared) => {
                if *state.play_token.lock().await != token {
                    info!(%guild_id, "stop overtook a prepared track; dropping it");
                    return;
                }
                let volume = *state.volume.lock().await;
                let handle = {
                    let mut call = call_lock.lock().await;
                    call.play_input(prepared.input)
                };
                if *state.play_token.lock().await != token {
                    let _ = handle.stop();
                    *state.current.lock().await = None;
                    *state.current_track.lock().await = None;
                    info!(%guild_id, "stop overtook a started track; stopping it");
                    return;
                }
                let _ = handle.set_volume(volume);

                // Advance when this track ends. The handler spawns instead of
                // locking here so we never hold the mixer's lock while starting
                // the next track.
                if let Err(err) = handle.add_event(
                    Event::Track(TrackEvent::End),
                    NextOnEnd {
                        songbird: Arc::clone(&songbird),
                        guild_id,
                    },
                ) {
                    warn!(%guild_id, error = %err, "could not attach the track-end handler");
                }

                {
                    let mut history = state.history.lock().await;
                    history.push(Queued {
                        source: track.source.clone(),
                        title: prepared.title.clone(),
                        artist: prepared.artist.clone(),
                        duration: prepared.duration,
                        requester: track.requester.clone(),
                    });
                    if history.len() > HISTORY_LIMIT {
                        history.remove(0);
                    }
                }

                *state.current.lock().await = Some(handle);
                *state.current_track.lock().await = Some(Current {
                    title: prepared.title.clone(),
                    artist: prepared.artist,
                    duration: prepared.duration,
                    requester: track.requester,
                    video_id: track.source.video_id().map(str::to_owned),
                });
                // Replacing the slot drops the previous proxy, closing its listener.
                *state.proxy.lock().await = prepared.proxy;
                info!(%guild_id, source = ?track.source, title = %prepared.title, "now playing");
                return;
            }
            Err(err) => {
                warn!(%guild_id, source = ?track.source, error = %err, "skipping unplayable track");
            }
        }
    }
}

struct NextOnEnd {
    songbird: Arc<Songbird>,
    guild_id: GuildId,
}

#[async_trait::async_trait]
impl EventHandler for NextOnEnd {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        let songbird = Arc::clone(&self.songbird);
        let guild_id = self.guild_id;
        tokio::spawn(async move {
            {
                let state = state_for(guild_id);
                let _lock = state.play_lock.lock().await;
                play_next(songbird, guild_id).await;
            }
            panel::refresh_now(guild_id).await;
        });
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Source, format_clock, parse_clock, youtube_id};

    #[test]
    fn watch_url_with_playlist() {
        assert_eq!(
            youtube_id("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM").as_deref(),
            Some("dQw4w9WgXcQ")
        );
    }

    #[test]
    fn short_url() {
        assert_eq!(
            youtube_id("https://youtu.be/dQw4w9WgXcQ?si=abc").as_deref(),
            Some("dQw4w9WgXcQ")
        );
    }

    #[test]
    fn shorts_and_embed() {
        assert_eq!(
            youtube_id("https://www.youtube.com/shorts/abcdefghijk").as_deref(),
            Some("abcdefghijk")
        );
        assert_eq!(
            youtube_id("https://www.youtube.com/embed/abcdefghijk").as_deref(),
            Some("abcdefghijk")
        );
    }

    #[test]
    fn a_plain_path_is_not_youtube() {
        assert_eq!(youtube_id("/music/song.ogg"), None);
        assert_eq!(youtube_id("song.ogg"), None);
    }

    #[test]
    fn other_sites_are_ordinary_urls() {
        assert_eq!(youtube_id("https://example.com/watch?v=dQw4w9WgXcQ"), None);
        assert!(matches!(
            Source::parse("https://example.com/audio.ogg"),
            Source::Url(_)
        ));
    }

    #[test]
    fn a_watch_url_parses_as_youtube() {
        assert!(matches!(
            Source::parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            Source::Youtube(id) if id == "dQw4w9WgXcQ"
        ));
    }

    #[test]
    fn clocks_round_trip() {
        assert_eq!(parse_clock("3:45"), Some(Duration::from_secs(225)));
        assert_eq!(parse_clock("1:02:03"), Some(Duration::from_secs(3723)));
        assert_eq!(parse_clock("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_clock(""), None);
        assert_eq!(parse_clock("live"), None);
        assert_eq!(format_clock(Duration::from_secs(225)), "3:45");
        assert_eq!(format_clock(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(format_clock(Duration::ZERO), "0:00");
    }
}
