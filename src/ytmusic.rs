//! YouTube Music lookups through its own Innertube API.
//!
//! The WEB_REMIX client answers the same three calls the app makes: `search`
//! for songs, `next` for a video's radio, and `browse` for a playlist or album.
//! Doing this by hand (instead of through `ytmapi-rs`) keeps one HTTP client and
//! one TLS stack for the whole process, and removes the homepage fetch that the
//! library did on every client bootstrap.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::resolve::{USER_AGENT, client};

const BASE: &str = "https://music.youtube.com";
const CLIENT_NAME: &str = "WEB_REMIX";
const CLIENT_ID: &str = "67";
/// Without this, an EU request gets the consent interstitial instead of results.
const CONSENT_COOKIE: &str = "SOCS=CAI";
/// The songs-only filter the web client sends with a search.
const SONGS_PARAMS: &str = "EgWKAQIIAWoMEA4QChADEAQQCRAF";
/// A playlist can span several Innertube continuation pages; cap the whole
/// fetch so an enormous collection cannot stall a request forever.
const PLAYLIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard cap on continuation pages per playlist lookup, guarding against a
/// broken continuation loop.
const MAX_PLAYLIST_PAGES: usize = 25;

#[derive(Clone, Debug)]
pub struct SongHit {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub duration: String,
}

/// A playlist (or an album's audio playlist, which is the same thing to
/// YouTube Music) as far as the queue needs it.
pub struct Playlist {
    /// The playlist or album name, when YouTube Music exposes one.
    pub title: Option<String>,
    /// How many tracks the playlist claims to hold.
    pub total: Option<usize>,
    /// More tracks existed beyond `limit` (either on this page or behind a
    /// continuation token we stopped before fetching).
    pub has_more: bool,
    pub songs: Vec<SongHit>,
}

/// Never claim a build older than this. The Pi has no hardware clock, so until
/// it syncs the date can read 1970.
const MIN_VERSION_DATE: (i64, u32, u32) = (2026, 10, 1);

/// WEB_REMIX wants a version shaped like `1.YYYYMMDD.01.00`, and accepts the
/// build date as its own; a constant would age out. Computed per call, so a
/// lookup made before the clock synced does not pin a stale date for the life
/// of the process.
fn client_version() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| (elapsed.as_secs() / 86_400) as i64)
        .unwrap_or(0);
    version_for(civil_from_days(days))
}

fn version_for(date: (i64, u32, u32)) -> String {
    let (year, month, day) = date.max(MIN_VERSION_DATE);
    format!("1.{year:04}{month:02}{day:02}.01.00")
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a calendar date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn context() -> Value {
    json!({
        "client": {
            "clientName": CLIENT_NAME,
            "clientVersion": client_version(),
            "hl": "en",
            "gl": "US",
        },
    })
}

/// One Innertube call. If YouTube answers without content but hands out a
/// visitor id, the call is repeated once with that visitor, the same way the
/// player handles a refusal.
async fn call(endpoint: &str, mut body: Value) -> Result<Value> {
    let first = post(endpoint, &body, None).await?;
    if has_results(&first) {
        return Ok(first);
    }
    let Some(visitor) = first
        .pointer("/responseContext/visitorData")
        .and_then(Value::as_str)
    else {
        return Ok(first);
    };
    body["context"]["client"]["visitorData"] = json!(visitor);
    post(endpoint, &body, Some(visitor)).await
}

fn has_results(response: &Value) -> bool {
    response.get("contents").is_some()
        || response.get("continuationContents").is_some()
        || response.get("onResponseReceivedActions").is_some()
}

async fn post(endpoint: &str, body: &Value, visitor: Option<&str>) -> Result<Value> {
    let client = client()?;
    let mut request = client
        .post(format!("{BASE}/youtubei/v1/{endpoint}?prettyPrint=false"))
        .header("Content-Type", "application/json")
        .header("Cookie", CONSENT_COOKIE)
        .header("Origin", BASE)
        .header("User-Agent", USER_AGENT)
        .header("X-Youtube-Client-Name", CLIENT_ID)
        .header("X-Youtube-Client-Version", client_version());
    if let Some(visitor) = visitor {
        request = request.header("X-Goog-Visitor-Id", visitor);
    }
    let response = request
        .json(body)
        .send()
        .await
        .context("cannot reach YouTube Music")?;
    let status = response.status();
    if !status.is_success() {
        bail!("YouTube Music answered {status}");
    }
    response
        .json()
        .await
        .context("YouTube Music returned a non-JSON body")
}

pub async fn search_songs(query: &str, limit: usize) -> Result<Vec<SongHit>> {
    let body = json!({
        "context": context(),
        "query": query,
        "params": SONGS_PARAMS,
    });
    let response = call("search", body).await.context("search failed")?;
    let mut seen = std::collections::HashSet::new();
    Ok(renderers(&response, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(song_row)
        .filter(|hit| seen.insert(hit.video_id.clone()))
        .take(limit)
        .collect())
}

/// Find the YouTube Music song for each `(title, artist)` pair.
///
/// Spotify imports are matched one track at a time; the shared client means a
/// playlist does not build a session for every song.
pub async fn match_tracks(items: &[(String, String)], concurrency: usize) -> Vec<Option<SongHit>> {
    let mut results: Vec<Option<SongHit>> = items.iter().map(|_| None).collect();
    let permits = std::sync::Arc::new(Semaphore::new(concurrency.max(1)));
    let mut tasks = tokio::task::JoinSet::new();

    for (index, (title, artist)) in items.iter().enumerate() {
        let query = format!("{} {}", title.trim(), artist.trim())
            .trim()
            .to_owned();
        if query.is_empty() {
            continue;
        }
        let permits = std::sync::Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.ok()?;
            let songs = search_songs(&query, 1).await.ok()?;
            songs.into_iter().next().map(|song| (index, song))
        });
    }

    while let Some(joined) = tasks.join_next().await {
        if let Ok(Some((index, hit))) = joined {
            results[index] = Some(hit);
        }
    }
    results
}

/// The YouTube Music "up next" radio for a video: what autoplay continues with
/// once the queue runs dry.
pub async fn related(video_id: &str, limit: usize) -> Result<Vec<SongHit>> {
    let body = json!({
        "context": context(),
        "enablePersistentPlaylistPanel": true,
        "isAudioOnly": true,
        "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
        "playlistId": format!("RDAMVM{video_id}"),
        "videoId": video_id,
    });
    let response = call("next", body).await.context("radio lookup failed")?;
    Ok(radio_hits(&response, video_id, limit))
}

/// How YouTube Music itself presents a track, as opposed to the video page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackInfo {
    /// The square cover for a song; `None` for a music video, whose picture
    /// is only the generated still.
    pub cover: Option<String>,
    /// The artist as the app credits it ("Light"), where the player names
    /// the uploading channel ("Light - Topic").
    pub artist: Option<String>,
    /// The title as the app shows it.
    pub title: Option<String>,
}

pub async fn track_info(video_id: &str) -> Result<TrackInfo> {
    let body = json!({
        "context": context(),
        "isAudioOnly": true,
        "videoId": video_id,
    });
    let response = call("next", body).await.context("track lookup failed")?;
    Ok(info_in(&response, video_id))
}

/// The track's own row in a `next` answer.
fn info_in(response: &Value, video_id: &str) -> TrackInfo {
    let Some(row) = renderers(response, "playlistPanelVideoRenderer")
        .into_iter()
        .find(|row| row.get("videoId").and_then(Value::as_str) == Some(video_id))
    else {
        return TrackInfo::default();
    };
    let text = |field: &str| {
        row.get(field)
            .and_then(runs_text)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    TrackInfo {
        cover: cover_of(row),
        artist: text("shortBylineText"),
        title: text("title"),
    }
}

/// The size the cover is asked for, square.
const COVER_PX: u32 = 544;

/// The album art of a row, sized square.
///
/// An `i.ytimg.com` still is not album art but a frame generated from the
/// upload, so it is left to the caller's fallback, as refryt does.
fn cover_of(row: &Value) -> Option<String> {
    let url = row
        .pointer("/thumbnail/thumbnails")?
        .as_array()?
        .iter()
        .filter_map(|thumbnail| {
            let url = thumbnail.get("url")?.as_str()?;
            let width = thumbnail.get("width").and_then(Value::as_u64).unwrap_or(0);
            Some((width, url))
        })
        .max_by_key(|(width, _)| *width)?
        .1;
    (!url.contains("i.ytimg.com")).then(|| sized_url(url, COVER_PX))
}

/// Rewrite the `w`/`h` parts of an art URL's size suffix (`=w60-h60-l90-rj`),
/// so the image comes back at the size it is drawn.
fn sized_url(url: &str, px: u32) -> String {
    let Some(eq) = url.rfind('=') else {
        return url.to_owned();
    };
    let (base, params) = url.split_at(eq);
    let rewritten: Vec<String> = params[1..]
        .split('-')
        .map(|part| {
            let (prefix, rest) = part.split_at(1.min(part.len()));
            let digits = !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
            match prefix {
                "w" if digits => format!("w{px}"),
                "h" if digits => format!("h{px}"),
                _ => part.to_owned(),
            }
        })
        .collect();
    format!("{base}={}", rewritten.join("-"))
}

/// The radio's tracks, without the seed itself and without repeats.
fn radio_hits(response: &Value, seed: &str, limit: usize) -> Vec<SongHit> {
    let mut seen = std::collections::HashSet::new();
    renderers(response, "playlistPanelVideoRenderer")
        .into_iter()
        .filter_map(|row| {
            let id = row.get("videoId")?.as_str()?;
            (id != seed && seen.insert(id.to_owned())).then(|| SongHit {
                video_id: id.to_owned(),
                title: row
                    .get("title")
                    .and_then(runs_text)
                    .unwrap_or_else(|| id.to_owned()),
                artist: row
                    .get("shortBylineText")
                    .and_then(runs_text)
                    .unwrap_or_default(),
                duration: row
                    .get("lengthText")
                    .and_then(runs_text)
                    .unwrap_or_default(),
            })
        })
        .take(limit)
        .collect()
}

/// Fetch the tracks of a playlist or album audio playlist, following
/// Innertube continuation pages until `limit` tracks are collected or the
/// playlist ends.
///
/// YouTube Music browses playlists under a `VL`-prefixed id; without it the
/// endpoint answers with an error object.
pub async fn playlist(id: &str, limit: usize) -> Result<Playlist> {
    let browse_id = if id.starts_with("VL") {
        id.to_owned()
    } else {
        format!("VL{id}")
    };
    let deadline = tokio::time::Instant::now() + PLAYLIST_TIMEOUT;
    let body = json!({ "context": context(), "browseId": browse_id });
    let response = tokio::time::timeout_at(deadline, call("browse", body))
        .await
        .map_err(|_| anyhow::anyhow!("the playlist took too long to answer"))?
        .context("playlist lookup failed")?;

    let header = renderers(&response, "musicResponsiveHeaderRenderer")
        .into_iter()
        .next()
        .or_else(|| {
            renderers(&response, "musicDetailHeaderRenderer")
                .into_iter()
                .next()
        });
    let mut title = header
        .and_then(|header| header.get("title"))
        .and_then(runs_text)
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty());
    let total = header
        .and_then(|header| header.get("secondSubtitle"))
        .and_then(runs_text)
        .and_then(|text| {
            text.split(" • ")
                .find(|part| {
                    let part = part.to_ascii_lowercase();
                    part.contains("track") || part.contains("song")
                })
                .and_then(track_total)
        });

    let mut songs = Vec::new();
    let mut has_more = false;
    let mut next_token =
        collect_playlist_page(&response, limit, &mut title, &mut songs, &mut has_more);
    let mut seen_tokens = std::collections::HashSet::new();

    for _ in 1..MAX_PLAYLIST_PAGES {
        if songs.len() >= limit {
            if next_token.is_some() {
                has_more = true;
            }
            break;
        }
        let Some(token) = next_token.take() else {
            break;
        };
        if !seen_tokens.insert(token.clone()) {
            break;
        }
        let body = json!({ "context": context(), "continuation": token });
        match tokio::time::timeout_at(deadline, call("browse", body)).await {
            Ok(Ok(page)) => {
                next_token =
                    collect_continuation_page(&page, limit, &mut title, &mut songs, &mut has_more);
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    playlist_id = id,
                    loaded = songs.len(),
                    error = %err,
                    "playlist continuation failed; returning tracks collected so far"
                );
                has_more = true;
                break;
            }
            Err(_) => {
                tracing::warn!(
                    playlist_id = id,
                    loaded = songs.len(),
                    "playlist continuation timed out; returning tracks collected so far"
                );
                has_more = true;
                break;
            }
        }
    }
    if next_token.is_some() {
        has_more = true;
    }

    Ok(Playlist {
        title,
        total,
        has_more,
        songs,
    })
}

/// Drain rows from the first browse page and return its continuation token, if any.
fn collect_playlist_page(
    response: &Value,
    limit: usize,
    title: &mut Option<String>,
    songs: &mut Vec<SongHit>,
    has_more: &mut bool,
) -> Option<String> {
    let shelf = renderers(response, "musicPlaylistShelfRenderer")
        .into_iter()
        .next();
    let rows = playlist_rows(response);
    push_playlist_rows(rows, limit, title, songs, has_more);
    shelf.and_then(continuation_token)
}

/// Drain rows from a continuation browse response and return the next token.
fn collect_continuation_page(
    response: &Value,
    limit: usize,
    title: &mut Option<String>,
    songs: &mut Vec<SongHit>,
    has_more: &mut bool,
) -> Option<String> {
    let container = response
        .get("onResponseReceivedActions")
        .or_else(|| response.get("continuationContents"))
        .unwrap_or(response);
    let rows = renderers(container, "musicResponsiveListItemRenderer");
    push_playlist_rows(rows, limit, title, songs, has_more);
    continuation_token(container)
}

fn push_playlist_rows(
    rows: Vec<&Value>,
    limit: usize,
    title: &mut Option<String>,
    songs: &mut Vec<SongHit>,
    has_more: &mut bool,
) {
    for row in rows {
        let Some(song) = song_row(row) else {
            continue;
        };
        if songs.len() >= limit {
            *has_more = true;
            break;
        }
        if title.is_none()
            && let Some(album) = flex(row, 2)
            && !album.trim().is_empty()
        {
            *title = Some(album.trim().to_owned());
        }
        songs.push(song);
    }
}

/// Extract the next playlist continuation token from a shelf or continuation
/// response. Handles both modern `continuationItemRenderer` and legacy
/// `nextContinuationData`.
fn continuation_token(root: &Value) -> Option<String> {
    for renderer in renderers(root, "continuationItemRenderer") {
        if let Some(token) = renderer
            .pointer("/continuationEndpoint/continuationCommand/token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
        {
            return Some(token.to_owned());
        }
    }
    for next in renderers(root, "nextContinuationData") {
        if let Some(token) = next
            .get("continuation")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
        {
            return Some(token.to_owned());
        }
    }
    None
}

/// The track rows of a browse response: the playlist shelf when there is one,
/// otherwise every responsive row in the body (album pages vary).
fn playlist_rows(response: &Value) -> Vec<&Value> {
    if let Some(shelf) = renderers(response, "musicPlaylistShelfRenderer")
        .into_iter()
        .next()
        && let Some(items) = shelf.get("contents").and_then(Value::as_array)
    {
        return items
            .iter()
            .filter_map(|item| item.get("musicResponsiveListItemRenderer"))
            .collect();
    }
    renderers(response, "musicResponsiveListItemRenderer")
}

fn song_row(row: &Value) -> Option<SongHit> {
    let video_id = row_video_id(row)?;
    let title = flex(row, 0).filter(|title| !title.trim().is_empty())?;
    let subtitle = flex(row, 1).unwrap_or_default();
    let artist = subtitle
        .split(" • ")
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    Some(SongHit {
        video_id,
        title,
        artist,
        duration: row_duration(row, &subtitle).unwrap_or_default(),
    })
}

fn row_video_id(row: &Value) -> Option<String> {
    if let Some(id) = row
        .pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)
    {
        return Some(id.to_owned());
    }
    renderers(row, "watchEndpoint")
        .into_iter()
        .find_map(|endpoint| endpoint.get("videoId").and_then(Value::as_str))
        .map(str::to_owned)
}

/// `flexColumns[index].musicResponsiveListItemFlexColumnRenderer.text`, as text.
fn flex(row: &Value, index: usize) -> Option<String> {
    row.get("flexColumns")?
        .as_array()?
        .get(index)?
        .get("musicResponsiveListItemFlexColumnRenderer")?
        .get("text")
        .and_then(runs_text)
}

fn row_duration(row: &Value, subtitle: &str) -> Option<String> {
    if let Some(duration) = row
        .get("fixedColumns")
        .and_then(Value::as_array)
        .and_then(|columns| columns.first())
        .and_then(|column| column.get("musicResponsiveListItemFixedColumnRenderer"))
        .and_then(|column| column.get("text"))
        .and_then(runs_text)
        .filter(|duration| duration.contains(':'))
    {
        return Some(duration);
    }
    subtitle
        .rsplit(" • ")
        .next()
        .map(str::trim)
        .filter(|duration| duration.contains(':'))
        .map(str::to_owned)
}

/// Every object stored under `key`, anywhere in the tree.
fn renderers<'a>(root: &'a Value, key: &str) -> Vec<&'a Value> {
    fn walk<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
        match value {
            Value::Object(map) => {
                if let Some(found) = map.get(key) {
                    out.push(found);
                }
                for child in map.values() {
                    walk(child, key, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, key, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(root, key, &mut out);
    out
}

/// The concatenated `text` runs of a renderer's text field.
fn runs_text(value: &Value) -> Option<String> {
    let runs = value.get("runs")?.as_array()?;
    let text: String = runs
        .iter()
        .filter_map(|run| run.get("text").and_then(Value::as_str))
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// `"412 songs"` → `Some(412)`; anything without digits → `None`.
fn track_total(text: &str) -> Option<usize> {
    text.chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::civil_from_days;

    /// Trimmed captures of real WEB_REMIX answers, under `tests/fixtures/`.
    const SEARCH: &str = include_str!("../tests/fixtures/search_songs.json");
    const ALBUM: &str = include_str!("../tests/fixtures/playlist_album.json");
    const RADIO: &str = include_str!("../tests/fixtures/radio.json");

    fn parse_search(json: &str) -> Vec<super::SongHit> {
        let value: serde_json::Value = serde_json::from_str(json).expect("fixture json");
        super::renderers(&value, "musicResponsiveListItemRenderer")
            .into_iter()
            .filter_map(super::song_row)
            .collect()
    }

    #[test]
    fn calendar_conversion_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }

    #[test]
    fn client_version_follows_the_date_but_never_drops_below_the_floor() {
        assert_eq!(super::version_for(civil_from_days(0)), "1.20261001.01.00");
        assert_eq!(super::version_for((2026, 9, 30)), "1.20261001.01.00");
        assert_eq!(super::version_for((2027, 3, 5)), "1.20270305.01.00");
    }

    #[test]
    fn song_rows_carry_id_title_artist_and_duration() {
        let hits = parse_search(SEARCH);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].video_id, "voAu0YRWUNE");
        assert_eq!(hits[0].title, "花になって - Be a flower");
        assert_eq!(hits[0].artist, "Ryokuoushoku Shakai");
        assert_eq!(hits[0].duration, "3:20");
    }

    #[test]
    fn playlist_rows_come_out_of_the_shelf() {
        let value: serde_json::Value = serde_json::from_str(ALBUM).expect("fixture json");
        let rows = super::playlist_rows(&value);
        assert_eq!(rows.len(), 3);
        let song = super::song_row(rows[0]).expect("first track");
        assert_eq!(song.video_id, "l0zaebtU-CA");
        assert_eq!(song.title, "Taxman (Remastered 2009)");
        assert_eq!(song.artist, "The Beatles");
        assert_eq!(song.duration, "2:39");
    }

    #[test]
    fn radio_rows_skip_the_seed() {
        let value: serde_json::Value = serde_json::from_str(RADIO).expect("fixture json");
        let rows = super::renderers(&value, "playlistPanelVideoRenderer");
        assert_eq!(rows.len(), 3, "the fixture has the seed and two tracks");

        let ids = |limit| {
            super::radio_hits(&value, "voAu0YRWUNE", limit)
                .into_iter()
                .map(|hit| hit.video_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(10), ["d6NPs3OQIAU", "0KdiViqaK5E"]);
        assert_eq!(ids(1), ["d6NPs3OQIAU"]);
    }

    #[test]
    fn track_total_ignores_thousands_separators() {
        assert_eq!(super::track_total("1,388 tracks"), Some(1388));
        assert_eq!(super::track_total("no count"), None);
    }

    #[test]
    fn continuation_tokens_and_pages_are_collected() {
        let page1 = serde_json::json!({
            "contents": {
                "musicPlaylistShelfRenderer": {
                    "contents": [
                        { "musicResponsiveListItemRenderer": {
                            "playlistItemData": { "videoId": "v1" },
                            "flexColumns": [
                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Song 1" }] } } },
                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Artist 1 • 3:00" }] } } }
                            ]
                        } },
                        { "continuationItemRenderer": {
                            "continuationEndpoint": {
                                "continuationCommand": { "token": "tok-page-2" }
                            }
                        } }
                    ]
                }
            }
        });
        let page2 = serde_json::json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": {
                    "continuationItems": [
                        { "musicResponsiveListItemRenderer": {
                            "playlistItemData": { "videoId": "v2" },
                            "flexColumns": [
                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Song 2" }] } } },
                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Artist 2 • 2:30" }] } } }
                            ]
                        } }
                    ]
                }
            }]
        });

        assert!(super::has_results(&page2));
        let mut title = None;
        let mut songs = Vec::new();
        let mut has_more = false;
        let next = super::collect_playlist_page(&page1, 5, &mut title, &mut songs, &mut has_more);
        assert_eq!(next.as_deref(), Some("tok-page-2"));
        assert_eq!(songs.len(), 1);
        assert!(!has_more);

        let next2 =
            super::collect_continuation_page(&page2, 5, &mut title, &mut songs, &mut has_more);
        assert!(next2.is_none());
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[1].video_id, "v2");
        assert!(!has_more);

        // Respecting a tighter limit sets `has_more`.
        let mut capped_songs = Vec::new();
        let mut capped_more = false;
        let _ = super::collect_continuation_page(
            &page2,
            0,
            &mut title,
            &mut capped_songs,
            &mut capped_more,
        );
        assert!(capped_songs.is_empty());
        assert!(capped_more);
    }

    #[test]
    fn track_info_is_the_rows_album_art_and_credited_artist() {
        let response = serde_json::json!({ "contents": [
            { "playlistPanelVideoRenderer": { "videoId": "other",
                "shortBylineText": { "runs": [{ "text": "Someone" }] },
                "thumbnail": { "thumbnails": [
                    { "url": "https://lh3.googleusercontent.com/other=w900-h900-l90-rj", "width": 900 }
                ] } } },
            { "playlistPanelVideoRenderer": { "videoId": "song",
                "title": { "runs": [{ "text": "Baba Yaga" }] },
                "shortBylineText": { "runs": [{ "text": "Light" }] },
                "thumbnail": { "thumbnails": [
                    { "url": "https://lh3.googleusercontent.com/a=w60-h60-l90-rj", "width": 60 },
                    { "url": "https://lh3.googleusercontent.com/a=w226-h226-l90-rj", "width": 226 }
                ] } } },
            { "playlistPanelVideoRenderer": { "videoId": "video",
                "shortBylineText": { "runs": [{ "text": "Rick Astley" }] },
                "thumbnail": { "thumbnails": [
                    { "url": "https://i.ytimg.com/vi/video/hq720.jpg?sqp=x", "width": 853 }
                ] } } }
        ] });
        let song = super::info_in(&response, "song");
        assert_eq!(
            song.cover.as_deref(),
            Some("https://lh3.googleusercontent.com/a=w544-h544-l90-rj")
        );
        assert_eq!(song.artist.as_deref(), Some("Light"));
        assert_eq!(song.title.as_deref(), Some("Baba Yaga"));
        let video = super::info_in(&response, "video");
        assert_eq!(video.cover, None, "a still is not album art");
        assert_eq!(video.artist.as_deref(), Some("Rick Astley"));
        assert_eq!(
            super::info_in(&response, "missing"),
            super::TrackInfo::default()
        );
    }
}
