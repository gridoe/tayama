//! Spotify links, resolved through the public embed page.
//!
//! There is no Spotify account or API key here: the embed page ships a
//! `__NEXT_DATA__` JSON blob with the track, album or playlist metadata, which
//! is enough to match the tracks on YouTube Music. The endpoint is undocumented,
//! so every failure is reported as a normal "could not read that link".

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

const EMBED: &str = "https://open.spotify.com/embed";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
const TIMEOUT: Duration = Duration::from_secs(15);
/// Spotify's public embed page never lists more than 100 tracks for a
/// playlist or album.
pub const MAX_EMBED_TRACKS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Track,
    Album,
    Playlist,
}

impl Kind {
    fn path(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Album => "album",
            Self::Playlist => "playlist",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpotifyTrack {
    pub title: String,
    pub artist: String,
}

pub struct Collection {
    pub name: String,
    pub tracks: Vec<SpotifyTrack>,
    /// True when Spotify's embed hit its own 100-track ceiling (so a longer
    /// playlist was cut off by Spotify).
    pub hit_embed_cap: bool,
    /// True when the collection had more tracks in the embed than `limit`.
    pub truncated_by_limit: bool,
}

/// Recognise `open.spotify.com/{track,album,playlist}/…`, `spotify:…` URIs and
/// the `/intl-xx/` link prefix.
pub fn parse_link(raw: &str) -> Option<(Kind, String)> {
    let raw = raw.trim();

    if let Some(rest) = raw.strip_prefix("spotify:") {
        let mut parts = rest.split(':');
        let kind = kind_of(parts.next()?)?;
        let id = parts.next()?;
        return valid_id(id).then(|| (kind, id.to_owned()));
    }

    let url = reqwest::Url::parse(raw).ok()?;
    if !url.host_str()?.eq_ignore_ascii_case("open.spotify.com") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.collect();
    let start = segments
        .iter()
        .position(|segment| matches!(*segment, "track" | "album" | "playlist"))?;
    let kind = kind_of(segments[start])?;
    let id = segments.get(start + 1)?;
    valid_id(id).then(|| (kind, (*id).to_owned()))
}

fn kind_of(value: &str) -> Option<Kind> {
    match value {
        "track" => Some(Kind::Track),
        "album" => Some(Kind::Album),
        "playlist" => Some(Kind::Playlist),
        _ => None,
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
}

/// Fetch the embed page and read the collection out of it.
pub async fn fetch(kind: Kind, id: &str, limit: usize) -> Result<Collection> {
    let client = crate::resolve::client()?;
    let url = format!("{EMBED}/{}/{id}", kind.path());
    let response = client
        .get(&url)
        .timeout(TIMEOUT)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .context("Spotify did not answer")?
        .error_for_status()
        .context("Spotify refused the link")?;
    let html = response.text().await.context("Spotify sent no page")?;
    parse_embed(&html, limit)
}

fn parse_embed(html: &str, limit: usize) -> Result<Collection> {
    let json = next_data(html).context("Spotify's embed page carries no data")?;
    let data: Value = serde_json::from_str(json).context("Spotify's data is not JSON")?;
    let entity = data
        .pointer("/props/pageProps/state/data/entity")
        .context("Spotify's data has no entity")?;

    let name = string_at(entity, "name")
        .or_else(|| string_at(entity, "title"))
        .unwrap_or_else(|| "Spotify".to_owned());

    let mut tracks = Vec::new();
    if let Some(items) = entity.get("trackList").and_then(Value::as_array) {
        for item in items {
            let is_track = item
                .get("entityType")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "track");
            let (Some(title), Some(artist)) =
                (string_at(item, "title"), string_at(item, "subtitle"))
            else {
                continue;
            };
            if is_track {
                tracks.push(SpotifyTrack {
                    title,
                    artist: clean_artist(&artist),
                });
            }
        }
    }

    if tracks.is_empty() {
        // A track link has no track list; its own metadata is the track.
        let Some(title) = string_at(entity, "title").or_else(|| string_at(entity, "name")) else {
            bail!("Spotify's data has no title");
        };
        let artist = entity
            .get("artists")
            .and_then(Value::as_array)
            .map(|artists| {
                artists
                    .iter()
                    .filter_map(|artist| string_at(artist, "name"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        tracks.push(SpotifyTrack {
            title,
            artist: clean_artist(&artist),
        });
    }

    if tracks.is_empty() {
        bail!("that Spotify link has no tracks");
    }
    let available = tracks.len();
    let hit_embed_cap = available >= MAX_EMBED_TRACKS;
    let truncated_by_limit = available > limit;
    tracks.truncate(limit);
    Ok(Collection {
        name,
        tracks,
        hit_embed_cap,
        truncated_by_limit,
    })
}

/// Pull the JSON out of `<script id="__NEXT_DATA__" …>…</script>`.
fn next_data(html: &str) -> Option<&str> {
    let marker = "id=\"__NEXT_DATA__\"";
    let start = html.find(marker)?;
    let rest = &html[start..];
    let body = &rest[rest.find('>')? + 1..];
    Some(body[..body.find("</script>")?].trim())
}

fn string_at(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Spotify separates artists with a comma and sometimes a non-breaking space.
fn clean_artist(artist: &str) -> String {
    artist.replace('\u{a0}', " ").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::{Kind, parse_embed, parse_link};

    fn page(json: &str) -> String {
        format!(
            "<html><body><script id=\"__NEXT_DATA__\" type=\"application/json\">{json}</script></body></html>"
        )
    }

    #[test]
    fn links_are_recognised() {
        assert_eq!(
            parse_link("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT?si=abc"),
            Some((Kind::Track, "4cOdK2wGLETKBW3PvgPWqT".to_owned()))
        );
        assert_eq!(
            parse_link("https://open.spotify.com/intl-de/album/4aawyAB9vmqN3uQ7FjRGTy"),
            Some((Kind::Album, "4aawyAB9vmqN3uQ7FjRGTy".to_owned()))
        );
        assert_eq!(
            parse_link("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"),
            Some((Kind::Playlist, "37i9dQZF1DXcBWIGoYBM5M".to_owned()))
        );
        assert_eq!(parse_link("https://open.spotify.com/user/123"), None);
        assert_eq!(parse_link("https://example.com/track/abc"), None);
        assert_eq!(parse_link("https://open.spotify.com/track/"), None);
        assert_eq!(parse_link("https://open.spotify.com/track/not an id"), None);
    }

    #[test]
    fn a_track_embed_has_title_and_artist() {
        let html = page(
            r#"{"props":{"pageProps":{"state":{"data":{"entity":{
                "type":"track","name":"Never Gonna Give You Up",
                "title":"Never Gonna Give You Up",
                "artists":[{"name":"Rick Astley"}],
                "uri":"spotify:track:4cOdK2wGLETKBW3PvgPWqT"
            }}}}}}"#,
        );
        let collection = parse_embed(&html, 50).expect("track parses");
        assert_eq!(collection.name, "Never Gonna Give You Up");
        assert_eq!(collection.tracks.len(), 1);
        assert_eq!(collection.tracks[0].title, "Never Gonna Give You Up");
        assert_eq!(collection.tracks[0].artist, "Rick Astley");
    }

    #[test]
    fn a_playlist_embed_has_its_tracks() {
        let html = page(
            r#"{"props":{"pageProps":{"state":{"data":{"entity":{
                "type":"playlist","name":"Today's Top Hits",
                "trackList":[
                    {"entityType":"track","title":"Song One","subtitle":"Artist One"},
                    {"entityType":"track","title":"Song Two","subtitle":"Artist Two, Guest"},
                    {"entityType":"episode","title":"A podcast","subtitle":"Spotify"}
                ]
            }}}}}}"#,
        );
        let collection = parse_embed(&html, 50).expect("playlist parses");
        assert_eq!(collection.name, "Today's Top Hits");
        assert_eq!(collection.tracks.len(), 2);
        assert_eq!(collection.tracks[1].artist, "Artist Two, Guest");
    }

    #[test]
    fn the_limit_and_broken_pages_are_handled() {
        let html = page(
            r#"{"props":{"pageProps":{"state":{"data":{"entity":{
                "type":"playlist","name":"Long",
                "trackList":[
                    {"entityType":"track","title":"One","subtitle":"A"},
                    {"entityType":"track","title":"Two","subtitle":"B"}
                ]
            }}}}}}"#,
        );
        let truncated = parse_embed(&html, 1).expect("parses");
        assert_eq!(truncated.tracks.len(), 1);
        assert!(truncated.truncated_by_limit);
        assert!(!truncated.hit_embed_cap);
        assert!(parse_embed("<html>nothing</html>", 50).is_err());
        assert!(parse_embed(&page(r#"{"props":{}}"#), 50).is_err());

        // 100 tracks in the embed flags Spotify's 100-track ceiling.
        let items: Vec<String> = (0..super::MAX_EMBED_TRACKS)
            .map(|i| format!(r#"{{"entityType":"track","title":"Song {i}","subtitle":"Artist"}}"#))
            .collect();
        let big = page(&format!(
            r#"{{"props":{{"pageProps":{{"state":{{"data":{{"entity":{{"type":"playlist","name":"Huge","trackList":[{}]}}}}}}}}}}}}"#,
            items.join(",")
        ));
        let parsed = parse_embed(&big, 500).expect("big playlist parses");
        assert_eq!(parsed.tracks.len(), super::MAX_EMBED_TRACKS);
        assert!(parsed.hit_embed_cap);
        assert!(!parsed.truncated_by_limit);
    }
}
