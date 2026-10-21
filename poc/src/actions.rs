//! Shared commands, so slash commands, text-channel requests and the panel all
//! drive the exact same code paths.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serenity::all::{ChannelId, Context, GuildId, UserId};
use songbird::Songbird;
use tracing::warn;

use crate::queue::{self, Queued, RequestedBy};
use crate::{resolve, search};

pub async fn join_voice(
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
    songbird
        .join(guild_id, channel_id)
        .await
        .map_err(|err| format!("could not join <#{channel_id}>: {err}"))?;
    Ok(channel_id)
}

/// Everything a request needs once it has been resolved to a source.
pub struct ResolvedSource {
    pub source: queue::Source,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<Duration>,
}

/// Decide what a `/play` argument means: a YouTube link, a direct audio URL, a
/// file on the host, or a search phrase.
pub async fn resolve_source(raw: &str) -> Result<ResolvedSource, String> {
    if let Some(video_id) = queue::youtube_id(raw) {
        // Resolving now gives the queue a real title instead of a URL, and
        // catches videos the player refuses before they reach the queue.
        let resolved = resolve::resolve(&video_id)
            .await
            .map_err(|err| format!("could not resolve that video: {err}"))?;
        return Ok(ResolvedSource {
            source: queue::Source::Youtube(video_id),
            title: resolved.title,
            artist: (!resolved.author.trim().is_empty()).then_some(resolved.author),
            duration: resolved.duration,
        });
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Ok(ResolvedSource {
            source: queue::Source::Url(raw.to_owned()),
            title: raw.to_owned(),
            artist: None,
            duration: None,
        });
    }
    if Path::new(raw).exists() {
        let title = Path::new(raw)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(raw)
            .to_owned();
        return Ok(ResolvedSource {
            source: queue::Source::File(raw.to_owned()),
            title,
            artist: None,
            duration: None,
        });
    }

    let hits = search::search_songs(raw, 1)
        .await
        .map_err(|err| format!("search failed: {err}"))?;
    let Some(hit) = hits.into_iter().next() else {
        return Err(format!("No results for “{raw}”."));
    };
    Ok(ResolvedSource {
        source: queue::Source::Youtube(hit.video_id),
        title: hit.title,
        artist: (!hit.artist.trim().is_empty()).then_some(hit.artist),
        duration: queue::parse_clock(&hit.duration),
    })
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
    ensure_connected(ctx, songbird, guild_id, by.id).await?;
    queue::clear_stop(guild_id).await;

    let resolved = resolve_source(raw).await?;
    let title = resolved.title.clone();
    queue::enqueue(
        guild_id,
        Queued {
            source: resolved.source,
            title: title.clone(),
            artist: resolved.artist,
            duration: resolved.duration,
            requester: Some(by),
        },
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
        Queued {
            source: queue::Source::Youtube(hit.video_id),
            title: title.clone(),
            artist: (!hit.artist.trim().is_empty()).then_some(hit.artist),
            duration: queue::parse_clock(&hit.duration),
            requester: Some(by),
        },
    )
    .await;
    queue::ensure_playing(Arc::clone(songbird), guild_id).await;
    Ok(format!("Added to queue · {title}"))
}

/// Join the configured voice channel, or the requester's, when not connected.
async fn ensure_connected(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    user_id: UserId,
) -> Result<(), String> {
    if songbird.get(guild_id).is_some() {
        return Ok(());
    }
    // Join the requester's channel: there is no configured default channel.
    join_voice(ctx, songbird, guild_id, user_id).await?;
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
            Ok("Skipped.".to_owned())
        }
        None => Err("Nothing is playing.".to_owned()),
    }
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
    Ok("Stopped and cleared the queue.".to_owned())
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

pub async fn resume(guild_id: GuildId) -> Result<String, String> {
    match queue::current_handle(guild_id).await {
        Some(handle) => handle
            .play()
            .map(|()| "Resumed.".to_owned())
            .map_err(|err| err.to_string()),
        None => Err("Nothing is playing.".to_owned()),
    }
}

pub async fn now_playing(guild_id: GuildId) -> Result<String, String> {
    let snapshot = queue::snapshot(guild_id).await;
    let Some(current) = snapshot.current else {
        return Err("Nothing is playing.".to_owned());
    };

    let mut message = format!("**{}**", current.title);
    if let Some(artist) = current.artist.as_deref().filter(|artist| !artist.is_empty()) {
        message.push_str(&format!("\n{artist}"));
    }
    message.push_str(&format!("\n{}", queue::format_clock(snapshot.position)));
    if let Some(duration) = current.duration {
        message.push_str(&format!(" / {}", queue::format_clock(duration)));
    }
    message.push_str(&format!(" · volume {:.0}%", snapshot.volume * 100.0));
    if snapshot.looping {
        message.push_str(" · loop on");
    }
    Ok(message)
}

pub async fn queue_summary(guild_id: GuildId) -> String {
    let snapshot = queue::snapshot(guild_id).await;
    let mut message = match &snapshot.current {
        Some(current) => format!("Playing: {}", current.title),
        None => "Nothing is playing.".to_owned(),
    };
    if snapshot.queue_len == 0 {
        message.push_str("\nQueue is empty.");
        return message;
    }
    for (index, item) in snapshot.queue.iter().take(10).enumerate() {
        message.push_str(&format!("\n{}. {}", index + 1, item.title));
    }
    if snapshot.queue_len > 10 {
        message.push_str(&format!("\n…and {} more", snapshot.queue_len - 10));
    }
    message
}

pub async fn toggle_loop(guild_id: GuildId) -> Result<String, String> {
    match queue::toggle_loop(guild_id).await {
        Ok(true) => Ok("🔂 Looping the current track.".to_owned()),
        Ok(false) => Ok("➡️ Loop disabled.".to_owned()),
        Err(err) => Err(err),
    }
}

pub async fn shuffle(guild_id: GuildId) -> Result<String, String> {
    let count = queue::shuffle(guild_id).await;
    if count < 2 {
        Err("The queue is too short to shuffle.".to_owned())
    } else {
        Ok(format!("Shuffled {count} queued tracks."))
    }
}

pub async fn clear(guild_id: GuildId) -> Result<String, String> {
    let removed = queue::clear(guild_id).await;
    Ok(format!("Cleared {removed} queued tracks."))
}

