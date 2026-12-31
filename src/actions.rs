//! Shared commands, so slash commands, text-channel requests and the panel all
//! drive the exact same code paths.

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use dashmap::DashMap;
use serenity::all::{ChannelId, Context, GuildId, UserId};
use songbird::Songbird;
use tokio::sync::Mutex;
use tracing::warn;

use crate::playlists::SavedTrack;
use crate::queue::{self, Queued, RequestedBy};
use crate::{panel, resolve, search, settings, spotify};

/// What a user sees when something underneath fails: a plain sentence. The
/// error itself goes to the log, not into the channel.
pub fn failure(what: &str, err: impl std::fmt::Display) -> String {
    warn!(%err, "couldn't {what}");
    format!("Couldn't {what}.")
}

/// The search service did not answer; same treatment as [`failure`].
pub fn search_down(err: impl std::fmt::Display) -> String {
    warn!(%err, "search failed");
    "Search isn't responding. Try again in a moment.".to_owned()
}

/// Join the requester's voice channel, from scratch when the call songbird
/// still holds is not one the bot is connected through.
pub async fn join_voice(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    user_id: UserId,
) -> Result<ChannelId, String> {
    let lock = joining_lock(guild_id);
    let _joining = lock.lock().await;
    drop_stale_call(ctx, songbird, guild_id).await;
    join_locked(ctx, songbird, guild_id, user_id).await
}

/// The join itself. The caller holds the server's join lock, so no other join
/// can be under way when a failure is cleaned up.
async fn join_locked(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    user_id: UserId,
) -> Result<ChannelId, String> {
    // The cache read guard is not Send, so it must be released inside this
    // block — before the first await — or the whole future loses Send.
    let channel_id = {
        let guild = ctx
            .cache
            .guild(guild_id)
            .ok_or_else(|| "That server is not in my cache.".to_owned())?;
        guild
            .voice_states
            .get(&user_id)
            .and_then(|state| state.channel_id)
            .ok_or_else(|| "Join a voice channel first.".to_owned())?
    };
    if let Err(err) = songbird.join(guild_id, channel_id).await {
        // Songbird keeps a call after a failed join, and it goes on reporting
        // a channel, so it has to go: a later request would take it for a live
        // connection and play into nothing.
        if let Err(err) = songbird.remove(guild_id).await {
            warn!(%guild_id, %err, "could not drop the call a failed join left");
        }
        return Err(failure(&format!("join <#{channel_id}>"), err));
    }
    Ok(channel_id)
}

/// Disconnect, but stop the track and release its stream first so nothing
/// keeps playing into a dead connection.
///
/// `/leave` and the empty-channel check both go through here; they used to
/// clean up differently, which left autoplay able to refill a departed queue.
pub async fn leave(songbird: &Arc<Songbird>, guild_id: GuildId) -> Result<(), String> {
    queue::bump_play_token(guild_id).await;
    // Do not let autoplay refill the queue on the way out.
    queue::request_stop(guild_id).await;
    queue::clear(guild_id).await;
    if let Some(handle) = queue::current_handle(guild_id).await {
        let _ = handle.stop();
    }
    queue::drop_proxy(guild_id).await;
    queue::reset_current(guild_id).await;

    let left = songbird
        .remove(guild_id)
        .await
        .map_err(|err| failure("leave", err));
    panel::drop_floating(guild_id).await;
    left
}

/// Everything a request needs once it has been resolved to a source.
pub struct ResolvedSource {
    pub source: queue::Source,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
}

/// One request, which is either a single track or a whole playlist/album.
pub struct ResolvedRequest {
    /// Track title, or the playlist/album name.
    pub label: String,
    pub tracks: Vec<ResolvedSource>,
    /// How many tracks the playlist claims to hold, when YouTube says so.
    pub total: Option<usize>,
    /// The collection was cut off at the server's playlist limit (or Spotify's
    /// 100-track embed cap).
    pub truncated: bool,
    /// Something worth mentioning alongside the confirmation.
    pub note: Option<String>,
}

/// Spotify's public embed page exposes at most 100 tracks.
const SPOTIFY_CAP_NOTE: &str = "Spotify links load up to 100 tracks";

/// Decide what a `/play` argument means: a playlist, a YouTube link, a direct
/// audio URL, or a search phrase. Uses the default playlist limit.
pub async fn resolve_request(raw: &str) -> Result<ResolvedRequest, String> {
    resolve_request_with_limit(raw, settings::PLAYLIST_LIMIT_DEFAULT).await
}

/// Like [`resolve_request`], enforcing `playlist_limit` on pasted playlists.
pub async fn resolve_request_with_limit(
    raw: &str,
    playlist_limit: usize,
) -> Result<ResolvedRequest, String> {
    let playlist_limit = playlist_limit.clamp(1, settings::PLAYLIST_LIMIT_MAX);

    if let Some((kind, id)) = spotify::parse_link(raw) {
        return spotify_request(kind, &id, playlist_limit).await;
    }

    if let Some(playlist_id) = queue::playlist_id(raw) {
        match search::playlist(&playlist_id, playlist_limit).await {
            Ok(playlist) => {
                if let Some(request) = playlist_request(raw, playlist, playlist_limit).await {
                    return Ok(request);
                }
            }
            Err(err) => warn!(playlist_id, error = %err, "could not read the playlist"),
        }

        // The link named a playlist that could not be expanded; the video in the
        // same link (if it has one) is still playable on its own.
        if let Some(video_id) = queue::youtube_id(raw) {
            let track = resolve_video(&video_id).await?;
            return Ok(ResolvedRequest {
                label: track.title.clone(),
                tracks: vec![track],
                total: None,
                truncated: false,
                note: Some("playlist unavailable".to_owned()),
            });
        }
        return Err("That playlist is private, empty, or region-locked.".to_owned());
    }

    let track = resolve_one(raw).await?;
    Ok(ResolvedRequest {
        label: track.title.clone(),
        tracks: vec![track],
        total: None,
        truncated: false,
        note: None,
    })
}

/// Build the note for a Spotify collection (missing tracks and/or the 100-track
/// embed ceiling).
fn spotify_note(missing: usize, hit_embed_cap: bool, playlist_limit: usize) -> Option<String> {
    let mut parts = Vec::new();
    if missing > 0 {
        parts.push(format!("{missing} not found"));
    }
    if hit_embed_cap && playlist_limit >= spotify::MAX_EMBED_TRACKS {
        parts.push(SPOTIFY_CAP_NOTE.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Match a Spotify track, album or playlist on YouTube Music synchronously.
async fn spotify_request(
    kind: spotify::Kind,
    id: &str,
    playlist_limit: usize,
) -> Result<ResolvedRequest, String> {
    let collection = spotify::fetch(kind, id, playlist_limit)
        .await
        .map_err(|err| format!("That Spotify link couldn't be read: {err}"))?;
    let pairs: Vec<(String, String)> = collection
        .tracks
        .iter()
        .map(|track| (track.title.clone(), track.artist.clone()))
        .collect();
    let matched = search::match_tracks(&pairs, 4).await;

    let mut tracks = Vec::new();
    let mut missing = 0usize;
    for hit in matched {
        match hit {
            Some(hit) => tracks.push(song_source(hit)),
            None => missing += 1,
        }
    }
    if tracks.is_empty() {
        return Err("Couldn't find that Spotify link on YouTube Music.".to_owned());
    }

    let label = if kind == spotify::Kind::Track && tracks.len() == 1 {
        tracks[0].title.clone()
    } else {
        format!("Spotify · {}", collection.name)
    };
    let truncated = collection.truncated_by_limit || collection.hit_embed_cap;
    let note = spotify_note(missing, collection.hit_embed_cap, playlist_limit);
    Ok(ResolvedRequest {
        label,
        tracks,
        total: None,
        truncated,
        note,
    })
}

async fn playlist_request(
    raw: &str,
    playlist: search::Playlist,
    playlist_limit: usize,
) -> Option<ResolvedRequest> {
    let mut songs = playlist.songs;
    if songs.is_empty() {
        return None;
    }

    // A `watch?v=…&list=…` link means "start here, then continue the list".
    // If the linked video sits past `playlist_limit`, resolve it directly and
    // put it at the front so playback still starts on the track the user chose.
    let mut prepend: Option<ResolvedSource> = None;
    if let Some(video_id) = queue::youtube_id(raw) {
        if let Some(index) = songs.iter().position(|song| song.video_id == video_id) {
            songs.rotate_left(index);
        } else if let Ok(track) = resolve_video(&video_id).await {
            if songs.len() >= playlist_limit {
                songs.pop();
            }
            prepend = Some(track);
        }
    }

    let mut tracks: Vec<ResolvedSource> =
        Vec::with_capacity(songs.len() + usize::from(prepend.is_some()));
    if let Some(first) = prepend {
        tracks.push(first);
    }
    tracks.extend(songs.into_iter().map(song_source));

    let count = tracks.len();
    let truncated = playlist.has_more || playlist.total.is_some_and(|total| total > count);
    let mut label = playlist.title.unwrap_or_else(|| "playlist".to_owned());
    if count == 1 {
        // A one-track playlist is just a track; keep the confirmation familiar.
        label = tracks[0].title.clone();
    }

    Some(ResolvedRequest {
        label,
        tracks,
        total: playlist.total,
        truncated,
        note: None,
    })
}

fn song_source(hit: search::SongHit) -> ResolvedSource {
    ResolvedSource {
        source: queue::Source::Youtube(hit.video_id),
        title: hit.title,
        artist: (!hit.artist.trim().is_empty()).then_some(hit.artist),
        duration: queue::parse_clock(&hit.duration),
    }
}

async fn resolve_video(video_id: &str) -> Result<ResolvedSource, String> {
    // Resolving now gives the queue a real title instead of an id, and catches
    // videos the player refuses before they reach the queue.
    // The music app's artist credit is asked for alongside; the player only
    // knows the uploading channel ("Light - Topic").
    // The stream is kept: the queue plays it a moment from now.
    let (resolved, info) =
        tokio::join!(resolve::resolve_cached(video_id), queue::info_for(video_id));
    let resolved = match resolved {
        Ok(resolved) => resolved,
        // The bot check is about the bot, not the video: queue it, and it plays
        // once YouTube lets go. Without a title there is nothing to queue it as.
        Err(err) if resolve::is_bot_refusal(&err) && info.title.is_some() => {
            return Ok(ResolvedSource {
                source: queue::Source::Youtube(video_id.to_owned()),
                title: info.title.unwrap_or_default(),
                artist: info.artist,
                duration: None,
            });
        }
        Err(err) => {
            return Err(match resolve::refusal(&err) {
                Some(reason) => format!("Can't play that track: {reason}."),
                None => failure("play that track", err),
            });
        }
    };
    Ok(ResolvedSource {
        source: queue::Source::Youtube(video_id.to_owned()),
        title: resolved.title,
        artist: info
            .artist
            .or_else(|| (!resolved.author.trim().is_empty()).then_some(resolved.author)),
        duration: resolved.duration,
    })
}

/// What a link to a private address is told.
const PRIVATE_URL: &str = "That URL points to a private or local address.";

/// A pasted audio link is fetched from the bot's own machine, so it must lead
/// somewhere on the public internet: not to this host, the local network, or a
/// cloud metadata service. Names are resolved here and every address checked;
/// the audio client checks them again when it connects.
async fn check_public_url(raw: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "That isn't a valid link.".to_owned())?;
    let name = match queue::screen_url(&url) {
        Ok(None) => return Ok(()),
        Ok(Some(name)) => name,
        Err(queue::UrlRefusal::NotWeb) => {
            return Err("Only http and https links can be played.".to_owned());
        }
        Err(queue::UrlRefusal::Private) => return Err(PRIVATE_URL.to_owned()),
    };

    let port = url.port_or_known_default().unwrap_or(80);
    let lookup = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((name.as_str(), port)),
    );
    let addrs: Vec<_> = match lookup.await {
        Ok(Ok(addrs)) => addrs.collect(),
        Ok(Err(err)) => return Err(failure("find that address", err)),
        Err(_) => return Err("That address took too long to look up.".to_owned()),
    };
    if addrs.is_empty() {
        return Err("Couldn't find that address.".to_owned());
    }
    if addrs.iter().any(|addr| !queue::is_public_ip(addr.ip())) {
        return Err(PRIVATE_URL.to_owned());
    }
    Ok(())
}

async fn resolve_one(raw: &str) -> Result<ResolvedSource, String> {
    if let Some(video_id) = queue::youtube_id(raw) {
        return resolve_video(&video_id).await;
    }
    // A YouTube link that is neither a video nor a playlist would only reach the
    // player as an HTML page, so say so instead of queueing a silent failure.
    if queue::is_youtube_url(raw) {
        return Err("That YouTube link doesn't point at a video or a playlist.".to_owned());
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        check_public_url(raw).await?;
        return Ok(ResolvedSource {
            source: queue::Source::Url(raw.to_owned()),
            title: raw.to_owned(),
            artist: None,
            duration: None,
        });
    }

    let hits = search::search_songs(raw, 1).await.map_err(search_down)?;
    let Some(hit) = hits.into_iter().next() else {
        return Err(format!("No results for “{raw}”."));
    };
    Ok(song_source(hit))
}

/// Join the right voice channel if needed, resolve the source, and queue it.
///
/// A request no longer forces the bot to move: once it is connected, anyone can
/// add to the queue from text without being in voice themselves.
pub async fn request(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    raw: &str,
) -> Result<String, String> {
    queue_request(ctx, songbird, guild_id, by, raw, false).await
}

/// Resolve a request and put it in front of everything else, so it plays next.
pub async fn request_next(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    raw: &str,
) -> Result<String, String> {
    queue_request(ctx, songbird, guild_id, by, raw, true).await
}

async fn queue_request(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    raw: &str,
    front: bool,
) -> Result<String, String> {
    ensure_connected(ctx, songbird, guild_id, by.id).await?;
    queue::clear_stop(guild_id).await;

    let limit = settings::playlist_limit(guild_id).await;

    // For multi-track Spotify collections queued at the end, match the first
    // track immediately so playback starts right away and match the rest in
    // the background instead of stalling the channel for 10–20 seconds.
    if !front
        && let Some((kind, id)) = spotify::parse_link(raw)
        && kind != spotify::Kind::Track
    {
        return queue_spotify_streaming(songbird, guild_id, by, kind, &id, limit).await;
    }

    let request = resolve_request_with_limit(raw, limit).await?;
    let count = request.tracks.len();
    let label = request.label.clone();
    let (truncated, total, note) = (request.truncated, request.total, request.note.clone());

    let tracks: Vec<Queued> = request
        .tracks
        .into_iter()
        .map(|track| {
            Queued::new(
                track.source,
                track.title,
                track.artist,
                track.duration,
                Some(by.clone()),
            )
        })
        .collect();

    if front {
        queue::enqueue_front(guild_id, tracks).await;
    } else {
        for track in tracks {
            queue::enqueue(guild_id, track).await;
        }
    }
    queue::ensure_playing(Arc::clone(songbird), guild_id).await;

    let mut message = match (count, front) {
        (1, true) => format!("Up next · {label}"),
        (1, false) => format!("Added to queue · {label}"),
        (n, true) => format!("{n} tracks up next · {label}"),
        (n, false) if truncated => match total {
            Some(total) => format!("Added the first {n} of {total} tracks · {label}"),
            None => format!("Added the first {n} tracks · {label}"),
        },
        (n, false) => format!("Added {} · {label}", crate::tracks_phrase(n)),
    };
    if let Some(note) = note {
        message.push_str(&format!(" ({note})"));
    }
    Ok(message)
}

/// Queue a Spotify album or playlist without stalling on every track: find the
/// first playable track right away, start playing, and match the rest in small
/// ordered batches in the background.
async fn queue_spotify_streaming(
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    kind: spotify::Kind,
    id: &str,
    limit: usize,
) -> Result<String, String> {
    let collection = spotify::fetch(kind, id, limit)
        .await
        .map_err(|err| format!("That Spotify link couldn't be read: {err}"))?;
    let total_planned = collection.tracks.len();
    let label = format!("Spotify · {}", collection.name);

    // Find a first match (trying up to the first 5 tracks in case the opener is
    // unavailable on YouTube Music) so playback starts right away.
    let mut first_match: Option<(usize, search::SongHit)> = None;
    let probe = total_planned.min(5);
    for (index, track) in collection.tracks.iter().take(probe).enumerate() {
        let query = format!("{} {}", track.title.trim(), track.artist.trim());
        let query = query.trim();
        if query.is_empty() {
            continue;
        }
        if let Ok(hits) = search::search_songs(query, 1).await
            && let Some(hit) = hits.into_iter().next()
        {
            first_match = Some((index, hit));
            break;
        }
    }

    let Some((first_index, first_hit)) = first_match else {
        // Fall back to matching the rest before giving up.
        let rest: Vec<(String, String)> = collection
            .tracks
            .iter()
            .skip(probe)
            .map(|track| (track.title.clone(), track.artist.clone()))
            .collect();
        let matched = search::match_tracks(&rest, 4).await;
        let tracks: Vec<ResolvedSource> = matched.into_iter().flatten().map(song_source).collect();
        if tracks.is_empty() {
            return Err("Couldn't find that Spotify link on YouTube Music.".to_owned());
        }
        let found = tracks.len();
        for track in tracks {
            queue::enqueue(
                guild_id,
                Queued::new(
                    track.source,
                    track.title,
                    track.artist,
                    track.duration,
                    Some(by.clone()),
                ),
            )
            .await;
        }
        queue::ensure_playing(Arc::clone(songbird), guild_id).await;
        let mut message = format!("Added {} · {label}", crate::tracks_phrase(found));
        if let Some(note) = spotify_note(total_planned - found, collection.hit_embed_cap, limit) {
            message.push_str(&format!(" ({note})"));
        }
        return Ok(message);
    };

    let first_source = song_source(first_hit);
    queue::enqueue(
        guild_id,
        Queued::new(
            first_source.source,
            first_source.title,
            first_source.artist,
            first_source.duration,
            Some(by.clone()),
        ),
    )
    .await;
    queue::ensure_playing(Arc::clone(songbird), guild_id).await;

    let remaining: Vec<(String, String)> = collection
        .tracks
        .into_iter()
        .skip(first_index + 1)
        .map(|track| (track.title, track.artist))
        .collect();

    if !remaining.is_empty() {
        let token = queue::current_play_token(guild_id).await;
        let songbird = Arc::clone(songbird);
        tokio::spawn(async move {
            for chunk in remaining.chunks(10) {
                if !queue::play_token_matches(guild_id, token).await {
                    return;
                }
                let matched = search::match_tracks(chunk, 4).await;
                if !queue::play_token_matches(guild_id, token).await {
                    return;
                }
                let mut added_any = false;
                for hit in matched.into_iter().flatten() {
                    let track = song_source(hit);
                    queue::enqueue(
                        guild_id,
                        Queued::new(
                            track.source,
                            track.title,
                            track.artist,
                            track.duration,
                            Some(by.clone()),
                        ),
                    )
                    .await;
                    added_any = true;
                }
                if added_any {
                    queue::ensure_playing(Arc::clone(&songbird), guild_id).await;
                    panel::refresh_now(guild_id).await;
                }
            }
        });
    }

    let truncated = collection.truncated_by_limit || collection.hit_embed_cap;
    let mut message = if total_planned == 1 {
        format!("Added to queue · {label}")
    } else if truncated {
        format!("Queueing the first {total_planned} tracks · {label}")
    } else {
        format!("Queueing {} · {label}", crate::tracks_phrase(total_planned))
    };
    if let Some(note) = spotify_note(0, collection.hit_embed_cap, limit) {
        message.push_str(&format!(" ({note})"));
    }
    Ok(message)
}

/// Queue a saved playlist, joining voice first when the bot is not connected.
pub async fn play_saved(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    name: &str,
    tracks: &[SavedTrack],
) -> Result<String, String> {
    if tracks.is_empty() {
        return Err("That playlist is empty.".to_owned());
    }
    ensure_connected(ctx, songbird, guild_id, by.id).await?;
    queue::clear_stop(guild_id).await;

    for track in tracks {
        queue::enqueue(
            guild_id,
            Queued::new(
                queue::Source::Youtube(track.video_id.clone()),
                track.title.clone(),
                track.artist.clone(),
                track.duration.map(Duration::from_secs),
                Some(by.clone()),
            ),
        )
        .await;
    }
    queue::ensure_playing(Arc::clone(songbird), guild_id).await;
    Ok(format!(
        "Added {} · {name}",
        crate::tracks_phrase(tracks.len())
    ))
}

/// Queue a file already saved on the host, with the given title.
pub async fn request_file(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    path: &Path,
    title: &str,
) -> Result<String, String> {
    ensure_connected(ctx, songbird, guild_id, by.id).await?;
    queue::clear_stop(guild_id).await;

    queue::enqueue(
        guild_id,
        Queued::new(
            queue::Source::File(path.to_string_lossy().into_owned()),
            title.to_owned(),
            None,
            None,
            Some(by),
        ),
    )
    .await;
    queue::ensure_playing(Arc::clone(songbird), guild_id).await;
    Ok(format!("Added to queue · {title}"))
}

/// Queue one of the results of a `/search`, with its metadata already known.
pub async fn request_hit(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    by: RequestedBy,
    hit: search::SongHit,
) -> Result<String, String> {
    ensure_connected(ctx, songbird, guild_id, by.id).await?;
    queue::clear_stop(guild_id).await;

    let title = hit.title.clone();
    queue::enqueue(
        guild_id,
        Queued::new(
            queue::Source::Youtube(hit.video_id),
            title.clone(),
            (!hit.artist.trim().is_empty()).then_some(hit.artist),
            queue::parse_clock(&hit.duration),
            Some(by),
        ),
    )
    .await;
    queue::ensure_playing(Arc::clone(songbird), guild_id).await;
    Ok(format!("Added to queue · {title}"))
}

/// One join at a time per server, so a second request never takes a join that
/// is still being set up for a dead one.
static JOINING: LazyLock<DashMap<GuildId, Arc<Mutex<()>>>> = LazyLock::new(DashMap::new);

fn joining_lock(guild_id: GuildId) -> Arc<Mutex<()>> {
    let entry = JOINING
        .entry(guild_id)
        .or_insert_with(|| Arc::new(Mutex::new(())));
    Arc::clone(entry.value())
}

/// The bot's own voice channel as Discord last reported it: `None` when the
/// server is not in the cache, so nothing is known either way.
fn bot_voice_channel(ctx: &Context, guild_id: GuildId) -> Option<Option<ChannelId>> {
    let bot_id = ctx.cache.current_user().id;
    let guild = ctx.cache.guild(guild_id)?;
    Some(
        guild
            .voice_states
            .get(&bot_id)
            .and_then(|state| state.channel_id),
    )
}

/// Whether a call songbird still holds is one the bot can play through.
///
/// Songbird keeps a call after a failed join or a lost driver, and
/// `current_channel` keeps answering, so a call alone proves nothing:
/// Discord's own voice state has to agree. A server that is not cached is
/// taken on trust.
fn call_is_stale(call_has_channel: bool, bot_channel: Option<Option<ChannelId>>) -> bool {
    !call_has_channel || matches!(bot_channel, Some(None))
}

/// Drop a call the bot is no longer connected through, with everything that
/// was playing into it. Returns whether there was one.
async fn drop_stale_call(ctx: &Context, songbird: &Arc<Songbird>, guild_id: GuildId) -> bool {
    let Some(call) = songbird.get(guild_id) else {
        return false;
    };
    let call_has_channel = { call.lock().await.current_channel().is_some() };
    if !call_is_stale(call_has_channel, bot_voice_channel(ctx, guild_id)) {
        return false;
    }
    warn!(%guild_id, "dropping a voice call the bot is no longer connected through");
    if let Err(err) = leave(songbird, guild_id).await {
        warn!(%guild_id, %err, "could not drop the stale voice call");
    }
    true
}

/// Join the requester's channel when the bot is not really connected.
///
/// "Songbird has a call" is not "the bot is in voice": songbird keeps a call
/// after a failed join or a lost driver, so one failure used to leave every
/// later request playing into a dead call until the process restarted.
async fn ensure_connected(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    user_id: UserId,
) -> Result<(), String> {
    let lock = joining_lock(guild_id);
    let _joining = lock.lock().await;
    if songbird.get(guild_id).is_some() && !drop_stale_call(ctx, songbird, guild_id).await {
        return Ok(());
    }
    // Join the requester's channel: there is no configured default channel.
    join_locked(ctx, songbird, guild_id, user_id).await?;
    Ok(())
}

pub async fn skip(guild_id: GuildId) -> Result<String, String> {
    match queue::current_handle(guild_id).await {
        Some(handle) => {
            let stopped = handle.stop();
            // Drop the card metadata either way: the panel should name the next
            // track while its stream is still being prepared. `stop` also fails
            // when the track has already finished, which is not an error here.
            queue::clear_current_track(guild_id).await;
            if let Err(err) = stopped {
                warn!(%guild_id, error = %err, "skip: the track had already stopped");
            }
            Ok("Skipped".to_owned())
        }
        // Nothing on air but tracks queued: YouTube is refusing the next one,
        // so that is the one to skip.
        None => match queue::skip_stalled(guild_id).await {
            Some(_) => Ok("Skipped".to_owned()),
            None => Err("Nothing is playing.".to_owned()),
        },
    }
}

/// Play the queued track at `position` (1-based) now, keeping the entries it
/// skips over queued behind it. The panel's jump menu is the destructive twin.
pub async fn skip_to(
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    position: usize,
) -> Result<String, String> {
    let track = queue::skip_to(guild_id, position.saturating_sub(1)).await?;
    match queue::current_handle(guild_id).await {
        Some(handle) => {
            let stopped = handle.stop();
            queue::clear_current_track(guild_id).await;
            if let Err(err) = stopped {
                warn!(%guild_id, error = %err, "skip_to: the track had already stopped");
            }
        }
        // Nothing is on air: start the track we just moved to the front.
        None => queue::start_now(Arc::clone(songbird), guild_id).await,
    }
    Ok(format!("Skipping to · {}", track.title))
}

/// Drop one queued track, or an inclusive range of them (1-based), without
/// touching playback.
pub async fn remove(guild_id: GuildId, first: usize, last: usize) -> Result<String, String> {
    let mut removed =
        queue::remove_range(guild_id, first.saturating_sub(1), last.saturating_sub(1)).await?;
    match removed.len() {
        1 => Ok(format!("Removed · {}", removed.remove(0).title)),
        count => Ok(format!("Removed {count} tracks ({first}-{last})")),
    }
}

/// Reorder the queue; `to` is the track's final position (1-based).
pub async fn move_track(guild_id: GuildId, from: usize, to: usize) -> Result<String, String> {
    let track = queue::move_to(guild_id, from.saturating_sub(1), to.saturating_sub(1)).await?;
    Ok(format!("Moved {} to #{to}", track.title))
}

pub async fn stop(guild_id: GuildId) -> Result<String, String> {
    // Take effect at once rather than queueing behind a track that is still
    // being resolved: bump the token so that preparation stands down.
    queue::bump_play_token(guild_id).await;
    // Autoplay must not restart the session the user just ended.
    queue::request_stop(guild_id).await;
    queue::clear(guild_id).await;
    if let Some(handle) = queue::current_handle(guild_id).await {
        let _ = handle.stop();
    }
    queue::drop_proxy(guild_id).await;
    queue::reset_current(guild_id).await;
    Ok("Stopped and cleared the queue".to_owned())
}

pub async fn pause(guild_id: GuildId) -> Result<String, String> {
    match queue::current_handle(guild_id).await {
        Some(handle) => handle
            .pause()
            .map(|()| "Paused.".to_owned())
            .map_err(|err| err.to_string()),
        None => Err("Nothing is playing.".to_owned()),
    }
}

/// Jump within the current track: `1:30`, `90`, `+15` or `-15`.
pub async fn seek(guild_id: GuildId, spec: &str) -> Result<String, String> {
    let snapshot = queue::snapshot(guild_id).await;
    let Some(current) = snapshot.current else {
        return Err("Nothing is playing.".to_owned());
    };
    if current.live {
        return Err("Can't seek in a live stream.".to_owned());
    }
    let target = seek_target(snapshot.position, current.duration, spec)?;
    let Some(handle) = queue::current_handle(guild_id).await else {
        return Err("Nothing is playing.".to_owned());
    };

    match tokio::time::timeout(Duration::from_secs(10), handle.seek(target).result_async()).await {
        Ok(Ok(_)) => Ok(format!("Seeked to · {}", queue::format_clock(target))),
        Ok(Err(err)) => Err(format!("This track can't be seeked: {err}")),
        Err(_) => Err("Seeking took too long.".to_owned()),
    }
}

fn seek_target(
    position: Duration,
    duration: Option<Duration>,
    spec: &str,
) -> Result<Duration, String> {
    let spec = spec.trim();
    let (relative, clock) = match spec.chars().next() {
        Some('+') => (Some(1i64), &spec[1..]),
        Some('-') => (Some(-1i64), &spec[1..]),
        _ => (None, spec),
    };
    let usage = || "Use a time like 1:30, 90, +15 or -15.".to_owned();
    let amount = queue::parse_clock(clock).ok_or_else(usage)?;
    // `parse_clock` accepts up to u64::MAX seconds, and a plain `+` would
    // overflow and panic, so typed input must never reach unchecked arithmetic.
    let target = match relative {
        Some(sign) if sign > 0 => position.saturating_add(amount),
        Some(_) => position.saturating_sub(amount),
        None => amount,
    };
    match duration {
        Some(duration) => Ok(target.min(duration.saturating_sub(Duration::from_secs(1)))),
        // Without a known length there is nothing to clamp to; nothing real is
        // longer than a day.
        None if target > MAX_UNKNOWN_SEEK => Err(usage()),
        None => Ok(target),
    }
}

const MAX_UNKNOWN_SEEK: Duration = Duration::from_secs(24 * 60 * 60);

pub async fn resume(guild_id: GuildId) -> Result<String, String> {
    match queue::current_handle(guild_id).await {
        Some(handle) => handle
            .play()
            .map(|()| "Resumed.".to_owned())
            .map_err(|err| err.to_string()),
        // Nothing to resume, but a queue that stands still can be started.
        None => match queue::restart(guild_id).await {
            Some(true) => Ok("Resumed.".to_owned()),
            Some(false) => Err("Couldn't start the next track.".to_owned()),
            None => Err("Nothing is playing.".to_owned()),
        },
    }
}

pub async fn now_playing(guild_id: GuildId) -> Result<String, String> {
    let snapshot = queue::snapshot(guild_id).await;
    let Some(current) = snapshot.current else {
        return Err("Nothing is playing.".to_owned());
    };

    let mut message = format!("**{}**", current.title);
    if let Some(artist) = current
        .artist
        .as_deref()
        .filter(|artist| !artist.is_empty())
    {
        message.push_str(&format!("\n{artist}"));
    }
    let elapsed = queue::format_clock(snapshot.position);
    if current.live {
        message.push_str(&format!("\n{elapsed} · Live"));
    } else {
        message.push_str(&format!("\n{elapsed}"));
    }
    if let Some(duration) = current.duration.filter(|_| !current.live) {
        message.push_str(&format!(" / {}", queue::format_clock(duration)));
    }
    message.push_str(&format!(" · volume {:.0}%", snapshot.volume * 100.0));
    if snapshot.looping {
        message.push_str(" · loop on");
    }
    Ok(message)
}

/// Longest a title may be in the `/queue` text: eleven of them plus their
/// numbers stay far from Discord's 2000 characters.
const SUMMARY_TITLE: usize = 80;

fn clip(title: &str) -> String {
    let title = title.trim();
    if title.chars().count() <= SUMMARY_TITLE {
        return title.to_owned();
    }
    let kept: String = title.chars().take(SUMMARY_TITLE - 1).collect();
    format!("{}…", kept.trim_end())
}

pub async fn queue_summary(guild_id: GuildId) -> String {
    let snapshot = queue::snapshot(guild_id).await;
    let titles: Vec<&str> = snapshot
        .queue
        .iter()
        .take(10)
        .map(|item| item.title.as_str())
        .collect();
    summary_text(
        snapshot
            .current
            .as_ref()
            .map(|current| current.title.as_str()),
        &titles,
        snapshot.queue_len,
    )
}

fn summary_text(current: Option<&str>, queued: &[&str], queue_len: usize) -> String {
    let mut message = match current {
        Some(title) => format!("Playing: {}", clip(title)),
        None => "Nothing is playing.".to_owned(),
    };
    if queue_len == 0 {
        message.push_str("\nQueue is empty.");
        return message;
    }
    for (index, title) in queued.iter().take(10).enumerate() {
        message.push_str(&format!("\n{}. {}", index + 1, clip(title)));
    }
    if queue_len > 10 {
        message.push_str(&format!("\n…and {} more", queue_len - 10));
    }
    message
}

pub async fn toggle_loop(guild_id: GuildId) -> Result<String, String> {
    match queue::toggle_loop(guild_id).await {
        Ok(true) => Ok("Repeat on".to_owned()),
        Ok(false) => Ok("Repeat off".to_owned()),
        Err(err) => Err(err),
    }
}

pub async fn shuffle(guild_id: GuildId) -> Result<String, String> {
    let count = queue::shuffle(guild_id).await;
    if count < 2 {
        Err("The queue is too short to shuffle.".to_owned())
    } else {
        Ok(format!("Shuffled {count} queued tracks"))
    }
}

pub async fn clear(guild_id: GuildId) -> Result<String, String> {
    let removed = queue::clear(guild_id).await;
    Ok(format!("Cleared {removed} queued tracks"))
}

#[cfg(test)]
mod tests {
    use super::{PRIVATE_URL, call_is_stale, check_public_url, clip, seek_target, summary_text};
    use std::time::Duration;

    #[tokio::test]
    async fn links_to_private_places_are_refused_before_queueing() {
        for raw in [
            "http://127.0.0.1/a.mp3",
            "http://localhost:8080/a.mp3",
            "http://[::ffff:127.0.0.1]/a.mp3",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.5/a.mp3",
            "http://192.168.1.10/a.mp3",
            "http://172.16.0.1/a.mp3",
            "http://100.64.0.1/a.mp3",
            "http://[fd00::1]/a.mp3",
            "http://[fe80::1]/a.mp3",
            "http://nas.local/a.mp3",
            "http://metadata.google.internal/",
            "http://2130706433/",
        ] {
            assert_eq!(
                check_public_url(raw).await,
                Err(PRIVATE_URL.to_owned()),
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn other_schemes_and_broken_links_are_refused() {
        assert!(check_public_url("ftp://example.com/a.mp3").await.is_err());
        assert!(check_public_url("http://").await.is_err());
        assert!(check_public_url("http:///a.mp3").await.is_err());
    }

    #[tokio::test]
    async fn a_public_address_needs_no_lookup() {
        assert_eq!(check_public_url("http://93.184.216.34/a.mp3").await, Ok(()));
        assert_eq!(
            check_public_url("https://[2606:4700:4700::1111]/a.mp3").await,
            Ok(())
        );
    }

    #[test]
    fn long_titles_are_cut_so_the_queue_always_fits_in_a_message() {
        let long = "x".repeat(500);
        let clipped = clip(&long);
        assert_eq!(clipped.chars().count(), 80);
        assert!(clipped.ends_with('…'));
        assert_eq!(clip("Short"), "Short");
        assert_eq!(clip(&"y".repeat(80)), "y".repeat(80));
        // Wide characters count once each.
        assert_eq!(clip(&"曲".repeat(200)).chars().count(), 80);

        let titles = vec![long.as_str(); 10];
        let message = summary_text(Some(&long), &titles, 4000);
        assert!(
            message.chars().count() < 2000,
            "{}",
            message.chars().count()
        );
        assert!(message.contains("…and 3990 more"));
        assert!(message.starts_with("Playing: xxx"));
        assert_eq!(message.lines().count(), 12);
    }

    #[test]
    fn a_short_queue_reads_as_before() {
        assert_eq!(
            summary_text(Some("One"), &["Two", "Three"], 2),
            "Playing: One\n1. Two\n2. Three"
        );
        assert_eq!(
            summary_text(None, &[], 0),
            "Nothing is playing.\nQueue is empty."
        );
    }

    #[test]
    fn a_call_discord_does_not_know_about_is_stale() {
        use serenity::all::ChannelId;

        let channel = ChannelId::new(7);
        // A call with a channel that Discord confirms: the bot is in voice.
        assert!(!call_is_stale(true, Some(Some(channel))));
        // Songbird keeps the call, and its channel, after a failed join, while
        // Discord has no voice state for the bot: that is the dead call.
        assert!(call_is_stale(true, Some(None)));
        // No channel on the call's side is dead whatever Discord says.
        assert!(call_is_stale(false, Some(Some(channel))));
        assert!(call_is_stale(false, Some(None)));
        // A server that is not cached proves nothing against the call.
        assert!(!call_is_stale(true, None));
        assert!(call_is_stale(false, None));
    }

    #[test]
    fn seek_specs() {
        let position = Duration::from_secs(30);
        let duration = Some(Duration::from_secs(200));

        assert_eq!(
            seek_target(position, duration, "1:30").unwrap(),
            Duration::from_secs(90)
        );
        assert_eq!(
            seek_target(position, duration, "90").unwrap(),
            Duration::from_secs(90)
        );
        assert_eq!(
            seek_target(position, duration, "+15").unwrap(),
            Duration::from_secs(45)
        );
        assert_eq!(
            seek_target(position, duration, "-10").unwrap(),
            Duration::from_secs(20)
        );
        assert_eq!(
            seek_target(position, duration, "-99").unwrap(),
            Duration::ZERO
        );
        assert_eq!(
            seek_target(position, duration, "999").unwrap(),
            Duration::from_secs(199)
        );
        assert_eq!(
            seek_target(position, None, "999").unwrap(),
            Duration::from_secs(999)
        );
        assert!(seek_target(position, duration, "soon").is_err());
        assert!(seek_target(position, duration, "+").is_err());
    }

    #[test]
    fn huge_seeks_clamp_or_fail_instead_of_overflowing() {
        let position = Duration::from_secs(30);
        let max = "+18446744073709551615";

        assert_eq!(
            seek_target(position, Some(Duration::from_secs(200)), max).unwrap(),
            Duration::from_secs(199)
        );
        assert!(seek_target(position, None, max).is_err());
        assert!(seek_target(position, None, "18446744073709551615").is_err());
        assert_eq!(
            seek_target(position, None, "+15").unwrap(),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn spotify_notes_report_missing_tracks_and_embed_cap() {
        assert_eq!(super::spotify_note(0, false, 500), None);
        assert_eq!(
            super::spotify_note(0, true, 500).as_deref(),
            Some("Spotify links load up to 100 tracks")
        );
        // When the server's own limit is tighter than 100, the truncation
        // message already reflects the server limit, not Spotify's 100 cap.
        assert_eq!(super::spotify_note(0, true, 50), None);
        assert_eq!(
            super::spotify_note(3, true, 500).as_deref(),
            Some("3 not found · Spotify links load up to 100 tracks")
        );
        assert_eq!(
            super::spotify_note(2, false, 500).as_deref(),
            Some("2 not found")
        );
    }
}
