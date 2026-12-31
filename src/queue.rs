//! Per-guild queue, history, and the single place where a track is turned into
//! audio. A track is a local file, a direct HTTP(S) URL, or a YouTube Music
//! video resolved on the fly and re-served through the range proxy.

use std::collections::VecDeque;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use dashmap::DashMap;
use serenity::all::{GuildId, UserId};
use songbird::input::{File as FileInput, HttpRequest, Input};
use songbird::tracks::{LoopState, PlayMode, Track, TrackHandle};
use songbird::{Event, EventContext, EventHandler, Songbird, TrackEvent};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::search::SongHit;
use crate::{live, panel, proxy, resolve, settings, ytmusic};

/// Shared HTTP client handed to songbird's HTTP source for the local stream
/// proxy (`127.0.0.1`). It must be the same reqwest version songbird links
/// against (0.12).
///
/// gzip is off: the feature is on crate-wide for the JSON APIs, and a server
/// that compressed audio would have its `Content-Length` stripped, leaving the
/// track without a length and unable to seek.
static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_gzip()
        .build()
        .expect("cannot build the audio HTTP client")
});

/// The client for direct links people paste. Unlike [`HTTP`] it refuses to
/// reach private or local addresses, whether the link names one, redirects to
/// one, or a host name resolves to one: a pasted URL must not turn the bot into
/// a way to read things on its own network.
static DIRECT_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_gzip()
        .redirect(direct_redirects())
        .dns_resolver(Arc::new(PublicOnly))
        .build()
        .expect("cannot build the direct audio HTTP client")
});

/// Redirects are followed only to places [`screen_url`] accepts, and not
/// forever.
fn direct_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if screen_url(attempt.url()).is_ok() {
            attempt.follow()
        } else {
            attempt.error("redirected to a private or local address")
        }
    })
}

/// Resolves host names for [`DIRECT_HTTP`], and fails when any answer is not a
/// public address. The check happens at connection time, so a name that
/// changes its answer after it was vetted still cannot reach the network.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() || addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
                let refusal = std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{host} is a private or local address"),
                );
                return Err(Box::new(refusal) as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// Why a direct link cannot be played.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UrlRefusal {
    /// Not `http` or `https`, or no host to connect to.
    NotWeb,
    /// A private, local or otherwise non-public address.
    Private,
}

/// What can be told about a direct link without a lookup: `Ok(None)` for a
/// public address, `Ok(Some(name))` for a name that still has to be resolved
/// and checked, and an error for a link that can never be fetched.
pub(crate) fn screen_url(url: &reqwest::Url) -> Result<Option<String>, UrlRefusal> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(UrlRefusal::NotWeb);
    }
    // `host_str` is the normalised host: dotted decimal for any spelling of an
    // IPv4 address (`2130706433`, `0x7f.1`), and an IPv6 one in brackets.
    let host = url.host_str().ok_or(UrlRefusal::NotWeb)?;
    if host.is_empty() {
        return Err(UrlRefusal::NotWeb);
    }
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = literal.parse::<IpAddr>() {
        return if is_public_ip(ip) {
            Ok(None)
        } else {
            Err(UrlRefusal::Private)
        };
    }
    if blocked_host(host) {
        return Err(UrlRefusal::Private);
    }
    Ok(Some(host.to_owned()))
}

/// Host names that mean "this machine" or "this network" by their shape.
fn blocked_host(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    // A name without a dot is a LAN host, found through a search domain.
    if name.is_empty() || !name.contains('.') {
        return true;
    }
    [
        ".localhost",
        ".local",
        ".localdomain",
        ".internal",
        ".intranet",
        ".lan",
        ".home",
        ".home.arpa",
        ".corp",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

/// Whether a connection to `ip` stays on the public internet. This is
/// `IpAddr::is_global`, which is not stable yet, plus the IPv6 forms that carry
/// an IPv4 address inside.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        // 100.64.0.0/10, carrier-grade NAT.
        || (a == 100 && (b & 0b1100_0000) == 0b0100_0000)
        // 192.0.0.0/24, IETF protocol assignments.
        || (a == 192 && b == 0 && c == 0)
        // 198.18.0.0/15, benchmarking.
        || (a == 198 && (b & 0xfe) == 18)
        // 240.0.0.0/4, reserved.
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // `::ffff:127.0.0.1` and `::127.0.0.1` reach the IPv4 host.
    if let Some(v4) = ip.to_ipv4() {
        return is_public_v4(v4);
    }
    let segments = ip.segments();
    // 64:ff9b::/96, NAT64: the last 32 bits are an IPv4 address.
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        let [a, b] = segments[6].to_be_bytes();
        let [c, d] = segments[7].to_be_bytes();
        return is_public_v4(Ipv4Addr::new(a, b, c, d));
    }
    // 2002::/16, 6to4: bits 16..48 are an IPv4 address.
    if segments[0] == 0x2002 {
        let [a, b] = segments[1].to_be_bytes();
        let [c, d] = segments[2].to_be_bytes();
        return is_public_v4(Ipv4Addr::new(a, b, c, d));
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        // fc00::/7, unique local.
        || (segments[0] & 0xfe00) == 0xfc00
        // fe80::/10, link-local; fec0::/10, the old site-local.
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        // 2001:db8::/32, documentation.
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // 100::/64, discard-only.
        || (segments[0] == 0x0100 && segments[1..4] == [0, 0, 0]))
}

/// The songbird behind every call, remembered so that a command that has to
/// start playback (`/back`, a jump) can do it without being handed one.
static SONGBIRD: OnceLock<Arc<Songbird>> = OnceLock::new();

fn remember_songbird(songbird: &Arc<Songbird>) {
    SONGBIRD.get_or_init(|| Arc::clone(songbird));
}

/// Start the queue if nothing is on air. Does nothing before the first track
/// of the process, or while a track is still being prepared (that run will
/// pick up what was queued).
async fn start_if_idle(guild_id: GuildId) {
    let Some(songbird) = SONGBIRD.get() else {
        return;
    };
    if *state_for(guild_id).preparing.lock().await {
        return;
    }
    start_now(Arc::clone(songbird), guild_id).await;
}

/// How many played tracks the history keeps: enough for `/back`, and the same
/// number the repeat guard autoplay applies can look back over.
const HISTORY_LIMIT: usize = settings::AUTOPLAY_GUARD_MAX;
/// How many queued entries a panel snapshot carries (enough for its 25-option
/// jump menu, without cloning the whole queue on every refresh).
const SNAPSHOT_QUEUE: usize = 30;
/// One YouTube Music radio page: 50 rows, 49 once the seed itself is left
/// out. The refill reads all of it before the repeat guard thins it.
const RADIO_PAGE: usize = 50;
/// A stalled audio driver must not freeze the panel reconciler.
const INFO_TIMEOUT: Duration = Duration::from_millis(500);

type Queues = DashMap<GuildId, Arc<GuildState>>;

static QUEUES: LazyLock<Queues> = LazyLock::new(DashMap::new);

/// YouTube Music's cover and artist by video id. The next track's are fetched
/// while the current one plays, so the card never shows a placeholder in the
/// wrong shape first.
static INFO: LazyLock<DashMap<String, ytmusic::TrackInfo>> = LazyLock::new(DashMap::new);
/// Plenty for every queue's next track; the cache is simply dropped past it.
const INFO_KEPT: usize = 256;

/// The cover, if it has been looked up already.
pub fn cached_cover(video_id: &str) -> Option<String> {
    INFO.get(video_id).and_then(|info| info.cover.clone())
}

pub async fn info_for(video_id: &str) -> ytmusic::TrackInfo {
    if let Some(info) = INFO.get(video_id) {
        return info.clone();
    }
    let info = ytmusic::track_info(video_id).await.unwrap_or_else(|err| {
        debug!(%video_id, error = %err, "no track info");
        ytmusic::TrackInfo::default()
    });
    if INFO.len() >= INFO_KEPT {
        INFO.clear();
    }
    INFO.insert(video_id.to_owned(), info.clone());
    info
}

/// The video at the front of the queue, if that is what is there.
async fn next_video(state: &GuildState) -> Option<String> {
    let queue = state.queue.lock().await;
    queue
        .front()
        .and_then(|track| track.source.video_id().map(str::to_owned))
}

/// Look up the cover of whatever plays next, in the background, and its stream
/// too while another track is on air.
async fn prefetch_next(guild_id: GuildId) {
    let state = state_for(guild_id);
    let Some(video_id) = next_video(&state).await else {
        return;
    };
    if !INFO.contains_key(&video_id) {
        let video_id = video_id.clone();
        tokio::spawn(async move {
            info_for(&video_id).await;
        });
    }
    // With nothing on air the track is about to be resolved anyway.
    if state.current.lock().await.is_some() {
        tokio::spawn(prefetch_stream(state, video_id));
    }
}

/// How long a track has to stay next before its stream is asked for, so that
/// skipping through a queue does not send a request for every track passed.
const PREFETCH_SETTLE: Duration = Duration::from_secs(5);

/// Resolve the next track's stream ahead of time: it then starts without a
/// wait, and a refusal is met while there is still music playing.
async fn prefetch_stream(state: Arc<GuildState>, video_id: String) {
    tokio::time::sleep(PREFETCH_SETTLE).await;
    if next_video(&state).await.as_deref() != Some(&video_id)
        || resolve::is_cached(&video_id)
        || resolve::recently_refused()
    {
        return;
    }
    match resolve::resolve_cached(&video_id).await {
        Ok(_) => debug!(%video_id, "prefetched the next stream"),
        // Not the end of it: the track is tried again when its turn comes.
        Err(err) => debug!(%video_id, error = %format!("{err:#}"), "could not prefetch"),
    }
}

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

fn is_youtube_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host.ends_with("youtube-nocookie.com")
}

/// Whether a link points at YouTube at all, whether or not it is playable.
pub fn is_youtube_url(raw: &str) -> bool {
    reqwest::Url::parse(raw)
        .ok()
        .is_some_and(|url| is_youtube_host(&url))
}

/// Pull a video id out of any YouTube URL shape we expect from Discord.
pub fn youtube_id(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    if !is_youtube_host(&url) {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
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

/// Pull a playlist id out of a YouTube link, when the link really points at a
/// collection rather than at one video.
///
/// Radio mixes (`RD…`), Watch Later (`WL`) and Liked Songs (`LL`) are ignored
/// on purpose: the first is a never-ending station the video id already covers,
/// and the other two only exist for a signed-in account.
pub fn playlist_id(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    if !is_youtube_host(&url) {
        return None;
    }

    // Share links can also take the `…/browse/VLPL…` shape.
    if let Some(segments) = url.path_segments() {
        let segments: Vec<&str> = segments.collect();
        if let ["browse", id] = segments.as_slice() {
            let id = id.strip_prefix("VL").unwrap_or(id);
            if is_playlist_id(id) {
                return Some(id.to_owned());
            }
        }
    }

    let (_, value) = url.query_pairs().find(|(name, _)| name == "list")?;
    let value = value.into_owned();
    let value = value.strip_prefix("VL").map(str::to_owned).unwrap_or(value);
    is_playlist_id(&value).then_some(value)
}

/// Ids YouTube Music can expand into a shelf of tracks.
fn is_playlist_id(value: &str) -> bool {
    value.starts_with("PL") || value.starts_with("OLAK5uy_")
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
    /// Stable for the lifetime of the entry, even as the queue shifts under a
    /// panel edit that still shows an older order.
    pub id: u64,
    pub source: Source,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
    pub requester: Option<RequestedBy>,
}

/// Queue ids only need to be unique within the process; they are not persisted.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

impl Queued {
    pub fn new(
        source: Source,
        title: String,
        artist: Option<String>,
        duration: Option<Duration>,
        requester: Option<RequestedBy>,
    ) -> Self {
        Self {
            id: next_id(),
            source,
            title,
            artist,
            duration,
            requester,
        }
    }
}

/// What is on air right now, as resolved when the track was started.
#[derive(Clone, Debug)]
pub struct Current {
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
    pub requester: Option<RequestedBy>,
    pub video_id: Option<String>,
    /// Whether the picture is wider than 4:3; unknown until the stream resolves.
    pub wide: Option<bool>,
    /// The artwork YouTube Music shows for the track, when it could be found.
    pub cover: Option<String>,
    /// A live stream: no length, no seeking, and "Live" on the panel. Only
    /// known once the stream resolves.
    pub live: bool,
}

/// Everything the panel needs, read without holding a lock across an await.
pub struct Snapshot {
    pub current: Option<Current>,
    /// A track handle exists, i.e. audio has actually started.
    pub active: bool,
    /// The next track is named but its stream is still being prepared.
    pub preparing: bool,
    /// YouTube's bot check refused the next track, which is tried again soon.
    pub retrying: bool,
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
    /// A track was popped from the queue and its stream is being prepared.
    pub preparing: Mutex<bool>,
    /// Last state songbird reported, so a slow `get_info` does not make the
    /// panel jump back to zero.
    pub last_info: Mutex<Option<(Duration, bool, bool)>>,
    pub volume: Mutex<f32>,
    /// Bumped by `/stop`: a track that was already being prepared must not
    /// start after the user asked for silence.
    pub play_token: Mutex<u64>,
    /// Set by `/stop` so autoplay cannot resurrect a session the user ended.
    pub stop_requested: Mutex<bool>,
    pub proxy: Mutex<Option<proxy::Proxy>>,
    /// Waiting out YouTube's bot check. Locked after `play_token`, never before.
    retry: Mutex<Retry>,
}

/// How long to wait before a track the bot check refused is tried again. The
/// check often lets go within minutes, while asking more often prolongs it.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
];

#[derive(Debug, Default)]
struct Retry {
    /// Refusals in a row, as an index into [`RETRY_DELAYS`].
    attempt: usize,
    /// The timer that is running. One whose number is no longer here does
    /// nothing when it fires.
    waiting: Option<u64>,
}

impl Retry {
    /// Count a refusal: the next wait and the number of its timer, or `None`
    /// once every wait has been used up.
    fn next(&mut self) -> Option<(Duration, u64)> {
        let Some(delay) = RETRY_DELAYS.get(self.attempt) else {
            *self = Self::default();
            return None;
        };
        self.attempt += 1;
        let ticket = next_id();
        self.waiting = Some(ticket);
        Some((*delay, ticket))
    }
}

impl Default for GuildState {
    fn default() -> Self {
        Self {
            play_lock: Mutex::new(()),
            queue: Mutex::new(VecDeque::new()),
            history: Mutex::new(Vec::new()),
            current: Mutex::new(None),
            current_track: Mutex::new(None),
            preparing: Mutex::new(false),
            last_info: Mutex::new(None),
            volume: Mutex::new(1.0),
            play_token: Mutex::new(0),
            stop_requested: Mutex::new(false),
            proxy: Mutex::new(None),
            retry: Mutex::new(Retry::default()),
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
    // Clone the state out first: holding a DashMap read guard across `.await`
    // blocks every other shard user on this thread.
    let state = QUEUES.get(&guild_id).map(|state| Arc::clone(&state));
    if let Some(state) = state {
        *state.proxy.lock().await = None;
    }
}

pub async fn enqueue(guild_id: GuildId, track: Queued) {
    let first = {
        let state = state_for(guild_id);
        let mut queue = state.queue.lock().await;
        queue.push_back(track);
        queue.len() == 1
    };
    // The track that plays next: have its cover ready before it starts.
    if first {
        prefetch_next(guild_id).await;
    }
}

/// Insert tracks ahead of everything already waiting, keeping their order.
pub async fn enqueue_front(guild_id: GuildId, tracks: Vec<Queued>) {
    if tracks.is_empty() {
        return;
    }
    let state = state_for(guild_id);
    let mut queue = state.queue.lock().await;
    for track in tracks.into_iter().rev() {
        queue.push_front(track);
    }
    drop(queue);
    prefetch_next(guild_id).await;
}

fn position_error(len: usize) -> String {
    if len == 0 {
        "The queue is empty.".to_owned()
    } else {
        format!("There are only {len} tracks queued.")
    }
}

/// Drop the entries `first..=last` (0-based) without touching playback. The
/// whole range must exist, so a typo never removes half of what was meant.
pub async fn remove_range(
    guild_id: GuildId,
    first: usize,
    last: usize,
) -> Result<Vec<Queued>, String> {
    let state = state_for(guild_id);
    let mut queue = state.queue.lock().await;
    if first > last || last >= queue.len() {
        return Err(position_error(queue.len()));
    }
    Ok(queue.drain(first..=last).collect())
}

/// Move the entry at `from` to `to` (both 0-based, `to` is its final position).
pub async fn move_to(guild_id: GuildId, from: usize, to: usize) -> Result<Queued, String> {
    let state = state_for(guild_id);
    let mut queue = state.queue.lock().await;
    let len = queue.len();
    if from >= len || to >= len {
        return Err(position_error(len));
    }
    if from == to {
        return Ok(queue[to].clone());
    }
    let Some(track) = queue.remove(from) else {
        return Err(position_error(len));
    };
    queue.insert(to, track.clone());
    Ok(track)
}

/// Bring the entry at `index` (0-based) to the front so it plays next, without
/// dropping the tracks it skips over: they keep their order behind it.
pub async fn skip_to(guild_id: GuildId, index: usize) -> Result<Queued, String> {
    let state = state_for(guild_id);
    let mut queue = state.queue.lock().await;
    let len = queue.len();
    let Some(track) = queue.remove(index) else {
        return Err(position_error(len));
    };
    queue.push_front(track.clone());
    Ok(track)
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
    *state.preparing.lock().await = false;
    *state.last_info.lock().await = None;
}

pub async fn snapshot(guild_id: GuildId) -> Snapshot {
    let state = state_for(guild_id);
    let current = state.current_track.lock().await.clone();
    let preparing = *state.preparing.lock().await;
    let retrying = state.retry.lock().await.waiting.is_some();
    let (queue, queue_len) = {
        let queue = state.queue.lock().await;
        (
            queue
                .iter()
                .take(SNAPSHOT_QUEUE)
                .cloned()
                .collect::<Vec<_>>(),
            queue.len(),
        )
    };
    let volume = *state.volume.lock().await;
    // Autoplay is a saved guild setting, so it survives restarts and `/leave`.
    let autoplay = settings::autoplay(guild_id).await;
    let handle = state.current.lock().await.clone();
    let active = handle.is_some();
    let (position, paused, looping) = match handle {
        Some(handle) => match tokio::time::timeout(INFO_TIMEOUT, handle.get_info()).await {
            Ok(Ok(info)) => {
                let values = (
                    info.position,
                    matches!(info.playing, PlayMode::Pause),
                    info.loops != LoopState::default(),
                );
                *state.last_info.lock().await = Some(values);
                values
            }
            // The handle can already be gone between the clone and the request;
            // keep the last position instead of making the bar jump to zero.
            Ok(Err(err)) => {
                debug!(%guild_id, error = %err, "could not read the track state");
                (*state.last_info.lock().await).unwrap_or((Duration::ZERO, false, false))
            }
            Err(_) => {
                warn!(%guild_id, "songbird did not answer get_info in time");
                (*state.last_info.lock().await).unwrap_or((Duration::ZERO, false, false))
            }
        },
        None => {
            *state.last_info.lock().await = None;
            (Duration::ZERO, false, false)
        }
    };

    Snapshot {
        current,
        active,
        preparing,
        retrying,
        position,
        paused,
        looping,
        volume,
        autoplay,
        queue,
        queue_len,
    }
}

/// A copy of every queued track. The panel snapshot only carries the first
/// thirty, so saving a queue needs this instead.
pub async fn all(guild_id: GuildId) -> Vec<Queued> {
    state_for(guild_id)
        .queue
        .lock()
        .await
        .iter()
        .cloned()
        .collect()
}

/// How often a fade moves the volume: once per 20 ms mixer frame.
const FADE_STEP: Duration = Duration::from_millis(20);
/// How often a fade checks a track that is paused, or not near either end.
const FADE_IDLE: Duration = Duration::from_millis(500);

/// The share of the guild's volume a track gets at `position`: rising over
/// the first `fade` while `fading_in`, falling over the last `fade` before
/// `length` when there is one, and 1 in between. Both are linear, which over a
/// few seconds sounds even enough without a curve.
fn fade_gain(position: Duration, length: Option<Duration>, fade: Duration, fading_in: bool) -> f32 {
    let fade_secs = fade.as_secs_f32();
    if fade_secs <= 0.0 {
        return 1.0;
    }
    let rising = if fading_in {
        position.as_secs_f32() / fade_secs
    } else {
        1.0
    };
    let falling = length.map_or(1.0, |length| {
        length.saturating_sub(position).as_secs_f32() / fade_secs
    });
    rising.min(falling).clamp(0.0, 1.0)
}

/// Follow one track's position and ramp its volume in at the start and out
/// before the end. Position, not the clock, drives it, so a pause holds the
/// fade and a seek lands at the right loudness. The guild's volume is read on
/// every step, so `/volume` during a fade is kept. Outside a fade the volume
/// is exactly the guild's, which lets songbird pass Opus through untouched.
fn spawn_fade(guild_id: GuildId, handle: TrackHandle, fade: Duration, length: Option<Duration>) {
    tokio::spawn(async move {
        let state = state_for(guild_id);
        // The fade-in happens once: a seek back to the start, or a repeat,
        // does not drop the volume again.
        let mut fading_in = true;
        let mut applied = f32::NAN;
        loop {
            // An error means the track is gone: skipped, stopped or ended.
            let Ok(info) = handle.get_info().await else {
                return;
            };
            if info.playing.is_done() {
                return;
            }
            if info.position >= fade {
                fading_in = false;
            }
            // A repeating track fading out would only come back at full volume.
            let looping = info.loops != LoopState::default();
            let out = length.filter(|_| !looping);
            let gain = fade_gain(info.position, out, fade, fading_in);
            let volume = *state.volume.lock().await * gain;
            if volume != applied {
                if handle.set_volume(volume).is_err() {
                    return;
                }
                applied = volume;
            }

            let wait = if info.playing != PlayMode::Play {
                FADE_IDLE
            } else if gain < 1.0 || fading_in {
                FADE_STEP
            } else {
                match length {
                    // Wake just as the fade-out begins.
                    Some(length) => length
                        .saturating_sub(fade)
                        .saturating_sub(info.position)
                        .clamp(FADE_STEP, FADE_IDLE),
                    // Faded in, nothing to fade out: done.
                    None => return,
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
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
            .map_err(|err| crate::actions::failure("set volume", err))?;
    }
    Ok(volume)
}

/// Flip autoplay and report the new state. The choice is saved, so a restart
/// or `/leave` does not quietly turn the radio back off.
pub async fn toggle_autoplay(guild_id: GuildId) -> Result<bool, String> {
    let enabled = !settings::autoplay(guild_id).await;
    settings::set_autoplay(guild_id, enabled)
        .await
        .map_err(|err| crate::actions::failure("save autoplay", err))?;
    Ok(enabled)
}

/// Remember that the user asked for silence, so the radio does not restart.
pub async fn request_stop(guild_id: GuildId) {
    *state_for(guild_id).stop_requested.lock().await = true;
}

/// A new request cancels the silence left behind by `/stop`.
pub async fn clear_stop(guild_id: GuildId) {
    *state_for(guild_id).stop_requested.lock().await = false;
}

/// Ask any in-flight track preparation to stand down, and any that waits for
/// YouTube to let the bot back in; returns the new token.
pub async fn bump_play_token(guild_id: GuildId) -> u64 {
    let state = state_for(guild_id);
    let mut token = state.play_token.lock().await;
    *token += 1;
    *state.retry.lock().await = Retry::default();
    *token
}

/// Snapshot the guild's current play token.
pub async fn current_play_token(guild_id: GuildId) -> u64 {
    let state = state_for(guild_id);
    *state.play_token.lock().await
}

/// Whether `token` is still current for `guild_id` and playback has not been
/// stopped or the guild forgotten.
pub async fn play_token_matches(guild_id: GuildId, token: u64) -> bool {
    let Some(state) = QUEUES.get(&guild_id).map(|entry| Arc::clone(&entry)) else {
        return false;
    };
    *state.play_token.lock().await == token && !*state.stop_requested.lock().await
}

/// The video ids of the `window` most recently played tracks, newest first.
/// Only YouTube tracks carry one; local files and plain URLs are skipped.
fn recent_ids(history: &[Queued], window: usize) -> Vec<String> {
    history
        .iter()
        .rev()
        .take(window)
        .filter_map(|entry| entry.source.video_id().map(str::to_owned))
        .collect()
}

/// Queue a few related tracks so playback continues after the queue empties.
async fn refill_from_radio(guild_id: GuildId) -> usize {
    let state = state_for(guild_id);
    let current = state.current_track.lock().await.clone();
    // Both numbers are per-guild settings, so `/autoplay count:` and
    // `/autoplay window:` change how the radio behaves, not how it is found.
    let batch = settings::autoplay_batch(guild_id).await;
    let guard = settings::autoplay_guard(guild_id).await;

    // Avoid looping the same handful of tracks forever: never repeat anything
    // among the last `guard` played tracks, nor the seed the radio came from.
    // The second seed tops up a radio that offers too few new tracks.
    let (seeds, mut seen) = {
        let history = state.history.lock().await;
        let mut seeds: Vec<String> = current
            .as_ref()
            .and_then(|track| track.video_id.clone())
            .into_iter()
            .collect();
        for id in history
            .iter()
            .rev()
            .filter_map(|entry| entry.source.video_id())
        {
            if seeds.len() == 2 {
                break;
            }
            if !seeds.iter().any(|seed| seed == id) {
                seeds.push(id.to_owned());
            }
        }
        (seeds, recent_ids(&history, guard))
    };
    if seeds.is_empty() {
        return 0;
    }
    seen.extend(seeds.iter().cloned());

    // One radio page holds 49 tracks, fewer once the guard has thinned it, so
    // a large `batch` is topped up from the second seed's radio.
    let mut picked: Vec<SongHit> = Vec::new();
    for seed in &seeds {
        if picked.len() >= batch {
            break;
        }
        // The whole page, not `batch`: the repeat guard is applied after, and
        // a page cut to `batch` first can come back entirely made of repeats.
        let hits = match crate::search::related(seed, RADIO_PAGE).await {
            Ok(hits) => hits,
            Err(err) => {
                warn!(%guild_id, error = %err, "autoplay radio lookup failed");
                continue;
            }
        };
        let fresh = fresh_hits(hits, &seen, batch - picked.len());
        seen.extend(fresh.iter().map(|hit| hit.video_id.clone()));
        picked.extend(fresh);
    }
    if picked.is_empty() {
        info!(%guild_id, "autoplay found nothing new");
        return 0;
    }
    let added = picked.len();
    let mut queue = state.queue.lock().await;
    for hit in picked {
        queue.push_back(Queued::new(
            Source::Youtube(hit.video_id),
            hit.title,
            (!hit.artist.trim().is_empty()).then_some(hit.artist),
            parse_clock(&hit.duration),
            None,
        ));
    }
    added
}

/// The radio's tracks in its own order, minus anything in `seen` (and any
/// duplicate within the page), cut to `batch`.
fn fresh_hits(hits: Vec<SongHit>, seen: &[String], batch: usize) -> Vec<SongHit> {
    let mut taken: Vec<String> = Vec::new();
    hits.into_iter()
        .filter(|hit| {
            let new = !seen.contains(&hit.video_id) && !taken.contains(&hit.video_id);
            if new {
                taken.push(hit.video_id.clone());
            }
            new
        })
        .take(batch)
        .collect()
}

/// Toggle track looping. Returns the new state (true = looping).
pub async fn toggle_loop(guild_id: GuildId) -> Result<bool, String> {
    let handle = current_handle(guild_id)
        .await
        .ok_or_else(|| "Nothing is playing.".to_owned())?;
    let info = handle
        .get_info()
        .await
        .map_err(|err| crate::actions::failure("read the track state", err))?;
    let looping = info.loops != LoopState::default();
    if looping {
        handle
            .disable_loop()
            .map_err(|err| crate::actions::failure("disable loop", err))?;
        Ok(false)
    } else {
        handle
            .enable_loop()
            .map_err(|err| crate::actions::failure("enable loop", err))?;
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
///
/// With nothing on air (the queue just ran dry) there is no current track to
/// step back from: the last one played is the one that comes back, and it is
/// started, since no track end is coming to start it.
pub async fn back(guild_id: GuildId) -> Option<String> {
    let state = state_for(guild_id);
    let on_air = current_handle(guild_id).await;
    let previous = {
        let mut history = state.history.lock().await;
        if on_air.is_none() {
            history.pop()
        } else if history.len() < 2 {
            None
        } else {
            history.pop(); // the track playing now
            history.pop() // the one before it
        }
    }?;

    // Queue it before stopping, so the track-end handler cannot start the
    // old next track first.
    state.queue.lock().await.push_front(previous.clone());
    // Name the previous track on the panel while its stream is prepared.
    match on_air {
        Some(handle) => {
            let _ = handle.stop();
            clear_current_track(guild_id).await;
        }
        None => {
            clear_current_track(guild_id).await;
            start_if_idle(guild_id).await;
        }
    }
    Some(previous.title)
}

/// Play the queued entry `id` next. `skips` decides what happens to the tracks
/// queued before it: dropped (the classic jump, `/jumpsongs on`) or left behind
/// the target in order, so the jump loses nothing (`/jumpsongs off`).
///
/// The id, not a position, is what the panel sends: edits are throttled, so the
/// menu the user clicked may name a position the queue has since shifted past.
pub async fn jump(guild_id: GuildId, id: u64, skips: bool) -> Result<String, String> {
    let state = state_for(guild_id);
    let target = {
        let mut queue = state.queue.lock().await;
        let Some(position) = queue.iter().position(|track| track.id == id) else {
            return Err("That track is no longer queued.".to_owned());
        };
        if !skips {
            let Some(target) = queue.remove(position) else {
                return Err("That track is no longer queued.".to_owned());
            };
            queue.push_front(target.clone());
            target
        } else {
            let mut tail = queue.split_off(position);
            let Some(target) = tail.pop_front() else {
                return Err("That track is no longer queued.".to_owned());
            };
            // The entries before the target were skipped on purpose.
            *queue = tail;
            queue.push_front(target.clone());
            target
        }
    };
    Ok(finish_jump(guild_id, target).await)
}

async fn finish_jump(guild_id: GuildId, target: Queued) -> String {
    match current_handle(guild_id).await {
        Some(handle) => {
            let _ = handle.stop();
            clear_current_track(guild_id).await;
        }
        // Nothing on air, so no track end will start the target.
        None => {
            clear_current_track(guild_id).await;
            start_if_idle(guild_id).await;
        }
    }
    format!("Jumped to · {}", target.title)
}

/// `3:45`, or `1:02:03` once a track is an hour long.
pub fn format_clock(duration: Duration) -> String {
    let total = duration.as_secs();
    if total >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            total / 3600,
            (total % 3600) / 60,
            total % 60
        )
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
        seconds = seconds
            .checked_mul(60)?
            .checked_add(part.trim().parse().ok()?)?;
    }
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

struct Prepared {
    input: Input,
    title: String,
    artist: Option<String>,
    duration: Option<Duration>,
    wide: Option<bool>,
    cover: Option<String>,
    proxy: Option<proxy::Proxy>,
    live: bool,
}

/// Turn a queued entry into playable audio. For YouTube the title, artist and
/// duration arrive with the resolved metadata.
async fn build_input(guild_id: GuildId, track: &Queued) -> anyhow::Result<Prepared> {
    match &track.source {
        Source::File(path) => Ok(Prepared {
            input: Input::from(FileInput::new(path.clone())),
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration: track.duration,
            wide: None,
            cover: None,
            proxy: None,
            live: false,
        }),
        Source::Url(url) => {
            // Checked again here: the queue can be filled from places that
            // never went through `/play`'s check.
            let allowed = reqwest::Url::parse(url)
                .map(|parsed| screen_url(&parsed).is_ok())
                .unwrap_or(false);
            anyhow::ensure!(allowed, "{url} is not a public web address");
            Ok(Prepared {
                input: Input::Lazy(Box::new(HttpRequest::new(DIRECT_HTTP.clone(), url.clone()))),
                title: track.title.clone(),
                artist: track.artist.clone(),
                duration: track.duration,
                wide: None,
                cover: None,
                proxy: None,
                live: false,
            })
        }
        Source::Youtube(video_id) => {
            // Usually prefetched; otherwise looked up alongside the stream, so
            // it costs no time. Without it the panel falls back to the video's
            // own thumbnail.
            let (resolved, info) =
                tokio::join!(resolve::resolve_cached(video_id), info_for(video_id));
            let resolved = resolved.map_err(|err| err.context(format!("resolve {video_id}")))?;
            if resolved.live {
                info!(%video_id, author = %resolved.author, "resolved live stream");
                return Ok(Prepared {
                    input: live::open(resolved.url, video_id.clone(), move || {
                        panel::flash(guild_id, "The live stream ended");
                    }),
                    title: if track.title.trim().is_empty() {
                        resolved.title
                    } else {
                        track.title.clone()
                    },
                    artist: track.artist.clone().or(info.artist).or_else(|| {
                        (!resolved.author.trim().is_empty()).then_some(resolved.author)
                    }),
                    duration: None,
                    wide: resolved.wide,
                    cover: info.cover,
                    proxy: None,
                    live: true,
                });
            }
            let stream =
                proxy::Proxy::start(proxy::Upstream::from(&resolved), Some(video_id.clone()))
                    .await
                    .map_err(|err| err.context("stream proxy"))?;
            info!(
                %video_id,
                bytes = stream.length(),
                mime = %resolved.mime,
                author = %resolved.author,
                "resolved stream"
            );
            let input = Input::Lazy(Box::new(HttpRequest::new(HTTP.clone(), stream.url())));
            // The queue's title and artist are the ones the music app shows;
            // the player's are the video's title and its channel ("Light -
            // Topic"), so they only fill a gap.
            Ok(Prepared {
                input,
                title: if track.title.trim().is_empty() {
                    resolved.title
                } else {
                    track.title.clone()
                },
                artist: track
                    .artist
                    .clone()
                    .or(info.artist)
                    .or_else(|| (!resolved.author.trim().is_empty()).then_some(resolved.author)),
                duration: resolved.duration.or(track.duration),
                wide: resolved.wide,
                cover: info.cover,
                proxy: Some(stream),
                live: false,
            })
        }
    }
}

/// Start the next track, unless something is already playing or the queue is
/// waiting out YouTube's bot check: then the new track waits with it, instead of
/// every request sending YouTube another round. The play lock makes the check
/// and the start one atomic step.
pub async fn ensure_playing(songbird: Arc<Songbird>, guild_id: GuildId) {
    remember_songbird(&songbird);
    let state = state_for(guild_id);
    let _lock = state.play_lock.lock().await;
    if state.current.lock().await.is_none() && !held_back(&state).await {
        play_next(songbird, guild_id).await;
    }
}

/// [`ensure_playing`] for someone who asked for a track to start now: it is
/// tried even while the queue waits out a bot check.
pub async fn start_now(songbird: Arc<Songbird>, guild_id: GuildId) {
    remember_songbird(&songbird);
    let state = state_for(guild_id);
    let _lock = state.play_lock.lock().await;
    if state.current.lock().await.is_none() {
        play_next(songbird, guild_id).await;
    }
}

/// Whether the next track has to wait for the retry that is already coming. A
/// file, a direct link or a stream found earlier needs nothing from YouTube's
/// player, and once any track has come through there is nothing to wait for.
async fn held_back(state: &GuildState) -> bool {
    if state.retry.lock().await.waiting.is_none() || !resolve::recently_refused() {
        return false;
    }
    next_video(state)
        .await
        .is_some_and(|video_id| !resolve::is_cached(&video_id))
}

/// Start the queue again when it stands still with tracks in it, after a bot
/// check or too many failures. `None` when there is nothing to start; otherwise
/// whether a track is on air now.
pub async fn restart(guild_id: GuildId) -> Option<bool> {
    let state = state_for(guild_id);
    if state.queue.lock().await.is_empty() || state.current.lock().await.is_some() {
        return None;
    }
    start_if_idle(guild_id).await;
    Some(state.current.lock().await.is_some())
}

/// Drop the track a queue that stands still is stuck on, and carry on with the
/// one behind it. `None` when the queue is empty, or a track is being started.
pub async fn skip_stalled(guild_id: GuildId) -> Option<Queued> {
    let state = state_for(guild_id);
    let skipped = {
        let _lock = state.play_lock.try_lock().ok()?;
        if state.current.lock().await.is_some() {
            return None;
        }
        state.queue.lock().await.pop_front()?
    };
    if let Some(songbird) = SONGBIRD.get()
        && !state.queue.lock().await.is_empty()
    {
        ensure_playing(Arc::clone(songbird), guild_id).await;
    }
    Some(skipped)
}

/// Put a track the bot check refused back at the front, and say how long to
/// wait before trying it again. `None` when every wait has been used up. A stop
/// that came in the meantime wins: the track is dropped with the queue.
async fn put_back(state: &GuildState, track: Queued, token: u64) -> Option<(Duration, u64)> {
    // Held throughout: `/stop` bumps the token before it clears the queue, so
    // the track either never goes back or is cleared with the rest.
    let current = state.play_token.lock().await;
    if *current != token {
        return None;
    }
    state.queue.lock().await.push_front(track);
    state.retry.lock().await.next()
}

/// Try the queue again after `delay`, unless something else started it, stopped
/// it or emptied it first.
///
/// Boxed because it is spawned by [`play_next`], which it calls in turn.
fn retry_later(
    songbird: Arc<Songbird>,
    guild_id: GuildId,
    state: Arc<GuildState>,
    delay: Duration,
    ticket: u64,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        tokio::time::sleep(delay).await;
        {
            let _lock = state.play_lock.lock().await;
            if !retry_is_due(&state, guild_id, ticket).await {
                return;
            }
            info!(%guild_id, "trying the queue again after a bot check");
            play_next(songbird, guild_id).await;
        }
        panel::refresh_now(guild_id).await;
    })
}

/// Whether the retry timer `ticket` still has something to do. A queue emptied
/// in the meantime is left alone, so autoplay does not fill it again.
async fn retry_is_due(state: &Arc<GuildState>, guild_id: GuildId, ticket: u64) -> bool {
    let known = QUEUES
        .get(&guild_id)
        .is_some_and(|entry| Arc::ptr_eq(entry.value(), state));
    let mut retry = state.retry.lock().await;
    if !known || retry.waiting != Some(ticket) {
        return false;
    }
    if state.queue.lock().await.is_empty() || state.current.lock().await.is_some() {
        *retry = Retry::default();
        return false;
    }
    true
}

/// Stop advancing if this many queued tracks fail in a row, so an outage or
/// bot check never burns through the whole queue and triggers autoplay storms.
const MAX_CONSECUTIVE_SKIPS: usize = 3;

/// Plays the next queued track, skipping any that cannot be prepared.
pub async fn play_next(songbird: Arc<Songbird>, guild_id: GuildId) {
    remember_songbird(&songbird);
    let state = state_for(guild_id);
    // Remember which "run" this is; a stop bumps the token and makes this run
    // drop whatever it had already begun preparing.
    let token = *state.play_token.lock().await;
    // This run is the retry, or comes before it: the timer has nothing left to do.
    state.retry.lock().await.waiting = None;
    let mut skipped = 0usize;

    loop {
        let next = state.queue.lock().await.pop_front();
        let Some(track) = next else {
            let stopped = *state.stop_requested.lock().await;
            // Never trigger autoplay after failed tracks: when YouTube is
            // refusing playback, refilling 25 related tracks only starts an
            // infinite skip storm and worsens the rate limit.
            if !stopped && skipped == 0 && settings::autoplay(guild_id).await {
                let added = refill_from_radio(guild_id).await;
                if added > 0 {
                    info!(%guild_id, added, "autoplay queued related tracks");
                    continue;
                }
            }
            *state.stop_requested.lock().await = false;
            *state.current.lock().await = None;
            *state.current_track.lock().await = None;
            *state.preparing.lock().await = false;
            *state.last_info.lock().await = None;
            *state.proxy.lock().await = None;
            info!(%guild_id, "queue drained");
            return;
        };

        let Some(call_lock) = songbird.get(guild_id) else {
            warn!(%guild_id, "no active call; dropping queued track");
            *state.current.lock().await = None;
            *state.current_track.lock().await = None;
            *state.preparing.lock().await = false;
            *state.last_info.lock().await = None;
            *state.proxy.lock().await = None;
            return;
        };

        // Name the track on the panel while its stream is still being prepared.
        // The loading card also keeps the previous track's progress off screen.
        *state.preparing.lock().await = true;
        *state.current_track.lock().await = Some(Current {
            title: track.title.clone(),
            artist: track.artist.clone(),
            duration: track.duration,
            requester: track.requester.clone(),
            video_id: track.source.video_id().map(str::to_owned),
            wide: None,
            cover: track.source.video_id().and_then(cached_cover),
            live: false,
        });

        match build_input(guild_id, &track).await {
            Ok(prepared) => {
                if *state.play_token.lock().await != token {
                    *state.current_track.lock().await = None;
                    *state.preparing.lock().await = false;
                    info!(%guild_id, "stop overtook a prepared track; dropping it");
                    return;
                }
                let volume = *state.volume.lock().await;
                let fade = settings::fade(guild_id).await;
                // A fading track starts silent, set on the track itself so not
                // one frame plays at full volume before the fade takes over.
                let start = if fade.is_zero() { volume } else { 0.0 };
                let handle = {
                    let mut call = call_lock.lock().await;
                    call.play(Track::new(prepared.input).volume(start))
                };
                if *state.play_token.lock().await != token {
                    let _ = handle.stop();
                    *state.current.lock().await = None;
                    *state.current_track.lock().await = None;
                    *state.preparing.lock().await = false;
                    *state.last_info.lock().await = None;
                    info!(%guild_id, "stop overtook a started track; stopping it");
                    return;
                }
                if fade.is_zero() {
                    let _ = handle.set_volume(volume);
                } else {
                    // Live streams have no end to fade out before.
                    let length = prepared.duration.filter(|_| !prepared.live);
                    spawn_fade(guild_id, handle.clone(), fade, length);
                }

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
                    history.push(Queued::new(
                        track.source.clone(),
                        prepared.title.clone(),
                        prepared.artist.clone(),
                        prepared.duration,
                        track.requester.clone(),
                    ));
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
                    wide: prepared.wide,
                    cover: prepared.cover,
                    live: prepared.live,
                });
                *state.last_info.lock().await = None;
                *state.preparing.lock().await = false;
                *state.retry.lock().await = Retry::default();
                // Replacing the slot drops the previous proxy, closing its listener.
                *state.proxy.lock().await = prepared.proxy;
                info!(%guild_id, source = ?track.source, title = %prepared.title, "now playing");
                prefetch_next(guild_id).await;
                return;
            }
            Err(err) => {
                let error = format!("{err:#}");
                let reason =
                    resolve::refusal(&err).unwrap_or_else(|| "it couldn't be loaded".to_owned());
                // Nothing is wrong with this track, and the next one would be
                // refused as well: keep it, and wait.
                if resolve::is_bot_refusal(&err) {
                    warn!(%guild_id, source = ?track.source, %error, "YouTube's bot check refused a track");
                    let retry = put_back(&state, track, token).await;
                    *state.current.lock().await = None;
                    *state.current_track.lock().await = None;
                    *state.preparing.lock().await = false;
                    *state.last_info.lock().await = None;
                    *state.proxy.lock().await = None;
                    if let Some((delay, ticket)) = retry {
                        info!(%guild_id, seconds = delay.as_secs(), "keeping the queue; trying again later");
                        tokio::spawn(retry_later(songbird, guild_id, state, delay, ticket));
                    } else if *state.play_token.lock().await == token {
                        warn!(%guild_id, "still refused after every retry; waiting for someone to press play");
                        panel::flash(guild_id, format!("{reason} · press play to try again"));
                    }
                    return;
                }
                warn!(%guild_id, source = ?track.source, %error, "skipping unplayable track");
                skipped += 1;
                if skipped >= MAX_CONSECUTIVE_SKIPS {
                    *state.current.lock().await = None;
                    *state.current_track.lock().await = None;
                    *state.preparing.lock().await = false;
                    *state.last_info.lock().await = None;
                    *state.proxy.lock().await = None;
                    panel::flash(
                        guild_id,
                        format!("Stopped · {skipped} tracks in a row couldn't be played"),
                    );
                    warn!(%guild_id, skipped, "stopping playback after consecutive failures");
                    return;
                }
                // Say why on the panel, so a track does not just vanish.
                panel::flash(guild_id, format!("Skipped {} · {reason}", track.title));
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

    use serenity::all::GuildId;

    use super::{
        DIRECT_HTTP, Queued, RETRY_DELAYS, Retry, Source, UrlRefusal, enqueue, enqueue_front,
        forget, format_clock, is_public_ip, move_to, parse_clock, playlist_id, put_back,
        remove_range, retry_is_due, screen_url, skip_to, state_for, youtube_id,
    };

    fn queued(title: &str) -> Queued {
        Queued::new(
            Source::Youtube(format!("id-{title}")),
            title.to_owned(),
            None,
            None,
            None,
        )
    }

    async fn titles(guild_id: GuildId) -> Vec<String> {
        state_for(guild_id)
            .queue
            .lock()
            .await
            .iter()
            .map(|track| track.title.clone())
            .collect()
    }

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

    #[test]
    fn playlist_links() {
        assert_eq!(
            playlist_id("https://music.youtube.com/playlist?list=OLAK5uy_kNhM2yaB").as_deref(),
            Some("OLAK5uy_kNhM2yaB")
        );
        assert_eq!(
            playlist_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc").as_deref(),
            Some("PLabc")
        );
        assert_eq!(
            playlist_id("https://music.youtube.com/browse/VLPLabc").as_deref(),
            Some("PLabc")
        );
        assert_eq!(
            playlist_id("https://youtube.com/playlist?list=VLPLabc").as_deref(),
            Some("PLabc")
        );
        // Radio mixes, Watch Later and Liked Songs are not collections here.
        assert_eq!(
            playlist_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMxyz"),
            None
        );
        assert_eq!(
            playlist_id("https://www.youtube.com/playlist?list=WL"),
            None
        );
        assert_eq!(
            playlist_id("https://www.youtube.com/playlist?list=LL"),
            None
        );
        // Only YouTube links carry a playlist.
        assert_eq!(playlist_id("https://example.com/playlist?list=PLabc"), None);
        assert_eq!(playlist_id("https://youtu.be/dQw4w9WgXcQ"), None);
    }

    #[test]
    fn a_refill_skips_recent_tracks_before_it_counts() {
        use crate::search::SongHit;

        let page: Vec<SongHit> = (0..49)
            .map(|index| SongHit {
                video_id: format!("r{index}"),
                title: format!("Track {index}"),
                artist: String::new(),
                duration: String::new(),
            })
            .collect();
        // The first 30 of the page were played recently.
        let seen: Vec<String> = (0..30).map(|index| format!("r{index}")).collect();

        let fresh = super::fresh_hits(page.clone(), &seen, 10);
        let ids: Vec<&str> = fresh.iter().map(|hit| hit.video_id.as_str()).collect();
        assert_eq!(ids.first(), Some(&"r30"), "the radio's order is kept");
        assert_eq!(fresh.len(), 10);

        // Asking for more than is left gives what is left, not nothing.
        assert_eq!(super::fresh_hits(page.clone(), &seen, 25).len(), 19);

        let all: Vec<String> = (0..49).map(|index| format!("r{index}")).collect();
        assert!(super::fresh_hits(page.clone(), &all, 25).is_empty());

        let mut doubled = page[..3].to_vec();
        doubled.extend(page[..3].iter().cloned());
        assert_eq!(
            super::fresh_hits(doubled, &[], 25).len(),
            3,
            "duplicates count once"
        );
    }

    #[test]
    fn the_repeat_guard_only_looks_at_the_most_recent_tracks() {
        let history: Vec<Queued> = (0..60).map(|index| queued(&format!("t{index}"))).collect();
        let ids = super::recent_ids(&history, 50);
        assert_eq!(ids.len(), 50);
        assert_eq!(ids[0], "id-t59");
        assert_eq!(ids[49], "id-t10");
        // A guard of zero remembers nothing, which is what "repeats allowed" means.
        assert!(super::recent_ids(&history, 0).is_empty());
    }

    #[tokio::test]
    async fn front_insert_keeps_order() {
        let guild = GuildId::new(9101);
        enqueue(guild, queued("old")).await;
        enqueue_front(guild, vec![queued("a"), queued("b")]).await;
        assert_eq!(titles(guild).await, ["a", "b", "old"]);
        forget(guild);
    }

    #[tokio::test]
    async fn remove_keeps_the_rest_in_order() {
        let guild = GuildId::new(9102);
        enqueue_front(guild, vec![queued("a"), queued("b"), queued("c")]).await;
        let removed = remove_range(guild, 1, 1).await.unwrap();
        assert_eq!(removed[0].title, "b");
        assert_eq!(titles(guild).await, ["a", "c"]);
        assert!(remove_range(guild, 5, 5).await.is_err());
        forget(guild);
        assert!(remove_range(guild, 0, 0).await.is_err());
    }

    #[test]
    fn fade_rises_holds_and_falls() {
        use super::fade_gain;
        let secs = Duration::from_secs;
        let ms = Duration::from_millis;
        let (fade, length) = (secs(2), Some(secs(10)));

        assert_eq!(fade_gain(secs(0), length, fade, true), 0.0);
        assert_eq!(fade_gain(secs(1), length, fade, true), 0.5);
        assert_eq!(fade_gain(secs(5), length, fade, true), 1.0);
        assert_eq!(fade_gain(secs(9), length, fade, false), 0.5);
        assert_eq!(fade_gain(secs(10), length, fade, false), 0.0);
        // Once faded in, a seek back to the start stays at full volume.
        assert_eq!(fade_gain(ms(500), length, fade, false), 1.0);
        // No length (a live stream, or a repeating track): no fade-out.
        assert_eq!(fade_gain(secs(9), None, fade, false), 1.0);
        // A track shorter than both fades never reaches full volume.
        let short = fade_gain(secs(1), Some(secs(3)), fade, true);
        assert_eq!(short, 0.5);
        // Fades off: always full.
        assert_eq!(fade_gain(secs(0), length, Duration::ZERO, true), 1.0);
    }

    #[tokio::test]
    async fn remove_range_drops_the_whole_span_or_nothing() {
        let guild = GuildId::new(9110);
        let tracks = ["a", "b", "c", "d", "e", "f"].map(queued).to_vec();
        enqueue_front(guild, tracks).await;
        let removed = remove_range(guild, 1, 3).await.unwrap();
        let removed: Vec<_> = removed.iter().map(|track| track.title.as_str()).collect();
        assert_eq!(removed, ["b", "c", "d"]);
        assert_eq!(titles(guild).await, ["a", "e", "f"]);
        // Past the end: nothing is removed.
        assert!(remove_range(guild, 1, 5).await.is_err());
        assert_eq!(titles(guild).await, ["a", "e", "f"]);
        forget(guild);
    }

    #[tokio::test]
    async fn move_reorders_the_queue() {
        let guild = GuildId::new(9103);
        enqueue_front(guild, vec![queued("a"), queued("b"), queued("c")]).await;
        move_to(guild, 0, 2).await.unwrap();
        assert_eq!(titles(guild).await, ["b", "c", "a"]);
        move_to(guild, 2, 0).await.unwrap();
        assert_eq!(titles(guild).await, ["a", "b", "c"]);
        assert!(move_to(guild, 0, 9).await.is_err());
        forget(guild);
    }

    #[tokio::test]
    async fn skip_to_keeps_the_tracks_in_between() {
        let guild = GuildId::new(9104);
        enqueue_front(
            guild,
            vec![queued("a"), queued("b"), queued("c"), queued("d")],
        )
        .await;
        let target = skip_to(guild, 3).await.unwrap();
        assert_eq!(target.title, "d");
        assert_eq!(titles(guild).await, ["d", "a", "b", "c"]);
        forget(guild);
    }

    #[tokio::test]
    async fn jump_skips_or_keeps_the_tracks_before_the_target() {
        let guild = GuildId::new(9105);
        let tracks = vec![queued("a"), queued("b"), queued("c")];
        let target = tracks[2].id;
        enqueue_front(guild, tracks).await;
        let message = super::jump(guild, target, true).await.unwrap();
        assert_eq!(message, "Jumped to · c");
        assert_eq!(titles(guild).await, ["c"]);
        forget(guild);

        let guild = GuildId::new(9106);
        let tracks = vec![queued("a"), queued("b"), queued("c")];
        let target = tracks[2].id;
        enqueue_front(guild, tracks).await;
        super::jump(guild, target, false).await.unwrap();
        assert_eq!(titles(guild).await, ["c", "a", "b"]);
        forget(guild);
    }

    #[tokio::test]
    async fn jump_by_id_survives_a_shifted_queue() {
        let guild = GuildId::new(9109);
        let tracks = vec![queued("a"), queued("b"), queued("c")];
        let stale = tracks[2].id;
        let gone = tracks[0].id;
        enqueue_front(guild, tracks).await;
        // The menu was drawn when "c" was third; a removal shifts it to second.
        remove_range(guild, 0, 0).await.unwrap();
        assert_eq!(titles(guild).await, ["b", "c"]);
        let message = super::jump(guild, stale, false).await.unwrap();
        assert_eq!(message, "Jumped to · c");
        assert_eq!(titles(guild).await, ["c", "b"]);
        assert_eq!(
            super::jump(guild, gone, true).await.unwrap_err(),
            "That track is no longer queued."
        );
        forget(guild);
    }

    #[tokio::test]
    async fn all_returns_more_than_the_panel_snapshot() {
        let guild = GuildId::new(9107);
        for index in 0..35 {
            enqueue(guild, queued(&format!("t{index}"))).await;
        }
        assert_eq!(super::all(guild).await.len(), 35);
        assert_eq!(super::snapshot(guild).await.queue.len(), 30);
        forget(guild);
    }

    #[tokio::test]
    async fn reset_clears_the_transition_state() {
        let guild = GuildId::new(9108);
        let state = state_for(guild);
        *state.preparing.lock().await = true;
        *state.last_info.lock().await = Some((Duration::from_secs(42), true, true));

        super::reset_current(guild).await;

        assert!(!*state.preparing.lock().await);
        assert!(state.last_info.lock().await.is_none());
        forget(guild);
    }

    #[test]
    fn retries_wait_longer_each_time_and_then_stop() {
        let mut retry = Retry::default();
        let mut tickets = Vec::new();
        for delay in RETRY_DELAYS {
            let (wait, ticket) = retry.next().expect("another try");
            assert_eq!(wait, delay);
            assert_eq!(retry.waiting, Some(ticket));
            assert!(!tickets.contains(&ticket));
            tickets.push(ticket);
        }
        assert!(retry.next().is_none());
        assert_eq!(retry.waiting, None);
        // Someone who presses play after that gets the short wait again.
        assert_eq!(retry.next().map(|(wait, _)| wait), Some(RETRY_DELAYS[0]));
    }

    #[tokio::test]
    async fn a_refused_track_goes_back_to_the_front() {
        let guild = GuildId::new(9120);
        let state = state_for(guild);
        enqueue(guild, queued("b")).await;

        let (_, ticket) = put_back(&state, queued("a"), 0).await.expect("a retry");
        assert_eq!(titles(guild).await, ["a", "b"]);
        assert!(super::snapshot(guild).await.retrying);
        assert!(retry_is_due(&state, guild, ticket).await);
        // A timer from an earlier wait does nothing.
        assert!(!retry_is_due(&state, guild, ticket + 1).await);
        assert!(super::snapshot(guild).await.retrying);
        forget(guild);
        // Nor does one for a server the bot has left.
        assert!(!retry_is_due(&state, guild, ticket).await);
        forget(guild);
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_and_drops_the_refused_track() {
        let guild = GuildId::new(9121);
        let state = state_for(guild);
        let (_, ticket) = put_back(&state, queued("a"), 0).await.expect("a retry");
        super::bump_play_token(guild).await;
        assert!(!super::snapshot(guild).await.retrying);
        assert!(!retry_is_due(&state, guild, ticket).await);

        // The stop came while the track was still being asked for.
        super::clear(guild).await;
        assert!(put_back(&state, queued("a"), 0).await.is_none());
        assert!(titles(guild).await.is_empty());
        assert!(!super::snapshot(guild).await.retrying);
        forget(guild);
    }

    #[tokio::test]
    async fn a_retry_leaves_an_emptied_queue_alone() {
        let guild = GuildId::new(9122);
        let state = state_for(guild);
        let (_, ticket) = put_back(&state, queued("a"), 0).await.expect("a retry");
        super::clear(guild).await;
        assert!(!retry_is_due(&state, guild, ticket).await);
        assert!(!super::snapshot(guild).await.retrying);
        forget(guild);
    }

    #[tokio::test]
    async fn skipping_a_queue_that_stands_still_drops_its_first_track() {
        let guild = GuildId::new(9123);
        let state = state_for(guild);
        assert!(super::skip_stalled(guild).await.is_none());
        enqueue_front(guild, vec![queued("a"), queued("b")]).await;

        // A track that is being started is not one the queue is stuck on.
        let starting = state.play_lock.lock().await;
        assert!(super::skip_stalled(guild).await.is_none());
        drop(starting);

        let skipped = super::skip_stalled(guild).await.expect("skipped");
        assert_eq!(skipped.title, "a");
        assert_eq!(titles(guild).await, ["b"]);
        forget(guild);
    }

    fn public(ip: &str) -> bool {
        is_public_ip(ip.parse().expect("an address"))
    }

    #[test]
    fn private_and_special_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "127.8.8.8",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "240.0.0.1",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            // IPv4 inside IPv6.
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::ffff:192.168.0.1",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::1",
        ] {
            assert!(!public(ip), "{ip} must not be public");
        }
    }

    #[test]
    fn ordinary_addresses_are_public() {
        for ip in [
            "8.8.8.8",
            "93.184.216.34",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "11.0.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "2a00:1450:4001::200e",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert!(public(ip), "{ip} must be public");
        }
    }

    fn screened(raw: &str) -> Result<Option<String>, UrlRefusal> {
        screen_url(&reqwest::Url::parse(raw).expect("a url"))
    }

    #[test]
    fn links_to_this_machine_or_network_are_refused() {
        for raw in [
            "http://127.0.0.1/a.mp3",
            "http://127.0.0.1:8080/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/latest/meta-data",
            "http://169.254.169.254/latest/meta-data",
            "http://10.1.2.3/",
            "http://192.168.0.1/",
            "http://2130706433/",
            "http://0x7f.1/",
            "http://0/",
            "http://localhost/",
            "http://LOCALHOST:3000/",
            "http://localhost./",
            "http://app.localhost/",
            "http://printer.local/",
            "http://metadata.google.internal/",
            "http://router/",
            "http://nas.lan/",
        ] {
            assert_eq!(screened(raw), Err(UrlRefusal::Private), "{raw}");
        }
    }

    #[test]
    fn only_web_links_with_a_host_are_accepted() {
        assert_eq!(screened("ftp://example.com/a.mp3"), Err(UrlRefusal::NotWeb));
        assert_eq!(screened("file:///etc/passwd"), Err(UrlRefusal::NotWeb));
        assert_eq!(
            screened("https://example.com/a.mp3"),
            Ok(Some("example.com".to_owned()))
        );
        assert_eq!(screened("http://93.184.216.34/a.mp3"), Ok(None));
        assert_eq!(screened("http://[2606:4700:4700::1111]/"), Ok(None));
    }

    /// A server that answers every request with `reply`, and counts them.
    async fn answering(reply: String) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut buffer = [0u8; 2048];
                let _ = socket.read(&mut buffer).await;
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (port, hits)
    }

    #[tokio::test]
    async fn a_redirect_to_a_private_address_is_not_followed() {
        for target in [
            "http://169.254.169.254/latest/meta-data",
            "http://[::ffff:127.0.0.1]:9/",
            "http://localhost:9/",
            "ftp://example.com/a.mp3",
        ] {
            let (port, hits) = answering(format!(
                "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ))
            .await;
            let err = DIRECT_HTTP
                .get(format!("http://127.0.0.1:{port}/"))
                .send()
                .await
                .expect_err(target);
            assert!(err.is_redirect(), "{target}: {err}");
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_this_machine_is_not_connected_to() {
        let (port, hits) =
            answering("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_owned()).await;
        let result = DIRECT_HTTP
            .get(format!("http://localhost:{port}/"))
            .send()
            .await;
        assert!(result.is_err());
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
