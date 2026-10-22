//! Leave voice when the channel has been empty for a while.
//!
//! The bot joins on demand (whoever asks for a song must be in a voice channel)
//! and has no configured default channel, so nothing else keeps it connected.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serenity::all::{ChannelId, Context, GuildId};
use tracing::{info, warn};

use crate::{panel, queue, settings};

const CHECK: Duration = Duration::from_secs(30);
const IDLE_AFTER: Duration = Duration::from_secs(15 * 60);

static STARTED: OnceLock<()> = OnceLock::new();

pub fn spawn(ctx: Context) {
    if STARTED.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CHECK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut alone_since: HashMap<GuildId, Instant> = HashMap::new();

        loop {
            interval.tick().await;
            let bot_id = { ctx.cache.current_user().id };

            for guild_id in ctx.cache.guilds() {
                // Which channel is the bot sitting in, and is anyone else there?
                let sitting = {
                    let Some(guild) = ctx.cache.guild(guild_id) else {
                        continue;
                    };
                    guild
                        .voice_states
                        .get(&bot_id)
                        .and_then(|state| state.channel_id)
                        .map(|channel| {
                            let others = guild
                                .voice_states
                                .values()
                                .filter(|state| {
                                    state.channel_id == Some(channel) && state.user_id != bot_id
                                })
                                .count();
                            (channel, others)
                        })
                };

                let Some((channel, others)) = sitting else {
                    alone_since.remove(&guild_id);
                    continue;
                };
                if others > 0 {
                    alone_since.remove(&guild_id);
                    continue;
                }
                // `/stay` keeps the bot in place even when the channel empties.
                if settings::stay_channel(guild_id).await.is_some() {
                    alone_since.remove(&guild_id);
                    continue;
                }

                let since = *alone_since.entry(guild_id).or_insert_with(Instant::now);
                if since.elapsed() < IDLE_AFTER {
                    continue;
                }
                alone_since.remove(&guild_id);
                leave(&ctx, guild_id, channel).await;
            }
        }
    });
}

async fn leave(ctx: &Context, guild_id: GuildId, channel: ChannelId) {
    let Some(songbird) = songbird::get(ctx).await else {
        return;
    };

    queue::bump_play_token(guild_id).await;
    // Do not let autoplay refill the queue on the way out.
    queue::request_stop(guild_id).await;
    queue::clear(guild_id).await;
    if let Some(handle) = queue::current_handle(guild_id).await {
        let _ = handle.stop();
    }
    queue::drop_proxy(guild_id).await;
    queue::reset_current(guild_id).await;

    match songbird.remove(guild_id).await {
        Ok(()) => info!(%guild_id, %channel, "left voice: empty for fifteen minutes"),
        Err(err) => warn!(%guild_id, error = %err, "could not leave the empty voice channel"),
    }
    panel::refresh_now(guild_id).await;
}
