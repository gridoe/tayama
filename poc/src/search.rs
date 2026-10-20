//! Anonymous YouTube Music search, used to turn `/play <song name>` into a video id.
//!
//! YouTube answers an EU request with the consent interstitial, and `ytmapi-rs`
//! bootstraps by reading `ytcfg` out of the app page — so the client must carry
//! Google's "consent already handled" cookie or the body comes back empty.

use anyhow::{Context, Result};
use ytmapi_rs::YtMusicBuilder;
use ytmapi_rs::common::{VideoID, YoutubeID};
use reqwest13::header::{COOKIE, HeaderMap, HeaderValue};

const CONSENT_COOKIE: &str = "SOCS=CAI";

#[derive(Clone, Debug)]
pub struct SongHit {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub duration: String,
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

pub async fn search_songs(query: &str, limit: usize) -> Result<Vec<SongHit>> {
    let client = YtMusicBuilder::new_with_client(http_client()?)
        .build()
        .await
        .context("cannot build the YouTube Music client")?;
    let songs = client.search_songs(query).await.context("search failed")?;
    Ok(songs
        .into_iter()
        .take(limit)
        .map(|song| SongHit {
            video_id: song.video_id.get_raw().to_owned(),
            title: song.title,
            artist: song.artist,
            duration: song.duration,
        })
        .collect())
}

/// The YouTube Music "up next" radio for a video: what autoplay continues with
/// once the queue runs dry.
pub async fn related(video_id: &str, limit: usize) -> Result<Vec<SongHit>> {
    let client = YtMusicBuilder::new_with_client(http_client()?)
        .build()
        .await
        .context("cannot build the YouTube Music client")?;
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
