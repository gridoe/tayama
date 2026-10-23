//! YouTube Music stream resolution through the VISIONOS `player` endpoint.
//!
//! This is the approach from `ytmusic-rs`, as used in refryt: ask
//! YouTube's own API as the VISIONOS client and it answers with direct stream
//! URLs — no signature cipher, no `n` challenge, no PO token, and no process
//! to spawn.
//!
//! The returned URLs are throttled when fetched in a single unranged GET, so
//! they must be served through `proxy.rs`, which reads them in ranges.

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
}

pub fn client() -> Result<Client> {
    Ok(CLIENT.clone())
}

/// Resolve a video id to a playable audio stream.
pub async fn resolve(video_id: &str) -> Result<Resolved> {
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
        bail!("player refused {video_id}: {status} {reason}");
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

    let mut request = client
        .post(format!("{BASE}/youtubei/v1/player?prettyPrint=false&alt=json"))
        .header("Content-Type", "application/json")
        .header("Origin", BASE)
        .header("User-Agent", USER_AGENT)
        .header("X-Youtube-Client-Name", CLIENT_ID)
        .header("X-Youtube-Client-Version", CLIENT_VERSION);
    if let Some(visitor) = visitor {
        request = request.header("X-Goog-Visitor-Id", visitor);
    }

    let response = request
        .json(&body)
        .send()
        .await
        .context("cannot reach YouTube")?;
    let status = response.status();
    if !status.is_success() {
        bail!("the player request failed with {status}");
    }
    response.json().await.context("the player response is not JSON")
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
    })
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
