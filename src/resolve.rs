//! YouTube Music stream resolution through the VISIONOS `player` endpoint.
//!
//! This is the approach from `ytmusic-rs`, as used in refryt: ask
//! YouTube's own API as the VISIONOS client and it answers with direct stream
//! URLs — no signature cipher, no `n` challenge, no PO token, and no process
//! to spawn.
//!
//! The returned URLs are throttled when fetched in a single unranged GET, so
//! they must be served through `proxy.rs`, which reads them in ranges.
//!
//! VISIONOS refuses live streams. When it says no, the iOS client is asked
//! too: for a live stream it answers with AAC formats served as 5-second
//! segments, which `live.rs` plays.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use serde_json::{Value, json};

const CLIENT_NAME: &str = "VISIONOS";
const CLIENT_ID: &str = "101";
const CLIENT_VERSION: &str = "1.02";
const BASE: &str = "https://www.youtube.com";
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) \
AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

const IOS_NAME: &str = "IOS";
const IOS_ID: &str = "5";
const IOS_VERSION: &str = "20.10.4";
pub const IOS_USER_AGENT: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
/// AAC-LC first: symphonia decodes LC but not HE-AAC (139).
const LIVE_ITAGS: [u64; 2] = [140, 139];

/// One client for every player request: `Client` clones share the connection
/// pool, so a track start does not pay for a fresh TLS handshake.
static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("cannot build the HTTP client")
});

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

/// Resolve a video id to a playable audio stream.
pub async fn resolve(video_id: &str) -> Result<Resolved> {
    let err = match resolve_recorded(video_id).await {
        Ok(resolved) => return Ok(resolved),
        Err(err) => err,
    };
    // Only a refusal or a missing stream is worth a second request: a live
    // stream looks like either to VISIONOS. Anything else keeps its error.
    match resolve_live(video_id).await {
        Ok(Some(live)) => Ok(live),
        _ => Err(err),
    }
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
    let mut visitor: Option<String> = None;

    for attempt in 0..2 {
        let response = player(&client, video_id, visitor.as_deref()).await?;
        let status = playability(&response);
        if status == "OK" {
            return pick(&response, video_id);
        }

        // "Sign in to confirm you're not a bot" is tied to the visitor as much
        // as to the address; the refusal carries a fresh visitorData that works.
        if attempt == 0
            && status == "LOGIN_REQUIRED"
            && let Some(issued) = response
                .pointer("/responseContext/visitorData")
                .and_then(Value::as_str)
        {
            visitor = Some(issued.to_owned());
            continue;
        }

        let reason = response
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Err(Refused {
            video_id: video_id.to_owned(),
            status: status.to_owned(),
            reason: reason.to_owned(),
        }
        .into());
    }

    bail!("player refused {video_id}")
}

fn playability(response: &Value) -> &str {
    response
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
}

async fn player(client: &Client, video_id: &str, visitor: Option<&str>) -> Result<Value> {
    let mut client_context = json!({
        "hl": "en",
        "gl": "US",
        "clientName": CLIENT_NAME,
        "clientVersion": CLIENT_VERSION,
        "userAgent": USER_AGENT,
        "deviceMake": "Apple",
        "deviceModel": "RealityDevice17,1",
        "osName": "visionOS",
        "osVersion": "26.5.23O471",
        "utcOffsetMinutes": 0,
    });
    if let Some(visitor) = visitor {
        client_context["visitorData"] = json!(visitor);
    }

    let body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "playbackContext": {
            "contentPlaybackContext": { "html5Preference": "HTML5_PREF_WANTS" }
        },
        "context": {
            "client": client_context,
            "user": { "lockedSafetyMode": false },
            "request": { "useSsl": true },
        },
    });

    send(
        client,
        &body,
        (CLIENT_ID, CLIENT_VERSION, USER_AGENT),
        visitor,
    )
    .await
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
    send(client, &body, (IOS_ID, IOS_VERSION, IOS_USER_AGENT), None).await
}

/// POST a `player` request as the client named by `(id, version, agent)`.
async fn send(
    client: &Client,
    body: &Value,
    (id, version, agent): (&str, &str, &str),
    visitor: Option<&str>,
) -> Result<Value> {
    let mut request = client
        .post(format!(
            "{BASE}/youtubei/v1/player?prettyPrint=false&alt=json"
        ))
        .header("Content-Type", "application/json")
        .header("Origin", BASE)
        .header("User-Agent", agent)
        .header("X-Youtube-Client-Name", id)
        .header("X-Youtube-Client-Version", version);
    if let Some(visitor) = visitor {
        request = request.header("X-Goog-Visitor-Id", visitor);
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
fn pick(response: &Value, video_id: &str) -> Result<Resolved> {
    let formats = response
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)
        .with_context(|| format!("no adaptive formats for {video_id}"))?;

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

    let (_, format) = best.with_context(|| format!("no direct audio stream for {video_id}"))?;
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
    })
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
    use serde_json::json;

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
}
