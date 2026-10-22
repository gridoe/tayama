//! Anonymous YouTube Music search and playlist lookups.
//!
//! YouTube answers an EU request with the consent interstitial, and `ytmapi-rs`
//! bootstraps by reading `ytcfg` out of the app page — so the client must carry
//! Google's "consent already handled" cookie or the body comes back empty.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest13::header::{COOKIE, HeaderMap, HeaderValue};
use tokio::sync::Semaphore;
use ytmapi_rs::auth::noauth::NoAuthToken;
use ytmapi_rs::common::{PlaylistID, VideoID, YoutubeID};
use ytmapi_rs::parse::{PlaylistItem, SearchResultSong};
use ytmapi_rs::{YtMusic, YtMusicBuilder};

const CONSENT_COOKIE: &str = "SOCS=CAI";
/// A playlist is fetched page by page; an enormous one must not hold a request
/// open for minutes.
const PLAYLIST_TIMEOUT: Duration = Duration::from_secs(25);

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
    pub songs: Vec<SongHit>,
}

fn http_client() -> Result<ytmapi_rs::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, HeaderValue::from_static(CONSENT_COOKIE));

    let inner = reqwest13::Client::builder()
        .use_rustls_tls()
        .gzip(true)
        .cookie_store(true)
        .default_headers(headers)
        .build()
        .context("cannot build the HTTP client")?;
    Ok(ytmapi_rs::Client::new_from_reqwest_client(inner))
}

async fn client() -> Result<YtMusic<NoAuthToken>> {
    YtMusicBuilder::new_with_client(http_client()?)
        .build()
        .await
        .context("cannot build the YouTube Music client")
}

pub async fn search_songs(query: &str, limit: usize) -> Result<Vec<SongHit>> {
    let client = client().await?;
    let songs = client.search_songs(query).await.context("search failed")?;
    Ok(songs.into_iter().take(limit).map(song_hit).collect())
}

fn song_hit(song: SearchResultSong) -> SongHit {
    SongHit {
        video_id: song.video_id.get_raw().to_owned(),
        title: song.title,
        artist: song.artist,
        duration: song.duration,
    }
}

/// Find the YouTube Music song for each `(title, artist)` pair.
///
/// Spotify imports are matched one track at a time; a single client is reused so
/// a playlist does not bootstrap the YouTube Music session fifty times.
pub async fn match_tracks(items: &[(String, String)], concurrency: usize) -> Vec<Option<SongHit>> {
    let mut results: Vec<Option<SongHit>> = items.iter().map(|_| None).collect();
    let Ok(client) = client().await else {
        return results;
    };
    let client = Arc::new(client);
    let permits = Arc::new(Semaphore::new(concurrency.max(1)));
    let mut tasks = tokio::task::JoinSet::new();

    for (index, (title, artist)) in items.iter().enumerate() {
        let query = format!("{} {}", title.trim(), artist.trim())
            .trim()
            .to_owned();
        if query.is_empty() {
            continue;
        }
        let client = Arc::clone(&client);
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.ok()?;
            let songs = client.search_songs(&query).await.ok()?;
            songs.into_iter().next().map(|song| (index, song_hit(song)))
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
    let client = client().await?;
    let tracks = client
        .get_watch_playlist_from_video_id(VideoID::from_raw(video_id.to_owned()))
        .await
        .context("radio lookup failed")?;
    Ok(tracks
        .into_iter()
        .filter(|track| track.video_id.get_raw() != video_id)
        .take(limit)
        .map(|track| SongHit {
            video_id: track.video_id.get_raw().to_owned(),
            title: track.title,
            artist: track.author,
            duration: track.duration,
        })
        .collect())
}

/// Fetch the tracks of a playlist or album audio playlist.
///
/// YouTube Music browses playlists under a `VL`-prefixed id; without it the
/// endpoint answers with an error object.
pub async fn playlist(id: &str, limit: usize) -> Result<Playlist> {
    let client = client().await?;
    let browse_id = if id.starts_with("VL") {
        id.to_owned()
    } else {
        format!("VL{id}")
    };

    // Album playlists have no playlist header, so asking for details only wastes
    // a round trip (and fails) — the album name comes from the tracks instead.
    let details = if id.starts_with("OLAK5uy_") {
        None
    } else {
        client
            .get_playlist_details(PlaylistID::from_raw(browse_id.clone()))
            .await
            .ok()
    };

    let tracks = tokio::time::timeout(
        PLAYLIST_TIMEOUT,
        client.get_playlist_tracks(PlaylistID::from_raw(browse_id)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the playlist took too long to answer"))?
    .context("playlist lookup failed")?;

    let mut title = details
        .as_ref()
        .map(|details| details.title.trim().to_owned())
        .filter(|title| !title.is_empty());
    let total = details
        .as_ref()
        .and_then(|details| track_total(&details.track_count_text));

    let mut songs = Vec::new();
    for item in tracks {
        let Some(song) = song_from_item(item, &mut title) else {
            continue;
        };
        songs.push(song);
        if songs.len() >= limit {
            break;
        }
    }

    Ok(Playlist {
        title,
        total,
        songs,
    })
}

fn song_from_item(item: PlaylistItem, title: &mut Option<String>) -> Option<SongHit> {
    match item {
        PlaylistItem::Song(song) => {
            if title.is_none() && !song.album.name.trim().is_empty() {
                *title = Some(song.album.name.trim().to_owned());
            }
            Some(SongHit {
                video_id: song.video_id.get_raw().to_owned(),
                title: song.title,
                artist: join(song.artists.iter().map(|artist| artist.name.as_str())),
                duration: song.duration,
            })
        }
        PlaylistItem::Video(video) => Some(SongHit {
            video_id: video.video_id.get_raw().to_owned(),
            title: video.title,
            artist: video.channel_name.trim().to_owned(),
            duration: video.duration,
        }),
        PlaylistItem::UploadSong(song) => {
            if title.is_none() {
                if let Some(album) = song.album.as_ref() {
                    if !album.name.trim().is_empty() {
                        *title = Some(album.name.trim().to_owned());
                    }
                }
            }
            Some(SongHit {
                video_id: song.video_id.get_raw().to_owned(),
                title: song.title,
                artist: join(song.artists.iter().map(|artist| artist.name.as_str())),
                duration: song.duration,
            })
        }
        // Podcast episodes have no video id the player can stream.
        PlaylistItem::Episode(_) => None,
    }
}

fn join<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .filter(|name| !name.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `"412 songs"` → `Some(412)`; anything without digits → `None`.
fn track_total(text: &str) -> Option<usize> {
    text.chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}
