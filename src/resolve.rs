//! YouTube Music stream resolution through guest `player` clients.
//!
//! This is the approach from `ytmusic-rs`, as used in refryt: ask
//! YouTube's own API as the VISIONOS client and it answers with direct stream
//! URLs — no signature cipher, no `n` challenge, no PO token, and no process
//! to spawn.
//!
//! VISIONOS streams are often cut off with `403` after the first ~1 MiB, about
//! a minute of audio. `IOS_PRODUCER` is the fallback: it answers the same way
//! and its streams keep going. After a cutoff VISIONOS is left alone for a
//! while ([`note_visionos_cutoff`]).
//!
//! The returned URLs are throttled when fetched in a single unranged GET, so
//! they must be served through `proxy.rs`, which reads them in ranges.
//!
//! VISIONOS refuses live streams. When it says no, the iOS client is asked
//! too: for a live stream it answers with AAC formats served as 5-second
//! segments, which `live.rs` plays.

use std::future::Future;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dashmap::DashMap;
use reqwest::Client;
use serde_json::{Value, json};
use tracing::{debug, info};

const BASE: &str = "https://www.youtube.com";

const VISIONOS_NAME: &str = "VISIONOS";
const VISIONOS_ID: &str = "101";
const VISIONOS_VERSION: &str = "1.02";
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) \
AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

const PRODUCER_NAME: &str = "IOS_PRODUCER";
const PRODUCER_ID: &str = "92";
const PRODUCER_VERSION: &str = "0.147.945";
pub const IOS_PRODUCER_USER_AGENT: &str =
    "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";

const IOS_NAME: &str = "IOS";
const IOS_ID: &str = "5";
const IOS_VERSION: &str = "20.10.4";
pub const IOS_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
/// AAC-LC first: symphonia decodes LC but not HE-AAC (139).
const LIVE_ITAGS: [u64; 2] = [140, 139];

/// How long VISIONOS is skipped after one of its streams was cut off.
const VISIONOS_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// How long a node has to answer before the next one named in `mn=` is tried.
pub const STREAM_DEADLINE: Duration = Duration::from_secs(6);
/// Alternate nodes tried at most, so a dead host cannot stall a track start.
const MAX_MIRRORS: usize = 3;
/// How long a track resolved for the queue's confirmation stays usable for
/// the playback that follows it.
const RECENT_TTL: Duration = Duration::from_secs(120);

/// One client for every player request: `Client` clones share the connection
/// pool, so a track start does not pay for a fresh TLS handshake.
static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("cannot build the HTTP client")
});

/// What the guest clients share across requests.
static SESSION: Session = Session::new();

/// Streams resolved a moment ago, by video id. Pasting a link resolves it to
/// name the track; playing it a moment later would ask the player again.
static RECENT: LazyLock<DashMap<String, (Instant, Resolved)>> = LazyLock::new(DashMap::new);

#[derive(Clone)]
pub struct Resolved {
    pub url: String,
    pub mime: String,
    pub length: u64,
    pub title: String,
    pub author: String,
    pub duration: Option<Duration>,
    /// Whether the video is wider than 4:3, from its video formats. `None`
    /// when the answer lists none.
    pub wide: Option<bool>,
    /// A live stream: `url` gives 5-second segments, and `length` is 0.
    pub live: bool,
    /// The `User-Agent` the stream's host expects: the client that asked for
    /// the URL.
    pub user_agent: &'static str,
    pub itag: Option<u64>,
    /// Asked as VISIONOS, whose streams YouTube cuts off past the first MiB.
    pub is_visionos: bool,
}

/// The player said no, with a reason meant for people ("Video unavailable",
/// "This video is not available in your country"). Unlike a network or parse
/// failure, that reason is worth showing.
#[derive(Debug)]
pub struct Refused {
    pub video_id: String,
    pub status: String,
    pub reason: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "player refused {}: {} {}",
            self.video_id, self.status, self.reason
        )
    }
}

impl std::error::Error for Refused {}

/// The player answered but listed no audio stream with a direct URL.
#[derive(Debug)]
pub struct NoAudioStream {
    pub video_id: String,
}

impl std::fmt::Display for NoAudioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no direct audio stream for {}", self.video_id)
    }
}

impl std::error::Error for NoAudioStream {}

/// Whether YouTube refused the request with its bot-check gate (`LOGIN_REQUIRED`
/// / "Sign in to confirm you're not a bot"). Retrying dozens of queued tracks
/// right away only worsens the IP flag, so callers stop advancing on this.
pub fn is_bot_refusal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Refused>().is_some_and(|refused| {
        refused.status == "LOGIN_REQUIRED" && refused.reason.contains("not a bot")
    })
}

/// The refusal's reason in words a listener understands, if the error is one.
pub fn refusal(err: &anyhow::Error) -> Option<String> {
    let refused = err.downcast_ref::<Refused>()?;
    let reason = refused.reason.trim();
    Some(if reason.contains("not a bot") {
        // YouTube's bot check speaks to a person who could sign in; here
        // nobody can, so say what it means.
        "YouTube is refusing the bot right now".to_owned()
    } else if reason.is_empty() {
        "it can't be played".to_owned()
    } else {
        reason.trim_end_matches('.').to_owned()
    })
}

pub fn client() -> Result<Client> {
    Ok(CLIENT.clone())
}

/// Tell the resolver that a VISIONOS stream was cut off with `403`: it is
/// skipped for the next half hour, and the visitor it was tied to dropped.
pub fn note_visionos_cutoff() {
    SESSION.note_cutoff(Instant::now());
    info!("VISIONOS streams are being cut off; using IOS_PRODUCER for a while");
}

/// Which guest client a request is made as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guest {
    Visionos,
    IosProducer,
}

/// What a client says about itself in the headers of a `player` request.
struct Identity {
    id: &'static str,
    version: &'static str,
    agent: &'static str,
    /// Only the web-like VISIONOS client sends an `Origin`; the iOS apps do
    /// not, and the producer one is refused when it does.
    origin: bool,
}

impl Guest {
    fn identity(self) -> Identity {
        match self {
            Self::Visionos => Identity {
                id: VISIONOS_ID,
                version: VISIONOS_VERSION,
                agent: USER_AGENT,
                origin: true,
            },
            Self::IosProducer => Identity {
                id: PRODUCER_ID,
                version: PRODUCER_VERSION,
                agent: IOS_PRODUCER_USER_AGENT,
                origin: false,
            },
        }
    }
}

/// The visitor adopted across requests (per guest client), and when VISIONOS
/// may be tried again.
struct Session {
    visionos_visitor: Mutex<Option<String>>,
    producer_visitor: Mutex<Option<String>>,
    visionos_until: Mutex<Option<Instant>>,
}

impl Session {
    const fn new() -> Self {
        Self {
            visionos_visitor: Mutex::new(None),
            producer_visitor: Mutex::new(None),
            visionos_until: Mutex::new(None),
        }
    }

    fn slot(&self, guest: Guest) -> &Mutex<Option<String>> {
        match guest {
            Guest::Visionos => &self.visionos_visitor,
            Guest::IosProducer => &self.producer_visitor,
        }
    }

    fn visitor(&self, guest: Guest) -> Option<String> {
        self.slot(guest)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn adopt(&self, guest: Guest, visitor: String) {
        *self
            .slot(guest)
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(visitor);
    }

    fn clear_visitor(&self, guest: Guest) {
        *self
            .slot(guest)
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn cooling(&self, now: Instant) -> bool {
        self.visionos_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|until| now < until)
    }

    fn note_cutoff(&self, now: Instant) {
        *self
            .visionos_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(now + VISIONOS_COOLDOWN);
        self.clear_visitor(Guest::Visionos);
    }
}

/// Resolve a video id to a playable audio stream.
pub async fn resolve(video_id: &str) -> Result<Resolved> {
    let err = match resolve_recorded(video_id).await {
        Ok(resolved) => return Ok(resolved),
        Err(err) => err,
    };
    // Only a refusal or a missing stream is worth a second request: a live
    // stream looks like either to VISIONOS. A network failure or a timeout
    // keeps its error.
    if !wants_live_check(&err) {
        return Err(err);
    }
    match resolve_live(video_id).await {
        Ok(Some(live)) => Ok(live),
        _ => Err(err),
    }
}

fn wants_live_check(err: &anyhow::Error) -> bool {
    // Live streams return UNPLAYABLE or no direct audio stream to VISIONOS,
    // never LOGIN_REQUIRED; skip the extra iOS player hit on login/bot gates.
    err.downcast_ref::<Refused>()
        .is_some_and(|refused| refused.status != "LOGIN_REQUIRED")
        || err.downcast_ref::<NoAudioStream>().is_some()
}

/// [`resolve`], but a stream resolved a moment ago for the same video (to name
/// it in the queue) is used once instead of asking the player again.
pub async fn resolve_cached(video_id: &str) -> Result<Resolved> {
    if let Some(recent) = take_recent(video_id) {
        debug!(%video_id, "using the stream resolved a moment ago");
        return Ok(recent);
    }
    resolve(video_id).await
}

/// Keep `resolved` for the playback that follows the request.
pub fn remember(video_id: &str, resolved: &Resolved) {
    remember_at(&RECENT, video_id, resolved, Instant::now());
}

fn take_recent(video_id: &str) -> Option<Resolved> {
    take_at(&RECENT, video_id, Instant::now())
}

fn remember_at(
    map: &DashMap<String, (Instant, Resolved)>,
    video_id: &str,
    resolved: &Resolved,
    now: Instant,
) {
    map.retain(|_, (at, _)| now.saturating_duration_since(*at) < RECENT_TTL);
    map.insert(video_id.to_owned(), (now, resolved.clone()));
}

fn take_at(
    map: &DashMap<String, (Instant, Resolved)>,
    video_id: &str,
    now: Instant,
) -> Option<Resolved> {
    let (_, (at, resolved)) = map.remove(video_id)?;
    (now.saturating_duration_since(at) < RECENT_TTL).then_some(resolved)
}

/// The live stream behind `video_id`, through the iOS client, or `None` when
/// it is not live.
pub async fn resolve_live(video_id: &str) -> Result<Option<Resolved>> {
    let response = ios_player(&client()?, video_id).await?;
    if playability(&response) != "OK"
        || response
            .pointer("/videoDetails/isLive")
            .and_then(Value::as_bool)
            != Some(true)
    {
        return Ok(None);
    }
    pick_live(&response, video_id).map(Some)
}

async fn resolve_recorded(video_id: &str) -> Result<Resolved> {
    let client = client()?;
    let mut resolved =
        resolve_recorded_via(&SESSION, Instant::now(), video_id, |guest, visitor| {
            let client = client.clone();
            let video_id = video_id.to_owned();
            async move { player(&client, guest, &video_id, visitor.as_deref()).await }
        })
        .await?;

    // A node that does not answer in time is replaced by another one YouTube
    // lists for the same stream, before the proxy ever depends on it.
    let agent = resolved.user_agent;
    resolved.url = failover_url(resolved.url, |candidate| {
        let client = client.clone();
        async move { probe_first_byte_with_ua(&client, &candidate, agent).await }
    })
    .await;
    Ok(resolved)
}

/// Ask the guest clients in order until one gives a stream: VISIONOS first,
/// unless it is cooling down after a cutoff, then IOS_PRODUCER.
async fn resolve_recorded_via<F, Fut>(
    session: &Session,
    now: Instant,
    video_id: &str,
    fetch: F,
) -> Result<Resolved>
where
    F: Fn(Guest, Option<String>) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let guests: &[Guest] = if session.cooling(now) {
        &[Guest::IosProducer]
    } else {
        &[Guest::Visionos, Guest::IosProducer]
    };

    let mut errors = Vec::new();
    for &guest in guests {
        match attempt(session, guest, video_id, &fetch).await {
            Ok(resolved) => return Ok(resolved),
            Err(err) => {
                debug!(%video_id, ?guest, error = %err, "guest client did not give a stream");
                errors.push(err);
            }
        }
    }

    // A refusal is the one error with something to say; otherwise the first
    // client's error is the most telling.
    let at = errors
        .iter()
        .position(|err| {
            err.downcast_ref::<Refused>().is_some() || err.downcast_ref::<NoAudioStream>().is_some()
        })
        .unwrap_or_default()
        .min(errors.len().saturating_sub(1));
    Err(errors.swap_remove(at))
}

/// One guest client's try, with the visitor handling: send the adopted visitor,
/// and on `LOGIN_REQUIRED` retry once as the visitor the refusal hands out,
/// adopting it only when that works, so an age gate cannot replace a visitor
/// that was fine. If a bot check still refuses after retrying, drop the burned
/// visitor so later requests start fresh.
async fn attempt<F, Fut>(
    session: &Session,
    guest: Guest,
    video_id: &str,
    fetch: &F,
) -> Result<Resolved>
where
    F: Fn(Guest, Option<String>) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let visitor = session.visitor(guest);
    let mut response = fetch(guest, visitor.clone()).await?;

    if playability(&response) == "LOGIN_REQUIRED"
        && let Some(issued) = response
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)
            .filter(|issued| visitor.as_deref() != Some(*issued))
            .map(str::to_owned)
    {
        let retry = fetch(guest, Some(issued.clone())).await?;
        if playability(&retry) == "OK" {
            session.adopt(guest, issued);
        }
        response = retry;
    }

    let status = playability(&response);
    if status == "OK" {
        return pick(&response, video_id, guest);
    }
    let reason = response
        .pointer("/playabilityStatus/reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status == "LOGIN_REQUIRED" && reason.contains("not a bot") {
        session.clear_visitor(guest);
    }
    Err(Refused {
        video_id: video_id.to_owned(),
        status: status.to_owned(),
        reason: reason.to_owned(),
    }
    .into())
}

fn playability(response: &Value) -> &str {
    response
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
}

fn player_body(guest: Guest, video_id: &str, visitor: Option<&str>) -> Value {
    let mut client_context = match guest {
        Guest::Visionos => json!({
            "hl": "en",
            "gl": "US",
            "clientName": VISIONOS_NAME,
            "clientVersion": VISIONOS_VERSION,
            "userAgent": USER_AGENT,
            "deviceMake": "Apple",
            "deviceModel": "RealityDevice17,1",
            "osName": "visionOS",
            "osVersion": "26.5.23O471",
            "utcOffsetMinutes": 0,
        }),
        Guest::IosProducer => json!({
            "hl": "en",
            "gl": "US",
            "clientName": PRODUCER_NAME,
            "clientVersion": PRODUCER_VERSION,
            "userAgent": IOS_PRODUCER_USER_AGENT,
            "deviceMake": "Apple",
            "deviceModel": "iPhone16,2",
            "osName": "iPhone",
            "osVersion": "18.3.2.22D82",
        }),
    };
    if let Some(visitor) = visitor {
        client_context["visitorData"] = json!(visitor);
    }

    let mut body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": client_context,
            "user": { "lockedSafetyMode": false },
            "request": { "useSsl": true },
        },
    });
    if guest == Guest::Visionos {
        body["playbackContext"] = json!({
            "contentPlaybackContext": { "html5Preference": "HTML5_PREF_WANTS" }
        });
    }
    body
}

async fn player(
    client: &Client,
    guest: Guest,
    video_id: &str,
    visitor: Option<&str>,
) -> Result<Value> {
    let body = player_body(guest, video_id, visitor);
    send(client, &body, &guest.identity(), visitor).await
}

async fn ios_player(client: &Client, video_id: &str) -> Result<Value> {
    let body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": {
                "hl": "en",
                "gl": "US",
                "clientName": IOS_NAME,
                "clientVersion": IOS_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
                "userAgent": IOS_USER_AGENT,
            },
        },
    });
    let identity = Identity {
        id: IOS_ID,
        version: IOS_VERSION,
        agent: IOS_USER_AGENT,
        origin: true,
    };
    send(client, &body, &identity, None).await
}

/// The headers of a `player` request as `identity`.
fn request_headers(identity: &Identity, visitor: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Content-Type", "application/json".to_owned()),
        ("User-Agent", identity.agent.to_owned()),
        ("X-Youtube-Client-Name", identity.id.to_owned()),
        ("X-Youtube-Client-Version", identity.version.to_owned()),
    ];
    if identity.origin {
        headers.push(("Origin", BASE.to_owned()));
    }
    if let Some(visitor) = visitor {
        headers.push(("X-Goog-Visitor-Id", visitor.to_owned()));
    }
    headers
}

/// POST a `player` request as the client named by `identity`.
async fn send(
    client: &Client,
    body: &Value,
    identity: &Identity,
    visitor: Option<&str>,
) -> Result<Value> {
    let mut request = client.post(format!(
        "{BASE}/youtubei/v1/player?prettyPrint=false&alt=json"
    ));
    for (name, value) in request_headers(identity, visitor) {
        request = request.header(name, value);
    }

    let response = request
        .json(body)
        .send()
        .await
        .context("cannot reach YouTube")?;
    let status = response.status();
    if !status.is_success() {
        bail!("the player request failed with {status}");
    }
    response
        .json()
        .await
        .context("the player response is not JSON")
}

/// Prefer Opus, then the highest bitrate. A format without a direct URL or a
/// known length is skipped: the proxy needs the length to answer ranges.
fn pick(response: &Value, video_id: &str, guest: Guest) -> Result<Resolved> {
    let formats = response
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .ok_or_else(|| NoAudioStream {
            video_id: video_id.to_owned(),
        })?;

    let mut best: Option<(u64, &Value)> = None;
    for format in formats {
        let Some(mime) = format.get("mimeType").and_then(Value::as_str) else {
            continue;
        };
        if !mime.starts_with("audio/") {
            continue;
        }
        if format.get("url").and_then(Value::as_str).is_none() {
            continue;
        }
        if format
            .get("contentLength")
            .and_then(Value::as_str)
            .and_then(|length| length.parse::<u64>().ok())
            .is_none()
        {
            continue;
        }
        let bitrate = format.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
        let score = u64::from(mime.contains("opus")) * 1_000_000 + bitrate;
        if best.is_none_or(|(current, _)| score > current) {
            best = Some((score, format));
        }
    }

    let (_, format) = best.ok_or_else(|| NoAudioStream {
        video_id: video_id.to_owned(),
    })?;
    let mime = format["mimeType"]
        .as_str()
        .unwrap_or("audio/webm")
        .split(';')
        .next()
        .unwrap_or("audio/webm")
        .trim()
        .to_owned();

    Ok(Resolved {
        url: format["url"]
            .as_str()
            .context("the chosen format lost its url")?
            .to_owned(),
        mime,
        length: format["contentLength"]
            .as_str()
            .and_then(|length| length.parse().ok())
            .context("the chosen format lost its length")?,
        title: response
            .pointer("/videoDetails/title")
            .and_then(Value::as_str)
            .unwrap_or(video_id)
            .to_owned(),
        author: response
            .pointer("/videoDetails/author")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        // Live streams report 0 (or nothing); the panel then draws no bar.
        duration: length_seconds(response),
        wide: wide(formats),
        live: false,
        user_agent: guest.identity().agent,
        itag: format.get("itag").and_then(Value::as_u64),
        is_visionos: guest == Guest::Visionos,
    })
}

/// The live AAC format, which has a URL but no length: each fetch of it is
/// one segment, picked with `&sq=`.
fn pick_live(response: &Value, video_id: &str) -> Result<Resolved> {
    let formats = response
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .with_context(|| format!("no live formats for {video_id}"))?;
    let format = LIVE_ITAGS
        .iter()
        .find_map(|itag| {
            formats.iter().find(|format| {
                format.get("itag").and_then(Value::as_u64) == Some(*itag)
                    && format.get("url").and_then(Value::as_str).is_some()
            })
        })
        .with_context(|| format!("no live audio for {video_id}"))?;
    Ok(Resolved {
        url: format["url"].as_str().unwrap_or_default().to_owned(),
        mime: "audio/mp4".to_owned(),
        length: 0,
        title: response
            .pointer("/videoDetails/title")
            .and_then(Value::as_str)
            .unwrap_or(video_id)
            .to_owned(),
        author: response
            .pointer("/videoDetails/author")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        duration: None,
        // Live streams are broadcast 16:9.
        wide: Some(true),
        live: true,
        user_agent: IOS_USER_AGENT,
        itag: format.get("itag").and_then(Value::as_u64),
        is_visionos: false,
    })
}

/// The node name in a `rrN---<node>.googlevideo.com` host, with the part
/// before it (`rrN`).
fn split_host(host: &str) -> Option<(&str, &str)> {
    let (prefix, node) = host.strip_suffix(".googlevideo.com")?.split_once("---")?;
    let digits = prefix
        .strip_prefix("rr")
        .or_else(|| prefix.strip_prefix('r'))?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some((prefix, node))
}

/// A node name that is safe to put into a host name.
fn valid_node(node: &str) -> bool {
    !node.is_empty()
        && node.len() <= 48
        && node
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The other nodes YouTube lists in the URL's `mn=` parameter, apart from the
/// one the URL already points at.
pub fn mn_mirrors(url: &str) -> Vec<String> {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return Vec::new();
    };
    let current = parsed
        .host_str()
        .and_then(split_host)
        .map(|(_, node)| node.to_owned());
    let Some((_, listed)) = parsed.query_pairs().find(|(name, _)| name == "mn") else {
        return Vec::new();
    };
    let mut nodes: Vec<String> = Vec::new();
    for node in listed.split(',').map(str::trim) {
        if valid_node(node) && current.as_deref() != Some(node) && !nodes.iter().any(|n| n == node)
        {
            nodes.push(node.to_owned());
        }
    }
    nodes
}

/// `url` on another node: `rr3---sn-a.googlevideo.com` becomes
/// `rr3---<node>.googlevideo.com`. `None` for a URL that is not on such a host.
pub fn mirror_url(url: &str, node: &str) -> Option<String> {
    if !valid_node(node) {
        return None;
    }
    let mut parsed = reqwest::Url::parse(url).ok()?;
    let (prefix, _) = split_host(parsed.host_str()?)?;
    let host = format!("{prefix}---{node}.googlevideo.com");
    parsed.set_host(Some(&host)).ok()?;
    Some(parsed.into())
}

/// The URLs of the alternate nodes for `url`, best first.
pub fn mirror_candidates(url: &str) -> Vec<String> {
    mn_mirrors(url)
        .iter()
        .filter_map(|node| mirror_url(url, node))
        .take(MAX_MIRRORS)
        .collect()
}

/// The first of `candidates` for which `attempt` gives something, with that
/// candidate.
pub async fn first_answering<T, F, Fut>(
    candidates: Vec<String>,
    mut attempt: F,
) -> Option<(String, T)>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    for candidate in candidates {
        if let Some(found) = attempt(candidate.clone()).await {
            return Some((candidate, found));
        }
    }
    None
}

/// `url` if its node answers, else the first mirror that does, else `url`
/// again: the proxy still has its own recovery.
async fn failover_url<F, Fut>(url: String, probe: F) -> String
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = bool>,
{
    if probe(url.clone()).await {
        return url;
    }
    let mirrors = mirror_candidates(&url);
    if mirrors.is_empty() {
        return url;
    }
    match first_answering(mirrors, |candidate| {
        let answered = probe(candidate);
        async move { answered.await.then_some(()) }
    })
    .await
    {
        Some((mirror, ())) => {
            info!(%mirror, "the stream's node was silent; using a mirror");
            mirror
        }
        None => url,
    }
}

/// Whether `url` answers a one-byte range with a byte inside
/// [`STREAM_DEADLINE`], as a client with user agent `agent`.
pub async fn probe_first_byte_with_ua(client: &Client, url: &str, agent: &str) -> bool {
    let probe = async {
        let mut response = client
            .get(url)
            .header("Range", "bytes=0-0")
            .header("User-Agent", agent)
            .header("Accept-Encoding", "identity")
            .send()
            .await
            .ok()?;
        if !matches!(response.status().as_u16(), 200 | 206) {
            return None;
        }
        response
            .chunk()
            .await
            .ok()
            .flatten()
            .filter(|c| !c.is_empty())
    };
    matches!(
        tokio::time::timeout(STREAM_DEADLINE, probe).await,
        Ok(Some(_))
    )
}

/// Read the shape of the picture from the largest video format, so the panel
/// can show a cover that fits it.
fn wide(formats: &[Value]) -> Option<bool> {
    let (width, height) = formats
        .iter()
        .filter(|format| {
            format
                .get("mimeType")
                .and_then(Value::as_str)
                .is_some_and(|mime| mime.starts_with("video/"))
        })
        .filter_map(|format| {
            Some((
                format.get("width").and_then(Value::as_u64)?,
                format.get("height").and_then(Value::as_u64)?,
            ))
        })
        .filter(|(width, height)| *width > 0 && *height > 0)
        .max_by_key(|(width, height)| width * height)?;
    // Halfway between 4:3 (1.33) and 16:9 (1.78).
    Some(width * 100 / height > 155)
}

fn length_seconds(response: &Value) -> Option<Duration> {
    let seconds = response
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse::<u64>().ok())
                .or_else(|| value.as_u64())
        })
        .filter(|seconds| *seconds > 0)?;
    Some(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use dashmap::DashMap;
    use serde_json::json;

    use super::{
        Guest, IOS_PRODUCER_USER_AGENT, Identity, RECENT_TTL, Refused, Resolved, Session,
        USER_AGENT, failover_url, is_bot_refusal, mirror_candidates, mirror_url, mn_mirrors, pick,
        player_body, refusal, remember_at, request_headers, resolve_recorded_via, take_at,
        wants_live_check,
    };

    #[test]
    fn the_largest_video_format_decides_the_shape() {
        let formats = |sizes: &[(u64, u64)]| -> Vec<serde_json::Value> {
            let mut formats = vec![json!({ "mimeType": "audio/webm; codecs=\"opus\"" })];
            for (width, height) in sizes {
                formats.push(json!({ "mimeType": "video/mp4", "width": width, "height": height }));
            }
            formats
        };
        assert_eq!(
            super::wide(&formats(&[(426, 240), (1920, 1080)])),
            Some(true)
        );
        assert_eq!(
            super::wide(&formats(&[(320, 240), (640, 480)])),
            Some(false)
        );
        assert_eq!(super::wide(&formats(&[(1080, 1080)])), Some(false));
        assert_eq!(super::wide(&formats(&[])), None);
    }

    #[test]
    fn a_live_stream_picks_aac_lc_and_has_no_length() {
        let response = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "title": "lofi radio",
                "author": "Lofi Girl",
                "lengthSeconds": "0",
                "isLive": true,
            },
            "streamingData": {
                "adaptiveFormats": [
                    { "itag": 139, "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"", "url": "he" },
                    { "itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "url": "lc" },
                    { "itag": 299, "mimeType": "video/mp4", "url": "video" },
                ],
            },
        });
        let live = super::pick_live(&response, "id").expect("live");
        assert!(live.live);
        assert_eq!(live.url, "lc");
        assert_eq!(live.title, "lofi radio");
        assert_eq!(live.author, "Lofi Girl");
        assert_eq!(live.duration, None);

        // Without 140 it falls back to 139 rather than giving up.
        let mut only_he = response.clone();
        only_he["streamingData"]["adaptiveFormats"]
            .as_array_mut()
            .expect("formats")
            .retain(|format| format["itag"] != 140);
        assert_eq!(super::pick_live(&only_he, "id").expect("live").url, "he");
    }

    #[test]
    fn refusals_keep_a_reason_people_can_read() {
        let refused = |reason: &str| -> anyhow::Error {
            super::Refused {
                video_id: "id".to_owned(),
                status: "UNPLAYABLE".to_owned(),
                reason: reason.to_owned(),
            }
            .into()
        };
        assert_eq!(
            super::refusal(&refused("Video unavailable.")).as_deref(),
            Some("Video unavailable")
        );
        // The queue wraps the error in context; the reason must survive it.
        let wrapped = refused("This video is private").context("resolve id");
        assert_eq!(
            super::refusal(&wrapped).as_deref(),
            Some("This video is private")
        );
        assert_eq!(
            super::refusal(&refused("Sign in to confirm you're not a bot")).as_deref(),
            Some("YouTube is refusing the bot right now")
        );
        assert_eq!(
            super::refusal(&refused("")).as_deref(),
            Some("it can't be played")
        );
        assert_eq!(super::refusal(&anyhow::anyhow!("timed out")), None);
    }

    fn audio_response(url: &str) -> serde_json::Value {
        json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "title": "song", "author": "band", "lengthSeconds": "200" },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 251,
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "url": url,
                        "contentLength": "4096",
                        "bitrate": 130000,
                    },
                    { "itag": 140, "mimeType": "audio/mp4", "url": "m4a", "contentLength": "100" },
                ],
            },
        })
    }

    fn refusal_response(status: &str, visitor: Option<&str>) -> serde_json::Value {
        let mut response = json!({
            "playabilityStatus": { "status": status, "reason": "Sign in" },
        });
        if let Some(visitor) = visitor {
            response["responseContext"] = json!({ "visitorData": visitor });
        }
        response
    }

    type Calls = Mutex<Vec<(Guest, Option<String>)>>;

    /// Run the guest-client logic against a scripted `player`.
    async fn run(
        session: &Session,
        now: Instant,
        calls: &Calls,
        script: impl Fn(Guest, Option<&str>) -> serde_json::Value,
    ) -> anyhow::Result<Resolved> {
        resolve_recorded_via(session, now, "vid", |guest, visitor| {
            calls.lock().unwrap().push((guest, visitor.clone()));
            std::future::ready(Ok(script(guest, visitor.as_deref())))
        })
        .await
    }

    #[test]
    fn only_visionos_sends_an_origin() {
        let has = |identity: &Identity, name: &str| {
            request_headers(identity, None)
                .iter()
                .any(|(header, _)| *header == name)
        };
        assert!(has(&Guest::Visionos.identity(), "Origin"));
        assert!(!has(&Guest::IosProducer.identity(), "Origin"));

        let producer = request_headers(&Guest::IosProducer.identity(), Some("visitor"));
        let header = |name: &str| {
            producer
                .iter()
                .find(|(header, _)| *header == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("X-Youtube-Client-Name"), Some("92"));
        assert_eq!(header("X-Youtube-Client-Version"), Some("0.147.945"));
        assert_eq!(header("User-Agent"), Some(IOS_PRODUCER_USER_AGENT));
        assert_eq!(header("X-Goog-Visitor-Id"), Some("visitor"));
    }

    #[test]
    fn the_producer_client_introduces_itself_as_an_iphone() {
        let body = player_body(Guest::IosProducer, "vid", Some("v1"));
        let client = &body["context"]["client"];
        assert_eq!(client["clientName"], "IOS_PRODUCER");
        assert_eq!(client["clientVersion"], "0.147.945");
        assert_eq!(client["deviceMake"], "Apple");
        assert_eq!(client["deviceModel"], "iPhone16,2");
        assert_eq!(client["osName"], "iPhone");
        assert_eq!(client["osVersion"], "18.3.2.22D82");
        assert_eq!(client["visitorData"], "v1");
        assert!(body.get("playbackContext").is_none());

        let visionos = player_body(Guest::Visionos, "vid", None);
        assert_eq!(visionos["context"]["client"]["clientName"], "VISIONOS");
        assert!(visionos["context"]["client"].get("visitorData").is_none());
    }

    #[tokio::test]
    async fn visionos_comes_first_and_says_who_asked() {
        let session = Session::new();
        let calls = Calls::default();
        let resolved = run(&session, Instant::now(), &calls, |_, _| audio_response("u"))
            .await
            .expect("resolved");
        assert!(resolved.is_visionos);
        assert_eq!(resolved.user_agent, USER_AGENT);
        assert_eq!(resolved.itag, Some(251));
        assert_eq!(resolved.mime, "audio/webm");
        assert_eq!(resolved.length, 4096);
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_producer_client_answers_when_visionos_cannot() {
        let session = Session::new();
        let calls = Calls::default();
        let resolved = run(&session, Instant::now(), &calls, |guest, _| match guest {
            Guest::Visionos => refusal_response("UNPLAYABLE", None),
            Guest::IosProducer => audio_response("producer-url"),
        })
        .await
        .expect("resolved");
        assert!(!resolved.is_visionos);
        assert_eq!(resolved.user_agent, IOS_PRODUCER_USER_AGENT);
        assert_eq!(resolved.url, "producer-url");
        let guests: Vec<Guest> = calls.lock().unwrap().iter().map(|(g, _)| *g).collect();
        assert_eq!(guests, [Guest::Visionos, Guest::IosProducer]);
    }

    #[tokio::test]
    async fn a_cutoff_sends_the_next_resolves_straight_to_the_producer() {
        let session = Session::new();
        let start = Instant::now();
        session.adopt(Guest::Visionos, "old-visitor".to_owned());
        session.note_cutoff(start);
        // The visitor VISIONOS was using goes with it.
        assert_eq!(session.visitor(Guest::Visionos), None);

        let calls = Calls::default();
        let resolved = run(
            &session,
            start + Duration::from_secs(29 * 60),
            &calls,
            |_, _| audio_response("u"),
        )
        .await
        .expect("resolved");
        assert!(!resolved.is_visionos);
        let guests: Vec<Guest> = calls.lock().unwrap().iter().map(|(g, _)| *g).collect();
        assert_eq!(guests, [Guest::IosProducer]);

        // Half an hour on, VISIONOS is tried again.
        let calls = Calls::default();
        let resolved = run(
            &session,
            start + Duration::from_secs(31 * 60),
            &calls,
            |_, _| audio_response("u"),
        )
        .await
        .expect("resolved");
        assert!(resolved.is_visionos);
    }

    #[test]
    fn the_cooldown_lasts_half_an_hour() {
        let session = Session::new();
        let start = Instant::now();
        assert!(!session.cooling(start));
        session.note_cutoff(start);
        assert!(session.cooling(start));
        assert!(session.cooling(start + Duration::from_secs(30 * 60 - 1)));
        assert!(!session.cooling(start + Duration::from_secs(30 * 60)));
    }

    #[tokio::test]
    async fn a_better_visitor_is_adopted_only_when_it_works() {
        // The refusal hands out a visitor; the retry as that visitor works.
        let session = Session::new();
        let calls = Calls::default();
        let resolved = run(
            &session,
            Instant::now(),
            &calls,
            |_, visitor| match visitor {
                Some("fresh") => audio_response("u"),
                _ => refusal_response("LOGIN_REQUIRED", Some("fresh")),
            },
        )
        .await
        .expect("resolved");
        assert!(resolved.is_visionos);
        assert_eq!(session.visitor(Guest::Visionos).as_deref(), Some("fresh"));
        assert_eq!(session.visitor(Guest::IosProducer), None);
        assert_eq!(calls.lock().unwrap().len(), 2);

        // From then on every request carries it.
        let calls = Calls::default();
        run(&session, Instant::now(), &calls, |_, _| audio_response("u"))
            .await
            .expect("resolved");
        assert_eq!(calls.lock().unwrap()[0].1.as_deref(), Some("fresh"));

        // An age gate that stays closed must not replace a visitor that works.
        let other = Session::new();
        other.adopt(Guest::Visionos, "good".to_owned());
        let calls = Calls::default();
        let err = run(&other, Instant::now(), &calls, |_, _| {
            refusal_response("LOGIN_REQUIRED", Some("gated"))
        })
        .await
        .err()
        .expect("refused");
        assert!(refusal(&err).is_some());
        assert!(!is_bot_refusal(&err));
        assert_eq!(other.visitor(Guest::Visionos).as_deref(), Some("good"));

        // A bot-check refusal clears the burned visitor so later calls start fresh.
        let burned = Session::new();
        burned.adopt(Guest::Visionos, "stale".to_owned());
        let calls = Calls::default();
        let err = run(&burned, Instant::now(), &calls, |_, _| {
            json!({
                "playabilityStatus": {
                    "status": "LOGIN_REQUIRED",
                    "reason": "Sign in to confirm you’re not a bot",
                },
                "responseContext": { "visitorData": "fresh" },
            })
        })
        .await
        .err()
        .expect("refused");
        assert!(is_bot_refusal(&err));
        assert_eq!(burned.visitor(Guest::Visionos), None);
    }

    #[tokio::test]
    async fn the_refusal_wins_over_a_network_error() {
        let session = Session::new();
        let err = resolve_recorded_via(&session, Instant::now(), "vid", |guest, _| {
            std::future::ready(match guest {
                Guest::Visionos => Ok(refusal_response("UNPLAYABLE", None)),
                Guest::IosProducer => Err(anyhow::anyhow!("cannot reach YouTube")),
            })
        })
        .await
        .err()
        .expect("failed");
        assert!(wants_live_check(&err));
    }

    #[test]
    fn only_a_refusal_or_a_missing_stream_asks_for_a_live_stream() {
        let refused: anyhow::Error = Refused {
            video_id: "id".to_owned(),
            status: "UNPLAYABLE".to_owned(),
            reason: String::new(),
        }
        .into();
        assert!(wants_live_check(&refused));
        assert!(wants_live_check(&refused.context("resolve id")));

        // Login/bot gates never mean a live stream; skip the extra iOS call.
        let login: anyhow::Error = Refused {
            video_id: "id".to_owned(),
            status: "LOGIN_REQUIRED".to_owned(),
            reason: "Sign in to confirm you're not a bot".to_owned(),
        }
        .into();
        assert!(!wants_live_check(&login));
        assert!(is_bot_refusal(&login));

        let missing = pick(
            &json!({ "streamingData": { "adaptiveFormats": [] } }),
            "id",
            Guest::Visionos,
        )
        .err()
        .expect("no stream");
        assert!(wants_live_check(&missing));

        assert!(!wants_live_check(&anyhow::anyhow!("cannot reach YouTube")));
        assert!(!wants_live_check(&anyhow::anyhow!(
            "the player request failed with 500"
        )));
    }

    const NODE_URL: &str = "https://rr3---sn-aaa.googlevideo.com/videoplayback?expire=1&mn=sn-aaa%2Csn-bbb%2Csn-ccc&mm=31&itag=251";

    #[test]
    fn mirrors_come_from_the_mn_parameter() {
        assert_eq!(mn_mirrors(NODE_URL), ["sn-bbb", "sn-ccc"]);
        assert!(mn_mirrors("https://rr3---sn-aaa.googlevideo.com/videoplayback?x=1").is_empty());
        assert!(mn_mirrors("not a url").is_empty());
        // A node that could escape the host name is not a node.
        assert!(
            mn_mirrors("https://rr1---sn-a.googlevideo.com/v?mn=evil.com%2Fx%2Csn-ok") == ["sn-ok"]
        );
    }

    #[test]
    fn a_mirror_changes_only_the_node() {
        assert_eq!(
            mirror_url(NODE_URL, "sn-bbb").as_deref(),
            Some(
                "https://rr3---sn-bbb.googlevideo.com/videoplayback?expire=1&mn=sn-aaa%2Csn-bbb%2Csn-ccc&mm=31&itag=251"
            )
        );
        assert_eq!(mirror_url("https://example.com/a?mn=sn-b", "sn-b"), None);
        assert_eq!(mirror_url(NODE_URL, "a.b"), None);
        assert_eq!(
            mirror_candidates(NODE_URL),
            [
                mirror_url(NODE_URL, "sn-bbb").unwrap(),
                mirror_url(NODE_URL, "sn-ccc").unwrap()
            ]
        );
    }

    #[tokio::test]
    async fn a_silent_node_is_replaced_by_the_first_mirror_that_answers() {
        let bbb = mirror_url(NODE_URL, "sn-bbb").unwrap();
        let ccc = mirror_url(NODE_URL, "sn-ccc").unwrap();
        let tried = Mutex::new(Vec::new());

        // Only the third node answers.
        let chosen = failover_url(NODE_URL.to_owned(), |url| {
            tried.lock().unwrap().push(url.clone());
            let answers = url == ccc;
            async move { answers }
        })
        .await;
        assert_eq!(chosen, ccc);
        assert_eq!(*tried.lock().unwrap(), [NODE_URL.to_owned(), bbb, ccc]);

        // A live primary is kept without asking anyone else.
        let tried = Mutex::new(0);
        let chosen = failover_url(NODE_URL.to_owned(), |_| {
            *tried.lock().unwrap() += 1;
            async { true }
        })
        .await;
        assert_eq!(chosen, NODE_URL);
        assert_eq!(*tried.lock().unwrap(), 1);

        // Nobody answers: the original URL stays for the proxy to deal with.
        let chosen = failover_url(NODE_URL.to_owned(), |_| async { false }).await;
        assert_eq!(chosen, NODE_URL);
    }

    #[test]
    fn a_resolved_stream_is_used_once_and_only_while_fresh() {
        let map = DashMap::new();
        let start = Instant::now();
        let resolved = pick(&audio_response("u"), "vid", Guest::Visionos).unwrap();

        remember_at(&map, "vid", &resolved, start);
        let taken = take_at(&map, "vid", start + Duration::from_secs(5)).expect("fresh");
        assert_eq!(taken.url, "u");
        // Used up.
        assert!(take_at(&map, "vid", start + Duration::from_secs(6)).is_none());

        remember_at(&map, "vid", &resolved, start);
        assert!(take_at(&map, "vid", start + RECENT_TTL).is_none());
        assert!(map.is_empty());

        // Stale entries are swept when a new one is remembered.
        remember_at(&map, "old", &resolved, start);
        remember_at(&map, "new", &resolved, start + RECENT_TTL * 2);
        assert_eq!(map.len(), 1);
    }
}
