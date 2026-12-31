//! A small Discord music bot: gateway, voice, a queue, YouTube Music search and
//! playback, text-channel requests, and one pinned panel per managed channel.
//! Playback is resolved through the VISIONOS player endpoint and re-served by a
//! local range proxy.

mod actions;
mod attachments;
mod help;
mod icons;
mod live;
mod panel;
mod permissions;
mod playlists;
mod proxy;
mod queue;
mod resolve;
mod search;
mod settings;
mod spotify;
mod stats;
mod voice;
mod ytmusic;

use std::env;
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serenity::all::{
    Attachment, ButtonStyle, ChannelId, ChannelType, Client, CommandInteraction, CommandOptionType,
    ComponentInteraction, ComponentInteractionDataKind, Context, CreateActionRow,
    CreateAllowedMentions, CreateButton, CreateCommand, CreateCommandOption,
    CreateInteractionResponseFollowup, CreateMessage, CreateSelectMenu, CreateSelectMenuKind,
    CreateSelectMenuOption, EditInteractionResponse, EditMessage, EventHandler, GatewayError,
    GatewayIntents, Guild, GuildChannel, GuildId, Interaction, Message, MessageBuilder,
    MessageFlags, MessageId, PartialChannel, Permissions, Ready, ResolvedOption, ResolvedValue,
    RoleId, UnavailableGuild, UserId, VoiceState,
};
use songbird::{SerenityInit, Songbird};
use tracing::{error, info, warn};

use crate::playlists::SavedTrack;
use crate::queue::RequestedBy;

/// Per-user cooldown for text-channel requests.
static COOLDOWN: LazyLock<DashMap<UserId, Instant>> = LazyLock::new(DashMap::new);
/// Guilds for which slash commands have already been registered this run.
static REGISTERED: LazyLock<DashMap<GuildId, ()>> = LazyLock::new(DashMap::new);
const COOLDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUERY_LEN: usize = 500;
/// How long a cooldown entry is kept for the occasional prune. Entries are tiny,
/// but a long-lived bot in many guilds must not accumulate one per user forever.
const COOLDOWN_RETENTION: Duration = Duration::from_secs(60);

/// Results of a recent `/search`, keyed by the ephemeral message that carries
/// the picker, so choosing a track needs no second lookup.
struct SearchSession {
    hits: Vec<search::SongHit>,
    /// The guild the search was asked from.
    guild_id: GuildId,
    at: Instant,
}

static SEARCHES: LazyLock<DashMap<MessageId, SearchSession>> = LazyLock::new(DashMap::new);
const SEARCH_TTL: Duration = Duration::from_secs(15 * 60);

/// Prefix for "show me the results" in the managed channel: bare text queues
/// the best match, `!text` opens the picker. Song titles almost never start
/// with a bang, so this steals practically nothing from normal requests.
const SEARCH_PREFIX: char = '!';
/// A shared picker posted in the channel: where, and who searched. Only that
/// person picks from it, and a new search replaces only their own.
struct Picker {
    channel: ChannelId,
    owner: UserId,
    owner_name: String,
}

static PICKERS: LazyLock<DashMap<MessageId, Picker>> = LazyLock::new(DashMap::new);
const PICKER_TTL: Duration = Duration::from_secs(90);

fn text_requests_enabled() -> bool {
    parse_text_requests(env::var("ENABLE_TEXT_REQUESTS").ok().as_deref())
}

/// On unless set to `false`: the panel is the bot's main feature.
fn parse_text_requests(value: Option<&str>) -> bool {
    !value.is_some_and(|value| value.trim().eq_ignore_ascii_case("false"))
}

struct Handler;

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!("connected as {}", ready.user.name);

        // A re-identify fires `ready` again; re-registering everything would
        // reset the panel's edit limiter and rejoin channels on every wobble.
        static READY_ONCE: OnceLock<()> = OnceLock::new();
        if READY_ONCE.set(()).is_err() {
            info!("reconnected; one-time setup already ran");
            return;
        }

        // Register per guild: guild commands show up instantly, and every
        // server the bot is in (not just one configured id) gets them.
        let guilds = ctx.cache.guilds();
        if guilds.is_empty() {
            warn!("no guilds in the cache yet; commands will register as they arrive");
        }
        for guild_id in guilds {
            register_commands(&ctx, guild_id).await;
        }

        // Icons first, so restored panels render with them. Then repost
        // broken panels, rejoin configured voice channels, and start the
        // reconciler that keeps the panel in step with playback.
        icons::sync(&ctx).await;
        panel::restore(&ctx).await;
        voice::spawn(ctx.clone());

        // `/stay` promises to be back after a restart.
        for (guild_id, channel_id) in settings::stay_channels().await {
            let Some(songbird) = songbird::get(&ctx).await else {
                break;
            };
            match songbird.join(guild_id, channel_id).await {
                Ok(_) => info!(%guild_id, %channel_id, "rejoined for stay mode"),
                Err(err) => {
                    warn!(%guild_id, %channel_id, error = %err, "could not rejoin for stay mode")
                }
            }
        }

        // Unattended path used by the measurement runs: join a fixed channel and
        // optionally queue a comma-separated list of sources.
        if let (Ok(guild), Ok(voice)) = (env::var("TAYAMA_GUILD_ID"), env::var("TAYAMA_VOICE_ID")) {
            let (Ok(guild), Ok(voice)) = (guild.parse::<u64>(), voice.parse::<u64>()) else {
                warn!("TAYAMA_GUILD_ID / TAYAMA_VOICE_ID are not numeric ids");
                return;
            };
            let Some(songbird) = songbird::get(&ctx).await else {
                error!("songbird is not registered");
                return;
            };
            let guild_id = GuildId::new(guild);
            let channel_id = ChannelId::new(voice);
            match songbird.join(guild_id, channel_id).await {
                Ok(_) => info!(%channel_id, "joined voice channel"),
                Err(err) => {
                    error!("voice join failed: {err}");
                    return;
                }
            }
            if let Ok(value) = env::var("TAYAMA_PLAY").or_else(|_| env::var("TAYAMA_FILE")) {
                for item in value
                    .split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                {
                    // A path is only meaningful here, for the unattended
                    // measurement runs; users cannot reach the host filesystem.
                    if Path::new(item).is_file() {
                        let title = Path::new(item)
                            .file_stem()
                            .and_then(|stem| stem.to_str())
                            .unwrap_or(item)
                            .to_owned();
                        queue::enqueue(
                            guild_id,
                            queue::Queued::new(
                                queue::Source::File(item.to_owned()),
                                title,
                                None,
                                None,
                                None,
                            ),
                        )
                        .await;
                        continue;
                    }
                    match actions::resolve_request(item).await {
                        Ok(request) => {
                            for track in request.tracks {
                                queue::enqueue(
                                    guild_id,
                                    queue::Queued::new(
                                        track.source,
                                        track.title,
                                        track.artist,
                                        track.duration,
                                        None,
                                    ),
                                )
                                .await;
                            }
                        }
                        Err(err) => warn!(%item, %err, "could not queue the unattended source"),
                    }
                }
                queue::play_next(Arc::clone(&songbird), guild_id).await;
            }
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(command) => handle_command(&ctx, command).await,
            Interaction::Component(component) => {
                if component.data.custom_id.starts_with("search:") {
                    handle_search_component(&ctx, &component).await;
                } else {
                    panel::handle_component(&ctx, &component).await;
                }
            }
            _ => {}
        }
    }

    async fn message(&self, ctx: Context, message: Message) {
        let Some(guild_id) = message.guild_id else {
            return;
        };
        let from_me = message.author.id == ctx.cache.current_user().id;
        panel::note_message(
            guild_id,
            message.channel_id,
            message.id,
            from_me,
            !message.components.is_empty(),
        )
        .await;

        let Some(channel_id) = managed_channel(guild_id).await else {
            return;
        };
        if message.channel_id != channel_id {
            return;
        }

        // The panel is the one message that stays.
        if panel::is_panel_message(guild_id, message.id).await {
            return;
        }

        if message.author.bot {
            // In panel mode the channel belongs to the panel, but interactive
            // messages (the panel itself, an open search picker) are kept.
            if panel::has_panel(guild_id) && message.components.is_empty() {
                let _ = message.delete(&ctx.http).await;
            }
            return;
        }

        if !text_requests_enabled() {
            return;
        }

        let content = message.content.trim().to_owned();
        let audio = message.attachments.iter().any(is_audio_attachment);

        // Delete first: the channel is a control surface, not a conversation.
        // An attachment is the exception: its CDN link dies with the message, so
        // the file is copied out first and the message goes right after.
        if !audio {
            remove_message(&ctx, &message).await;
        }

        if content.chars().count() > MAX_QUERY_LEN {
            if audio {
                remove_message(&ctx, &message).await;
            }
            feedback(&ctx, guild_id, channel_id, "That request is too long.").await;
            return;
        }
        // Gateway messages arrive without resolved permissions, so the
        // administrator flag comes from the cache instead.
        let is_admin = ctx.cache.guild(guild_id).is_some_and(|guild| {
            permissions::is_request_admin(&guild, message.member.as_deref(), message.author.id)
        });

        if !cooldown_ok(message.author.id) {
            if audio {
                remove_message(&ctx, &message).await;
            }
            feedback(&ctx, guild_id, channel_id, "Slow down a moment.").await;
            return;
        }

        let by = RequestedBy {
            id: message.author.id,
            name: message
                .member
                .as_ref()
                .and_then(|member| member.nick.clone())
                .or_else(|| message.author.global_name.clone())
                .unwrap_or_else(|| message.author.name.clone()),
        };

        // A dropped file is a request, whether or not it has a caption.
        if audio {
            let result = queue_attachments(&ctx, guild_id, &message, by).await;
            remove_message(&ctx, &message).await;
            report(&ctx, guild_id, channel_id, result).await;
            return;
        }

        if content.is_empty() {
            return;
        }
        if let Some(query) = content.strip_prefix(SEARCH_PREFIX) {
            open_search_from_text(&ctx, guild_id, channel_id, &by, query).await;
            return;
        }

        let control = control_for(&content);
        if control.as_ref().is_some_and(Control::changes_playback)
            && !permissions::is_dj_requester(
                message.member.as_deref(),
                settings::dj_enforced(guild_id).await,
                is_admin,
            )
        {
            feedback(&ctx, guild_id, channel_id, "Only the DJ can do that.").await;
            return;
        }

        let result = match control {
            Some(Control::Skip) => actions::skip(guild_id).await,
            Some(Control::Stop) => actions::stop(guild_id).await,
            Some(Control::Pause) => actions::pause(guild_id).await,
            Some(Control::Resume) => actions::resume(guild_id).await,
            Some(Control::NowPlaying) => short_now_playing(guild_id).await,
            Some(Control::Queue) => Ok(short_queue(guild_id).await),
            Some(Control::Loop) => queue::toggle_loop(guild_id)
                .await
                .map(|looping| if looping { "Repeat on" } else { "Repeat off" }.to_owned()),
            Some(Control::Shuffle) => actions::shuffle(guild_id).await,
            Some(Control::JumpSongs) => change_jump_mode(guild_id, None).await,
            Some(Control::Seek(spec)) => actions::seek(guild_id, &spec).await,
            Some(Control::Remove(first, last)) => actions::remove(guild_id, first, last).await,
            Some(Control::Move(from, to)) => actions::move_track(guild_id, from, to).await,
            Some(Control::SkipTo(position)) => match songbird::get(&ctx).await {
                Some(manager) => actions::skip_to(&manager, guild_id, position).await,
                None => Err("Still starting up. Try again in a moment.".to_owned()),
            },
            None => match songbird::get(&ctx).await {
                Some(songbird) => actions::request(&ctx, &songbird, guild_id, by, &content).await,
                None => Err("Still starting up. Try again in a moment.".to_owned()),
            },
        };

        report(&ctx, guild_id, channel_id, result).await;
        // A plain request channel has no panel of its own.
        if !panel::has_panel(guild_id) && in_voice(&ctx, guild_id).await {
            panel::anchor_floating(guild_id, channel_id).await;
        }
    }

    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        // The bot left voice, however it happened: the floating player goes.
        if new.channel_id.is_none()
            && new.user_id == ctx.cache.current_user().id
            && let Some(guild_id) = new.guild_id
        {
            panel::drop_floating(guild_id).await;
        }
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, is_new: Option<bool>) {
        if !REGISTERED.contains_key(&guild.id) {
            if is_new == Some(true) {
                info!(guild_id = %guild.id, "joined a guild; registering commands");
            } else {
                info!(guild_id = %guild.id, "guild arrived after ready; registering commands");
            }
            register_commands(&ctx, guild.id).await;
        }
    }

    async fn guild_delete(
        &self,
        _ctx: Context,
        incomplete: UnavailableGuild,
        _full: Option<Guild>,
    ) {
        if !incomplete.unavailable {
            info!(guild_id = %incomplete.id, "left guild; cleaning up state");
            REGISTERED.remove(&incomplete.id);
            panel::forget_guild(incomplete.id).await;
            queue::forget(incomplete.id);
        }
    }

    async fn message_delete(
        &self,
        _ctx: Context,
        _channel_id: ChannelId,
        deleted_message_id: MessageId,
        guild_id: Option<GuildId>,
    ) {
        let Some(guild_id) = guild_id else {
            return;
        };
        if panel::is_panel_message(guild_id, deleted_message_id).await {
            info!(%guild_id, "panel message was deleted; reposting");
            panel::repost(guild_id).await;
        }
        panel::floating_deleted(guild_id, deleted_message_id).await;
    }

    async fn channel_delete(
        &self,
        _ctx: Context,
        channel: GuildChannel,
        _messages: Option<Vec<Message>>,
    ) {
        panel::forget_channel(channel.guild_id, channel.id).await;
    }
}

#[derive(Debug, PartialEq)]
enum Control {
    Skip,
    Stop,
    Pause,
    Resume,
    NowPlaying,
    Queue,
    Loop,
    Shuffle,
    JumpSongs,
    Seek(String),
    /// An inclusive range of positions; `remove 3` is `Remove(3, 3)`.
    Remove(usize, usize),
    Move(usize, usize),
    SkipTo(usize),
}

impl Control {
    /// Read-only controls stay available to everyone; the rest need the DJ role
    /// when one is configured.
    fn changes_playback(&self) -> bool {
        !matches!(self, Self::NowPlaying | Self::Queue)
    }
}

/// Control words typed in the managed channel instead of a song request.
/// Positions are 1-based, exactly as `/queue` numbers them.
fn control_for(text: &str) -> Option<Control> {
    let mut words = text.split_whitespace();
    let head = words.next()?.to_ascii_lowercase();

    // Positional forms first, so `remove 3` never becomes a search.
    match head.as_str() {
        "remove" | "rm" => {
            return span(words.next()?).map(|(first, last)| Control::Remove(first, last));
        }
        "move" | "mv" => {
            let from = position(words.next())?;
            let to = position(words.next())?;
            return Some(Control::Move(from, to));
        }
        "skipto" | "sk" => return position(words.next()).map(Control::SkipTo),
        "seek" => return words.next().map(|spec| Control::Seek(spec.to_owned())),
        _ => {}
    }

    // Everything else is a single exact word: `stop this train` is a request.
    if words.next().is_some() {
        return None;
    }
    match head.as_str() {
        "skip" | "next" | "s" => Some(Control::Skip),
        "stop" => Some(Control::Stop),
        "pause" => Some(Control::Pause),
        "resume" => Some(Control::Resume),
        "np" | "nowplaying" => Some(Control::NowPlaying),
        "queue" | "q" => Some(Control::Queue),
        "loop" => Some(Control::Loop),
        "shuffle" => Some(Control::Shuffle),
        "jumpsongs" => Some(Control::JumpSongs),
        _ => None,
    }
}

/// Commands whose success is posted for the whole channel in a server without
/// a panel channel. Lookups, searches and settings stay private.
fn is_public_result(name: &str, subcommand: Option<&str>) -> bool {
    match name {
        "playlist" => subcommand == Some("play"),
        "play" | "next" | "skip" | "back" | "stop" | "pause" | "resume" | "seek" | "loop"
        | "shuffle" | "clear" | "remove" | "move" | "skipto" | "volume" | "join" | "autoplay" => {
            true
        }
        _ => false,
    }
}

/// Whether the bot is connected to a voice channel in this guild.
async fn in_voice(ctx: &Context, guild_id: GuildId) -> bool {
    let Some(songbird) = songbird::get(ctx).await else {
        return false;
    };
    let Some(call) = songbird.get(guild_id) else {
        return false;
    };
    call.lock().await.current_channel().is_some()
}

/// Post a command's answer for everyone, under the name of whoever asked. It
/// replaces the previous one, so the channel keeps only the latest.
async fn announce(
    ctx: &Context,
    guild_id: GuildId,
    channel_id: ChannelId,
    who: &str,
    text: &str,
) -> bool {
    let content = MessageBuilder::new()
        .push_bold_safe(who)
        .push(" · ")
        .push(text)
        .build();
    let builder = CreateMessage::new()
        .content(content)
        .allowed_mentions(CreateAllowedMentions::new());
    match channel_id.send_message(&ctx.http, builder).await {
        Ok(message) => {
            panel::replace_note(guild_id, channel_id, message.id).await;
            true
        }
        Err(err) => {
            warn!(%channel_id, error = %err, "could not post a public answer");
            false
        }
    }
}

/// Commands that change playback, as opposed to adding to the queue.
fn is_control_command(name: &str) -> bool {
    matches!(
        name,
        "skip"
            | "stop"
            | "pause"
            | "resume"
            | "back"
            | "clear"
            | "leave"
            | "remove"
            | "move"
            | "skipto"
            | "seek"
            | "loop"
            | "shuffle"
            | "volume"
            | "jumpsongs"
            | "fade"
            | "autoplay"
            | "stay"
    )
}

fn position(word: Option<&str>) -> Option<usize> {
    word?.parse::<usize>().ok().filter(|position| *position > 0)
}

/// `3` or `1-5` (either order) as an inclusive, 1-based range of positions.
fn span(word: &str) -> Option<(usize, usize)> {
    match word.split_once('-') {
        Some((a, b)) => {
            let (a, b) = (position(Some(a))?, position(Some(b))?);
            Some((a.min(b), a.max(b)))
        }
        None => position(Some(word)).map(|single| (single, single)),
    }
}

fn cooldown_ok(user: UserId) -> bool {
    let now = Instant::now();
    if let Some(last) = COOLDOWN.get(&user)
        && now.duration_since(*last) < COOLDOWN_TIMEOUT
    {
        return false;
    }
    COOLDOWN.retain(|_, at| now.duration_since(*at) < COOLDOWN_RETENTION);
    COOLDOWN.insert(user, now);
    true
}

/// The channel a guild treats as its music surface: the panel channel if one is
/// deployed, otherwise the legacy `/requestchannel` setting.
async fn managed_channel(guild_id: GuildId) -> Option<ChannelId> {
    if let Some(channel) = panel::panel_channel(guild_id) {
        return Some(channel);
    }
    settings::request_channel(guild_id).await
}

/// Answer a text request. With a panel the answer is a transient line inside the
/// panel, so the channel never gains a second message.
async fn feedback(
    ctx: &Context,
    guild_id: GuildId,
    channel_id: ChannelId,
    text: impl Into<String>,
) {
    let text = text.into();
    if panel::has_panel(guild_id) {
        panel::flash(guild_id, text);
        panel::refresh_now(guild_id).await;
    } else {
        notify(ctx, channel_id, text, 10).await;
    }
}

async fn remove_message(ctx: &Context, message: &Message) {
    let _ = message.delete(&ctx.http).await;
}

async fn report(
    ctx: &Context,
    guild_id: GuildId,
    channel_id: ChannelId,
    result: Result<String, String>,
) {
    let (Ok(text) | Err(text)) = result;
    feedback(ctx, guild_id, channel_id, text).await;
}

/// Queue every audio file attached to a managed-channel message.
async fn queue_attachments(
    ctx: &Context,
    guild_id: GuildId,
    message: &Message,
    by: RequestedBy,
) -> Result<String, String> {
    let Some(songbird) = songbird::get(ctx).await else {
        return Err("Still starting up. Try again in a moment.".to_owned());
    };
    let mut added = 0usize;
    let mut last = String::new();
    for attachment in message
        .attachments
        .iter()
        .filter(|attachment| is_audio_attachment(attachment))
    {
        let title = attachment_title(&attachment.filename);
        let path =
            match attachments::download(attachment.id.get(), &attachment.url, &attachment.filename)
                .await
            {
                Ok(path) => path,
                Err(err) => {
                    if added == 0 {
                        return Err(err);
                    }
                    warn!(%guild_id, %err, "an attachment could not be downloaded");
                    continue;
                }
            };
        match actions::request_file(ctx, &songbird, guild_id, by.clone(), &path, &title).await {
            Ok(text) => {
                added += 1;
                last = text;
            }
            Err(err) if added == 0 => return Err(err),
            Err(err) => warn!(%guild_id, %err, "an attachment could not be queued"),
        }
    }
    match added {
        0 => Err("That file is not an audio track.".to_owned()),
        1 => Ok(last),
        count => Ok(format!("Added {count} tracks · attachments")),
    }
}

fn is_audio_attachment(attachment: &Attachment) -> bool {
    if attachment
        .content_type
        .as_deref()
        .is_some_and(|kind| kind.starts_with("audio/"))
    {
        return true;
    }
    let name = attachment.filename.to_ascii_lowercase();
    [
        ".mp3", ".m4a", ".aac", ".ogg", ".opus", ".wav", ".flac", ".webm",
    ]
    .iter()
    .any(|extension| name.ends_with(extension))
}

fn attachment_title(filename: &str) -> String {
    Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename)
        .to_owned()
}

async fn register_commands(ctx: &Context, guild_id: GuildId) {
    // Claim the guild before the HTTP call so concurrent `ready` and
    // `guild_create` events don't double-register and trip Discord's 60 s
    // per-guild command rate limit.
    if REGISTERED.insert(guild_id, ()).is_some() {
        return;
    }
    match guild_id.set_commands(&ctx.http, commands()).await {
        Ok(cmds) => info!(%guild_id, count = cmds.len(), "registered guild commands"),
        Err(err) => {
            REGISTERED.remove(&guild_id);
            error!(%guild_id, error = %err, "guild command registration failed");
        }
    }
}

async fn handle_command(ctx: &Context, command: CommandInteraction) {
    let Some(guild_id) = command.guild_id else {
        return;
    };

    // Defer first: search plus resolve can exceed Discord's 3 s window.
    if let Err(err) = command.defer_ephemeral(&ctx.http).await {
        error!("could not defer the interaction: {err}");
        return;
    }

    if is_control_command(&command.data.name)
        && !permissions::is_dj_member(
            command.member.as_deref(),
            settings::dj_enforced(guild_id).await,
        )
    {
        respond(ctx, &command, "Only the DJ can do that.").await;
        return;
    }

    // Search answers with a picker, not a list of links, and needs no voice.
    if command.data.name == "search" {
        search_command(ctx, &command, guild_id).await;
        return;
    }
    if command.data.name == "commands" {
        commands_command(ctx, &command).await;
        return;
    }

    let Some(songbird) = songbird::get(ctx).await else {
        respond(ctx, &command, "Still starting up. Try again in a moment.").await;
        return;
    };
    let user_id = command
        .member
        .as_ref()
        .map_or(command.user.id, |member| member.user.id);

    let result = match command.data.name.as_str() {
        "join" => actions::join_voice(ctx, &songbird, guild_id, user_id)
            .await
            .map(|channel| format!("Joined <#{channel}>")),
        "stay" => stay_command(ctx, &command, &songbird, guild_id, user_id).await,
        "djrole" => set_dj_role_command(&command, guild_id, role_named(&command, "role")).await,
        "djmode" => djmode_command(&command, guild_id, boolean_named(&command, "enabled")).await,
        "leave" => {
            let _ = settings::set_stay_channel(guild_id, None).await;
            let result = actions::leave(&songbird, guild_id).await;
            queue::forget(guild_id);
            result.map(|()| "Left the voice channel".to_owned())
        }
        "play" => {
            let raw = string_named(&command, "source").unwrap_or_default();
            let raw = raw.trim();
            if raw.is_empty() {
                Err("Usage: /play <song name | YouTube URL | playlist>".to_owned())
            } else if raw.chars().count() > MAX_QUERY_LEN {
                Err("That request is too long.".to_owned())
            } else {
                actions::request(ctx, &songbird, guild_id, requested_by(&command), raw).await
            }
        }
        "next" => {
            let raw = string_named(&command, "source").unwrap_or_default();
            let raw = raw.trim();
            if raw.is_empty() {
                Err("Usage: /next <song name | YouTube URL | playlist>".to_owned())
            } else if raw.chars().count() > MAX_QUERY_LEN {
                Err("That request is too long.".to_owned())
            } else {
                actions::request_next(ctx, &songbird, guild_id, requested_by(&command), raw).await
            }
        }
        "remove" => match integer_named(&command, "position") {
            Some(position) => {
                let first = position.max(1) as usize;
                let last = integer_named(&command, "to").map_or(first, |to| to.max(1) as usize);
                actions::remove(guild_id, first.min(last), first.max(last)).await
            }
            None => Err("Usage: /remove <position> [to]".to_owned()),
        },
        "move" => match (
            integer_named(&command, "from"),
            integer_named(&command, "to"),
        ) {
            (Some(from), Some(to)) => {
                actions::move_track(guild_id, from.max(1) as usize, to.max(1) as usize).await
            }
            _ => Err("Usage: /move <from> <to>".to_owned()),
        },
        "skipto" => match integer_named(&command, "position") {
            Some(position) => actions::skip_to(&songbird, guild_id, position.max(1) as usize).await,
            None => Err("Usage: /skipto <position>".to_owned()),
        },
        "seek" => {
            let spec = string_named(&command, "position").unwrap_or_default();
            actions::seek(guild_id, &spec).await
        }
        "pause" => actions::pause(guild_id).await,
        "resume" => actions::resume(guild_id).await,
        "skip" => actions::skip(guild_id).await,
        "stop" => actions::stop(guild_id).await,
        "queue" => Ok(actions::queue_summary(guild_id).await),
        "nowplaying" => actions::now_playing(guild_id).await,
        "volume" => {
            let percent = integer_named(&command, "percent")
                .unwrap_or(100)
                .clamp(0, 200);
            match queue::set_volume(guild_id, percent as f32 / 100.0).await {
                Ok(volume) => Ok(format!("Volume set to {:.0}%", volume * 100.0)),
                Err(err) => Err(err),
            }
        }
        "loop" => actions::toggle_loop(guild_id).await,
        "shuffle" => actions::shuffle(guild_id).await,
        "jumpsongs" => change_jump_mode(guild_id, boolean_named(&command, "enabled")).await,
        "fade" => match integer_named(&command, "seconds") {
            Some(seconds) => {
                let seconds = seconds.clamp(0, settings::FADE_MAX as i64) as u64;
                settings::set_fade(guild_id, seconds)
                    .await
                    .map_err(setting_error)
                    .map(|()| match seconds {
                        0 => "Fades off".to_owned(),
                        seconds => format!("Tracks fade in and out over {seconds}s"),
                    })
            }
            None => Err("Usage: /fade <seconds>".to_owned()),
        },
        "autoplay" => {
            change_autoplay(
                guild_id,
                boolean_named(&command, "enabled"),
                integer_named(&command, "count"),
                integer_named(&command, "window"),
            )
            .await
        }
        "back" => match queue::back(guild_id).await {
            Some(title) => Ok(format!("Playing previous · {title}")),
            None => Err("There is no previous track.".to_owned()),
        },
        "clear" => actions::clear(guild_id).await,
        "playlist" => playlist_command(ctx, &command, guild_id, &songbird).await,
        "requestchannel" => set_request_channel(&command, guild_id).await,
        "setup" => setup_command(ctx, &command, guild_id).await,
        "teardown" => teardown_command(ctx, &command, guild_id).await,
        other => Err(format!("Unknown command `{other}`.")),
    };

    // Without a panel channel a successful change is everyone's business: it
    // is posted in the channel, and the floating player follows it.
    let public = !panel::has_panel(guild_id)
        && is_public_result(
            &command.data.name,
            subcommand(&command).map(|(name, _)| name),
        );
    match result {
        Ok(message) => {
            let who = requested_by(&command).name;
            if public && announce(ctx, guild_id, command.channel_id, &who, &message).await {
                let _ = command.delete_response(&ctx.http).await;
                if in_voice(ctx, guild_id).await {
                    panel::anchor_floating(guild_id, command.channel_id).await;
                }
            } else {
                respond(ctx, &command, message).await;
            }
        }
        Err(message) => respond(ctx, &command, message).await,
    }

    panel::refresh_now(guild_id).await;
}

/// Short, single-line replies for the text-control words: the panel already
/// shows the long form, and a flash is one line of small text.
async fn short_now_playing(guild_id: GuildId) -> Result<String, String> {
    let snapshot = queue::snapshot(guild_id).await;
    let Some(current) = snapshot.current else {
        return Err("Nothing is playing.".to_owned());
    };
    let mut text = format!("Now playing · {}", current.title);
    if let Some(artist) = current
        .artist
        .as_deref()
        .filter(|artist| !artist.trim().is_empty())
    {
        text.push_str(&format!(" — {artist}"));
    }
    Ok(text)
}

async fn short_queue(guild_id: GuildId) -> String {
    let snapshot = queue::snapshot(guild_id).await;
    match snapshot.queue_len {
        0 => "The queue is empty.".to_owned(),
        1 => "1 track queued.".to_owned(),
        count => format!("{count} tracks queued"),
    }
}

/// `/jumpsongs` and the `jumpsongs` word: turn skipping on or off for panel
/// jumps, or set it explicitly when the slash command carries a value.
async fn change_jump_mode(guild_id: GuildId, enabled: Option<bool>) -> Result<String, String> {
    let enabled = match enabled {
        Some(enabled) => enabled,
        None => !settings::jump_skips(guild_id).await,
    };
    settings::set_jump_skips(guild_id, enabled)
        .await
        .map_err(|err| crate::actions::failure("save that setting", err))?;
    Ok(if enabled {
        "Jumps skip the tracks in between.".to_owned()
    } else {
        "Jumps keep the tracks in between.".to_owned()
    })
}

/// `/autoplay`: the panel's Autoplay button, for servers that cannot see one.
///
/// `count` and `window` tune the radio: how many related tracks a refill
/// queues, and how far back it refuses to repeat itself. With neither of them
/// and no `enabled`, the bare command still flips autoplay.
async fn change_autoplay(
    guild_id: GuildId,
    enabled: Option<bool>,
    count: Option<i64>,
    window: Option<i64>,
) -> Result<String, String> {
    let count = count.map(|count| count.max(1) as usize);
    let window = window.map(|window| window.max(0) as usize);
    let enabled = match enabled {
        Some(enabled) => Some(enabled),
        // Anything else on the command means "adjust, do not flip".
        None if count.is_none() && window.is_none() => Some(!settings::autoplay(guild_id).await),
        None => None,
    };
    if let Some(enabled) = enabled {
        settings::set_autoplay(guild_id, enabled)
            .await
            .map_err(|err| crate::actions::failure("save autoplay", err))?;
    }
    if let Some(count) = count {
        settings::set_autoplay_batch(guild_id, count)
            .await
            .map_err(|err| crate::actions::failure("save autoplay", err))?;
    }
    if let Some(window) = window {
        settings::set_autoplay_guard(guild_id, window)
            .await
            .map_err(|err| crate::actions::failure("save autoplay", err))?;
    }

    let state = if settings::autoplay(guild_id).await {
        "on"
    } else {
        "off"
    };
    // A plain flip answers like the panel's button; the numbers are only
    // repeated back when they were what the command changed.
    if count.is_none() && window.is_none() {
        return Ok(format!("Autoplay {state}"));
    }
    let batch = settings::autoplay_batch(guild_id).await;
    let guard = settings::autoplay_guard(guild_id).await;
    let repeats = match guard {
        0 => "repeats allowed".to_owned(),
        tracks => format!("avoiding the last {tracks} tracks"),
    };
    Ok(format!("Autoplay {state} · {batch} per refill, {repeats}"))
}

fn setting_error(err: anyhow::Error) -> String {
    crate::actions::failure("save that setting", err)
}

/// `/djrole`: remember the role and turn enforcement on, or forget both.
async fn set_dj_role_command(
    command: &CommandInteraction,
    guild_id: GuildId,
    role: Option<RoleId>,
) -> Result<String, String> {
    if !may_manage_guild(command) {
        return Err("You need the Manage Server permission.".to_owned());
    }
    match role {
        Some(role) => {
            settings::set_dj_role(guild_id, Some(role))
                .await
                .map_err(setting_error)?;
            settings::set_dj_mode(guild_id, true)
                .await
                .map_err(setting_error)?;
            Ok(format!("DJ role set to <@&{}>; DJ mode on.", role.get()))
        }
        None => {
            settings::set_dj_role(guild_id, None)
                .await
                .map_err(setting_error)?;
            settings::set_dj_mode(guild_id, false)
                .await
                .map_err(setting_error)?;
            Ok("DJ role cleared; DJ mode off · everyone can control playback.".to_owned())
        }
    }
}

/// `/djmode`: turn the restriction on or off without forgetting the role.
async fn djmode_command(
    command: &CommandInteraction,
    guild_id: GuildId,
    enabled: Option<bool>,
) -> Result<String, String> {
    if !may_manage_guild(command) {
        return Err("You need the Manage Server permission.".to_owned());
    }
    let enabled = match enabled {
        Some(enabled) => enabled,
        None => !settings::dj_mode(guild_id).await,
    };
    if !enabled {
        settings::set_dj_mode(guild_id, false)
            .await
            .map_err(setting_error)?;
        return Ok("DJ mode off · everyone can control playback.".to_owned());
    }

    let Some(role) = settings::dj_role(guild_id).await else {
        return Err("Set a DJ role first with /djrole role:@Role.".to_owned());
    };
    settings::set_dj_mode(guild_id, true)
        .await
        .map_err(setting_error)?;
    Ok(format!(
        "DJ mode on · only <@&{}> can control playback.",
        role.get()
    ))
}

/// `/stay`: keep the bot in its voice channel, or let it leave again.
async fn stay_command(
    ctx: &Context,
    command: &CommandInteraction,
    songbird: &Arc<Songbird>,
    guild_id: GuildId,
    user_id: UserId,
) -> Result<String, String> {
    let current = settings::stay_channel(guild_id).await;
    let enabled = boolean_named(command, "enabled").unwrap_or(current.is_none());
    if !enabled {
        settings::set_stay_channel(guild_id, None)
            .await
            .map_err(|err| crate::actions::failure("save that setting", err))?;
        return Ok("Stay off; leaving again when the channel empties.".to_owned());
    }

    let channel = match bot_channel(ctx, guild_id) {
        Some(channel) => channel,
        None => actions::join_voice(ctx, songbird, guild_id, user_id).await?,
    };
    settings::set_stay_channel(guild_id, Some(channel))
        .await
        .map_err(|err| crate::actions::failure("save that setting", err))?;
    Ok(format!("Staying in <#{}>", channel.get()))
}

fn bot_channel(ctx: &Context, guild_id: GuildId) -> Option<ChannelId> {
    let bot_id = ctx.cache.current_user().id;
    let guild = ctx.cache.guild(guild_id)?;
    guild
        .voice_states
        .get(&bot_id)
        .and_then(|state| state.channel_id)
}

/// `/playlist …`: saved playlists, kept per guild in `playlists.json`.
async fn playlist_command(
    ctx: &Context,
    command: &CommandInteraction,
    guild_id: GuildId,
    songbird: &Arc<Songbird>,
) -> Result<String, String> {
    let Some((action, options)) = subcommand(command) else {
        return Err("Usage: /playlist <save|add|play|show|list|delete|limit>".to_owned());
    };
    match action {
        "save" => save_playlist(guild_id, &options).await,
        "add" => add_to_playlist(guild_id, &options).await,
        "play" => play_playlist(ctx, songbird, command, guild_id, &options).await,
        "show" => show_playlist(guild_id, &options).await,
        "list" => list_playlists(guild_id).await,
        "delete" => delete_playlist(guild_id, &options).await,
        "limit" => playlist_limit_command(command, guild_id, &options).await,
        other => Err(format!("Unknown playlist action `{other}`.")),
    }
}

async fn playlist_limit_command(
    command: &CommandInteraction,
    guild_id: GuildId,
    options: &[ResolvedOption<'_>],
) -> Result<String, String> {
    let Some(count) = option_integer(options, "count") else {
        let current = settings::playlist_limit(guild_id).await;
        return Ok(format!(
            "Playlist limit is {current} tracks (Spotify links load up to {}).",
            spotify::MAX_EMBED_TRACKS
        ));
    };
    if !permissions::is_dj_member(
        command.member.as_deref(),
        settings::dj_enforced(guild_id).await,
    ) {
        return Err("Only the DJ can do that.".to_owned());
    }
    let limit = (count.max(1) as usize).min(settings::PLAYLIST_LIMIT_MAX);
    settings::set_playlist_limit(guild_id, limit)
        .await
        .map_err(setting_error)?;
    Ok(format!(
        "Playlist limit set to {} (Spotify links load up to {}).",
        tracks_phrase(limit),
        spotify::MAX_EMBED_TRACKS
    ))
}

fn playlist_name(options: &[ResolvedOption<'_>]) -> Result<String, String> {
    option_string(options, "name")
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "Name the playlist with `name:`.".to_owned())
}

async fn save_playlist(
    guild_id: GuildId,
    options: &[ResolvedOption<'_>],
) -> Result<String, String> {
    let name = playlist_name(options)?;
    let queue = queue::all(guild_id).await;
    if queue.is_empty() {
        return Err("Nothing is queued to save.".to_owned());
    }

    let mut tracks = Vec::new();
    let mut skipped = 0usize;
    for track in &queue {
        match saved_track_from_source(
            &track.source,
            &track.title,
            track.artist.as_deref(),
            track.duration,
        ) {
            Some(track) => tracks.push(track),
            None => skipped += 1,
        }
    }
    if tracks.is_empty() {
        return Err("Only YouTube tracks can be saved.".to_owned());
    }

    let outcome = playlists::save(guild_id, &name, tracks).await?;
    let mut message = format!(
        "{} playlist · {} · {}",
        if outcome.created { "Saved" } else { "Updated" },
        outcome.name,
        tracks_phrase(outcome.tracks)
    );
    if outcome.dropped > 0 {
        message.push_str(&format!(" · {} left out", tracks_phrase(outcome.dropped)));
    }
    if skipped > 0 {
        message.push_str(&format!(" · {} skipped", tracks_phrase(skipped)));
    }
    Ok(message)
}

async fn add_to_playlist(
    guild_id: GuildId,
    options: &[ResolvedOption<'_>],
) -> Result<String, String> {
    let name = playlist_name(options)?;
    let raw = option_string(options, "track").map(|track| track.trim().to_owned());
    let mut extra_note: Option<String> = None;
    let tracks = match raw.filter(|track| !track.is_empty()) {
        Some(raw) => {
            let limit = settings::playlist_limit(guild_id)
                .await
                .min(playlists::MAX_SAVED_TRACKS);
            let request = actions::resolve_request_with_limit(&raw, limit).await?;
            extra_note = request.note;
            let saved: Vec<SavedTrack> = request
                .tracks
                .iter()
                .filter_map(saved_track_from_resolved)
                .collect();
            if saved.is_empty() {
                return Err("Only YouTube tracks can be saved.".to_owned());
            }
            saved
        }
        None => {
            let snapshot = queue::snapshot(guild_id).await;
            let Some(current) = snapshot.current else {
                return Err("Nothing is playing to save.".to_owned());
            };
            let Some(video_id) = current.video_id else {
                return Err(
                    "The current track can't be saved; it is not a YouTube video.".to_owned(),
                );
            };
            vec![SavedTrack {
                video_id,
                title: current.title,
                artist: current.artist,
                duration: current.duration.map(|duration| duration.as_secs()),
            }]
        }
    };

    let outcome = playlists::add(guild_id, &name, tracks).await?;
    let mut message = format!(
        "Added {} · {} · {}",
        tracks_phrase(outcome.added),
        outcome.name,
        tracks_phrase(outcome.total)
    );
    if outcome.dropped > 0 {
        message.push_str(&format!(" · {} left out", tracks_phrase(outcome.dropped)));
    }
    if let Some(note) = extra_note {
        message.push_str(&format!(" ({note})"));
    }
    Ok(message)
}

async fn play_playlist(
    ctx: &Context,
    songbird: &Arc<Songbird>,
    command: &CommandInteraction,
    guild_id: GuildId,
    options: &[ResolvedOption<'_>],
) -> Result<String, String> {
    let name = playlist_name(options)?;
    let playlist = playlists::get(guild_id, &name)
        .await
        .ok_or_else(|| format!("There is no playlist called “{name}”."))?;
    actions::play_saved(
        ctx,
        songbird,
        guild_id,
        requested_by(command),
        &playlist.name,
        &playlist.tracks,
    )
    .await
}

async fn show_playlist(
    guild_id: GuildId,
    options: &[ResolvedOption<'_>],
) -> Result<String, String> {
    let name = playlist_name(options)?;
    let playlist = playlists::get(guild_id, &name)
        .await
        .ok_or_else(|| format!("There is no playlist called “{name}”."))?;
    let mut message = format!(
        "**{}** · {}",
        playlist.name,
        tracks_phrase(playlist.tracks.len())
    );
    for (index, track) in playlist.tracks.iter().take(15).enumerate() {
        message.push_str(&format!("\n{}. {}", index + 1, clip(&track.title, 60)));
        if let Some(artist) = track
            .artist
            .as_deref()
            .filter(|artist| !artist.trim().is_empty())
        {
            message.push_str(&format!(" — {}", clip(artist, 30)));
        }
    }
    if playlist.tracks.len() > 15 {
        message.push_str(&format!("\n…and {} more", playlist.tracks.len() - 15));
    }
    Ok(message)
}

async fn list_playlists(guild_id: GuildId) -> Result<String, String> {
    let summaries = playlists::list(guild_id).await;
    if summaries.is_empty() {
        return Ok(
            "No saved playlists yet. Queue something, then `/playlist save name:<name>`."
                .to_owned(),
        );
    }
    let mut message = format!("Saved playlists · {}", summaries.len());
    for summary in summaries.iter().take(25) {
        message.push_str(&format!(
            "\n**{}** · {}",
            summary.name,
            tracks_phrase(summary.tracks)
        ));
    }
    if summaries.len() > 25 {
        message.push_str(&format!("\n…and {} more", summaries.len() - 25));
    }
    Ok(message)
}

async fn delete_playlist(
    guild_id: GuildId,
    options: &[ResolvedOption<'_>],
) -> Result<String, String> {
    let name = playlist_name(options)?;
    if playlists::delete(guild_id, &name).await? {
        Ok(format!("Deleted · {name}"))
    } else {
        Err(format!("There is no playlist called “{name}”."))
    }
}

pub(crate) fn tracks_phrase(count: usize) -> String {
    if count == 1 {
        "1 track".to_owned()
    } else {
        format!("{count} tracks")
    }
}

fn saved_track_from_source(
    source: &queue::Source,
    title: &str,
    artist: Option<&str>,
    duration: Option<Duration>,
) -> Option<SavedTrack> {
    Some(SavedTrack {
        video_id: source.video_id()?.to_owned(),
        title: title.to_owned(),
        artist: artist.map(str::to_owned),
        duration: duration.map(|duration| duration.as_secs()),
    })
}

fn saved_track_from_resolved(track: &actions::ResolvedSource) -> Option<SavedTrack> {
    saved_track_from_source(
        &track.source,
        &track.title,
        track.artist.as_deref(),
        track.duration,
    )
}

/// `/search` replies with one quiet line and a picker; choosing a track queues it.
/// `!song name` in the managed channel: post a picker instead of guessing.
async fn open_search_from_text(
    ctx: &Context,
    guild_id: GuildId,
    channel_id: ChannelId,
    by: &RequestedBy,
    query: &str,
) {
    let query = query.trim();
    if query.is_empty() {
        feedback(ctx, guild_id, channel_id, "Type `!song name` to search.").await;
        return;
    }

    let hits = match search::search_songs(query, 10).await {
        Ok(hits) => hits,
        Err(err) => {
            feedback(ctx, guild_id, channel_id, actions::search_down(err)).await;
            return;
        }
    };
    if hits.is_empty() {
        feedback(
            ctx,
            guild_id,
            channel_id,
            format!("No results for “{query}”."),
        )
        .await;
        return;
    }

    // A second search replaces this person's earlier picker, not anyone else's.
    let previous = PICKERS
        .iter()
        .find(|entry| entry.channel == channel_id && entry.owner == by.id)
        .map(|entry| *entry.key());
    if let Some(previous) = previous {
        forget_picker(previous);
        let _ = channel_id.delete_message(&ctx.http, previous).await;
    }

    let builder = CreateMessage::new()
        .content(
            MessageBuilder::new()
                .push("Search by ")
                .push_bold_safe(by.name.as_str())
                .push(" · ")
                .push_safe(query)
                .build(),
        )
        .components(search_components(&hits))
        .allowed_mentions(CreateAllowedMentions::new());
    match channel_id.send_message(&ctx.http, builder).await {
        Ok(message) => {
            SEARCHES.retain(|_, session| session.at.elapsed() < SEARCH_TTL);
            SEARCHES.insert(
                message.id,
                SearchSession {
                    hits,
                    guild_id,
                    at: Instant::now(),
                },
            );
            PICKERS.insert(
                message.id,
                Picker {
                    channel: channel_id,
                    owner: by.id,
                    owner_name: by.name.clone(),
                },
            );

            let http = ctx.http.clone();
            let id = message.id;
            tokio::spawn(async move {
                tokio::time::sleep(PICKER_TTL).await;
                let _ = channel_id.delete_message(&http, id).await;
                // The picker is gone, so its session and selection must go too.
                forget_picker(id);
            });
        }
        Err(err) => error!("could not post the search picker: {err}"),
    }
}

async fn search_command(ctx: &Context, command: &CommandInteraction, guild_id: GuildId) {
    let query = string_named(command, "query").unwrap_or_default();
    let query = query.trim().to_owned();
    if query.is_empty() {
        respond(ctx, command, "Usage: /search <words>").await;
        return;
    }
    if query.chars().count() > MAX_QUERY_LEN {
        respond(ctx, command, "That search is too long.").await;
        return;
    }

    let hits = match search::search_songs(&query, 10).await {
        Ok(hits) => hits,
        Err(err) => {
            warn!(%query, error = %err, "search failed");
            respond(ctx, command, actions::search_down(err)).await;
            return;
        }
    };
    if hits.is_empty() {
        respond(ctx, command, format!("No results for “{query}”.")).await;
        return;
    }

    let builder = EditInteractionResponse::new()
        .content(format!("**Search** · {query}"))
        .components(search_components(&hits));
    match command.edit_response(&ctx.http, builder).await {
        Ok(message) => {
            SEARCHES.retain(|_, session| session.at.elapsed() < SEARCH_TTL);
            SEARCHES.insert(
                message.id,
                SearchSession {
                    hits,
                    guild_id,
                    at: Instant::now(),
                },
            );
        }
        Err(err) => error!("could not show the search results: {err}"),
    }
}

fn search_components(hits: &[search::SongHit]) -> Vec<CreateActionRow> {
    let options = hits
        .iter()
        .take(25)
        .map(|hit| {
            let mut option =
                CreateSelectMenuOption::new(clip(&hit.title, 100), hit.video_id.clone());
            let mut description = String::new();
            if !hit.artist.trim().is_empty() {
                description.push_str(hit.artist.trim());
            }
            if !hit.duration.trim().is_empty() {
                if !description.is_empty() {
                    description.push_str(" · ");
                }
                description.push_str(hit.duration.trim());
            }
            if !description.is_empty() {
                option = option.description(clip(&description, 100));
            }
            option
        })
        .collect();
    vec![
        CreateActionRow::SelectMenu(
            CreateSelectMenu::new("search:pick", CreateSelectMenuKind::String { options })
                .placeholder("Choose a track to queue"),
        ),
        CreateActionRow::Buttons(vec![
            CreateButton::new("search:cancel")
                .label("Cancel")
                .style(ButtonStyle::Secondary),
        ]),
    ]
}

fn clip(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Edit or delete a picker. A picker opened with `!` is an ordinary channel
/// message, and Discord's interaction-response endpoints only address ephemeral
/// replies, so real messages go through the channel API.
async fn edit_picker(
    ctx: &Context,
    component: &ComponentInteraction,
    ephemeral: bool,
    channel_id: ChannelId,
    message_id: MessageId,
    content: impl Into<String>,
) {
    let content = content.into();
    if ephemeral {
        let builder = EditInteractionResponse::new().content(content);
        if let Err(err) = component.edit_response(&ctx.http, builder).await {
            warn!(error = %err, "could not edit the ephemeral picker");
        }
    } else {
        let builder = EditMessage::new()
            .content(content)
            .allowed_mentions(CreateAllowedMentions::new());
        if let Err(err) = channel_id
            .edit_message(&ctx.http, message_id, builder)
            .await
        {
            warn!(error = %err, "could not edit the picker message");
        }
    }
}

async fn delete_picker(
    ctx: &Context,
    component: &ComponentInteraction,
    ephemeral: bool,
    channel_id: ChannelId,
    message_id: MessageId,
) {
    let result = if ephemeral {
        component.delete_response(&ctx.http).await
    } else {
        channel_id.delete_message(&ctx.http, message_id).await
    };
    if let Err(err) = result {
        warn!(error = %err, "could not remove the picker");
    }
}

fn forget_picker(message_id: MessageId) {
    SEARCHES.remove(&message_id);
    PICKERS.remove(&message_id);
}

/// A choice or a cancel from a `/search` or `!query` picker.
async fn handle_search_component(ctx: &Context, component: &ComponentInteraction) {
    let ephemeral = component
        .message
        .flags
        .is_some_and(|flags| flags.contains(MessageFlags::EPHEMERAL));
    let channel_id = component.channel_id;
    let message_id = component.message.id;

    if let Err(err) = component.defer(&ctx.http).await {
        warn!(error = %err, "could not acknowledge a search interaction");
        return;
    }

    // A shared picker belongs to whoever searched; the rest can look.
    let clicker = component
        .member
        .as_ref()
        .map_or(component.user.id, |member| member.user.id);
    let refusal = PICKERS
        .get(&message_id)
        .and_then(|picker| not_your_picker(picker.owner, &picker.owner_name, clicker));
    if let Some(text) = refusal {
        let _ = component
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .content(text)
                    .ephemeral(true),
            )
            .await;
        return;
    }

    // The guild comes from the interaction; the in-memory session is only a
    // cache of the search metadata. A restart loses it, but the selected option
    // carries the video id, so the picker can still queue the choice.
    let session = SEARCHES
        .get(&message_id)
        .map(|session| (session.guild_id, session.hits.clone()));
    let guild_id = component
        .guild_id
        .or_else(|| session.as_ref().map(|(guild, _)| *guild));
    let Some(guild_id) = guild_id else {
        edit_picker(
            ctx,
            component,
            ephemeral,
            channel_id,
            message_id,
            "That search has expired — run /search again.",
        )
        .await;
        return;
    };
    let hits = session.map(|(_, hits)| hits).unwrap_or_default();

    if component.data.custom_id == "search:cancel" {
        forget_picker(message_id);
        delete_picker(ctx, component, ephemeral, channel_id, message_id).await;
        return;
    }
    if component.data.custom_id != "search:pick" {
        return;
    }

    let video_id = match &component.data.kind {
        ComponentInteractionDataKind::StringSelect { values } => values.first().cloned(),
        _ => None,
    };
    let Some(video_id) = video_id else {
        return;
    };

    let by = RequestedBy {
        id: component
            .member
            .as_ref()
            .map_or(component.user.id, |member| member.user.id),
        name: component.member.as_ref().map_or_else(
            || component.user.name.clone(),
            |member| member.display_name().to_owned(),
        ),
    };
    let who = by.name.clone();
    let hit = hits.into_iter().find(|hit| hit.video_id == video_id);

    let Some(songbird) = songbird::get(ctx).await else {
        edit_picker(
            ctx,
            component,
            ephemeral,
            channel_id,
            message_id,
            "Still starting up. Try again in a moment.",
        )
        .await;
        return;
    };

    let result = match hit {
        Some(hit) => actions::request_hit(ctx, &songbird, guild_id, by, hit).await,
        // Missing metadata: resolve the chosen id directly.
        None => {
            actions::request(
                ctx,
                &songbird,
                guild_id,
                by,
                &format!("https://www.youtube.com/watch?v={video_id}"),
            )
            .await
        }
    };

    match result {
        // A /search in a server without a panel channel: the pick is posted
        // for everyone and the private picker closes straight away.
        Ok(text)
            if ephemeral
                && !panel::has_panel(guild_id)
                && announce(ctx, guild_id, channel_id, &who, &text).await =>
        {
            forget_picker(message_id);
            let _ = component.delete_response(&ctx.http).await;
            if in_voice(ctx, guild_id).await {
                panel::anchor_floating(guild_id, channel_id).await;
            }
            panel::refresh_now(guild_id).await;
        }
        Ok(text) => {
            // Confirm in place, then close the sheet: nothing about the search
            // outlives the choice.
            edit_picker(ctx, component, ephemeral, channel_id, message_id, text).await;
            forget_picker(message_id);
            panel::refresh_now(guild_id).await;

            let component = component.clone();
            let http = ctx.http.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(4)).await;
                if ephemeral {
                    let _ = component.delete_response(&http).await;
                } else {
                    let _ = channel_id.delete_message(&http, message_id).await;
                }
            });
        }
        // Keep the picker so the user can retry once they have joined voice.
        Err(text) => {
            warn!(%guild_id, error = %text, "could not queue a search result");
            edit_picker(ctx, component, ephemeral, channel_id, message_id, text).await;
        }
    }
}

/// What someone other than the searcher is told when they pick from a shared
/// picker, or nothing when it is theirs.
fn not_your_picker(owner: UserId, owner_name: &str, clicker: UserId) -> Option<String> {
    (owner != clicker)
        .then(|| format!("This search is {owner_name}'s. Type `!song name` for your own."))
}

/// Setup, teardown and `requestchannel` are for server managers; Discord grants
/// Administrator everything, so it must count too.
fn may_manage_guild(command: &CommandInteraction) -> bool {
    command.member.as_ref().is_some_and(|member| {
        member.permissions.is_some_and(|permissions| {
            permissions.contains(Permissions::MANAGE_GUILD)
                || permissions.contains(Permissions::ADMINISTRATOR)
        })
    })
}

async fn setup_command(
    ctx: &Context,
    command: &CommandInteraction,
    guild_id: GuildId,
) -> Result<String, String> {
    if !may_manage_guild(command) {
        return Err("You need the Manage Server permission.".to_owned());
    }
    if !text_requests_enabled() {
        return Err(
            "Text requests are disabled (ENABLE_TEXT_REQUESTS), so the panel couldn't accept messages."
                .to_owned(),
        );
    }

    let channel = channel_named(command, "channel");
    let name = string_named(command, "name").unwrap_or_default();
    let name = (!name.trim().is_empty()).then(|| name.trim().to_owned());

    panel::setup(ctx, guild_id, channel.map(|channel| channel.id), name).await
}

async fn teardown_command(
    ctx: &Context,
    command: &CommandInteraction,
    guild_id: GuildId,
) -> Result<String, String> {
    if !may_manage_guild(command) {
        return Err("You need the Manage Server permission.".to_owned());
    }
    let delete_channel = command
        .data
        .options()
        .into_iter()
        .find(|option| option.name == "delete_channel")
        .is_some_and(|option| matches!(option.value, ResolvedValue::Boolean(true)));
    panel::teardown(ctx, guild_id, delete_channel).await
}

async fn set_request_channel(
    command: &CommandInteraction,
    guild_id: GuildId,
) -> Result<String, String> {
    if !may_manage_guild(command) {
        return Err("You need the Manage Server permission.".to_owned());
    }
    if panel::has_panel(guild_id) {
        return Err("This server uses the pinned panel; run /teardown first.".to_owned());
    }

    let channel = channel_named(command, "channel").map(|channel| channel.id);

    settings::set_request_channel(guild_id, channel)
        .await
        .map_err(|err| crate::actions::failure("save the setting", err))?;

    Ok(match channel {
        Some(channel_id) => format!("Plain messages in <#{channel_id}> are now queued as songs."),
        None => "Request channel cleared.".to_owned(),
    })
}

fn requested_by(command: &CommandInteraction) -> RequestedBy {
    RequestedBy {
        id: command
            .member
            .as_ref()
            .map_or(command.user.id, |member| member.user.id),
        name: command.member.as_ref().map_or_else(
            || command.user.name.clone(),
            |member| member.display_name().to_owned(),
        ),
    }
}

/// Send docs/COMMANDS.md to whoever asked, as direct messages.
async fn commands_command(ctx: &Context, command: &CommandInteraction) {
    let sent = async {
        let channel = command.user.create_dm_channel(&ctx.http).await?;
        for page in help::pages() {
            channel
                .send_message(&ctx.http, CreateMessage::new().content(page))
                .await?;
        }
        Ok::<_, serenity::Error>(())
    }
    .await;
    let answer = match sent {
        Ok(()) => "Sent you the commands in a direct message".to_owned(),
        Err(err) => {
            warn!(user = %command.user.id, error = %err, "could not send the command list");
            "I couldn't send you a direct message. Allow direct messages from this server \
             (click the server name, then Privacy Settings) and try again."
                .to_owned()
        }
    };
    respond(ctx, command, answer).await;
}

async fn respond(ctx: &Context, command: &CommandInteraction, message: impl Into<String>) {
    let builder = EditInteractionResponse::new().content(message.into());
    if let Err(err) = command.edit_response(&ctx.http, builder).await {
        error!("could not answer an interaction: {err}");
        return;
    }

    // Ephemeral replies are only dismissed by hand, so clear simple answers
    // after they have been read. The search picker manages its own lifetime.
    let command = command.clone();
    let http = ctx.http.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(15)).await;
        let _ = command.delete_response(&http).await;
    });
}

async fn notify(ctx: &Context, channel_id: ChannelId, text: String, delete_after: u64) {
    let builder = CreateMessage::new()
        .content(text)
        .allowed_mentions(CreateAllowedMentions::new());
    match channel_id.send_message(&ctx.http, builder).await {
        Ok(message) => {
            if delete_after > 0 {
                let http = ctx.http.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(delete_after)).await;
                    let _ = message.delete(&http).await;
                });
            }
        }
        Err(err) => error!("could not post a channel message: {err}"),
    }
}

/// Discord only sends the options the user filled in, so options are looked up
/// by name rather than by position.
fn string_named(command: &CommandInteraction, name: &str) -> Option<String> {
    option_string(&command.data.options(), name)
}

fn integer_named(command: &CommandInteraction, name: &str) -> Option<i64> {
    option_integer(&command.data.options(), name)
}

fn boolean_named(command: &CommandInteraction, name: &str) -> Option<bool> {
    option_boolean(&command.data.options(), name)
}

fn role_named(command: &CommandInteraction, name: &str) -> Option<RoleId> {
    option_role(&command.data.options(), name)
}

fn channel_named(command: &CommandInteraction, name: &str) -> Option<PartialChannel> {
    option_channel(&command.data.options(), name)
}

/// The same lookups, for the options nested inside a subcommand.
fn option_string(options: &[ResolvedOption<'_>], name: &str) -> Option<String> {
    options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            ResolvedValue::String(value) => Some((*value).to_owned()),
            _ => None,
        })
}

fn option_integer(options: &[ResolvedOption<'_>], name: &str) -> Option<i64> {
    options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            ResolvedValue::Integer(value) => Some(*value),
            _ => None,
        })
}

fn option_boolean(options: &[ResolvedOption<'_>], name: &str) -> Option<bool> {
    options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            ResolvedValue::Boolean(value) => Some(*value),
            _ => None,
        })
}

fn option_role(options: &[ResolvedOption<'_>], name: &str) -> Option<RoleId> {
    options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            ResolvedValue::Role(role) => Some(role.id),
            _ => None,
        })
}

fn option_channel(options: &[ResolvedOption<'_>], name: &str) -> Option<PartialChannel> {
    options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match &option.value {
            ResolvedValue::Channel(channel) => Some((*channel).clone()),
            _ => None,
        })
}

/// The invoked subcommand and its options, for `/playlist <action> …`.
fn subcommand<'a>(command: &'a CommandInteraction) -> Option<(&'a str, Vec<ResolvedOption<'a>>)> {
    command
        .data
        .options()
        .into_iter()
        .find_map(|option| match option.value {
            ResolvedValue::SubCommand(options) => Some((option.name, options)),
            _ => None,
        })
}

fn playlist_name_option() -> CreateCommandOption {
    CreateCommandOption::new(CommandOptionType::String, "name", "Playlist name")
        .required(true)
        .max_length(playlists::MAX_NAME_LEN as u16)
}

fn commands() -> Vec<CreateCommand> {
    vec![
        CreateCommand::new("setup")
            .description("Create the music channel and its pinned control panel")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .dm_permission(false)
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Channel,
                    "channel",
                    "Use an existing text channel instead of creating one",
                )
                .channel_types(vec![ChannelType::Text]),
            )
            .add_option(CreateCommandOption::new(
                CommandOptionType::String,
                "name",
                "Name for the channel /setup creates (default: music)",
            )),
        CreateCommand::new("teardown")
            .description("Remove the music panel and stop managing the channel")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .dm_permission(false)
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "delete_channel",
                "Also delete the channel /setup created",
            )),
        CreateCommand::new("commands")
            .description("Send you the list of commands in a direct message"),
        CreateCommand::new("join").description("Join your current voice channel"),
        CreateCommand::new("leave").description("Disconnect and clear the queue"),
        CreateCommand::new("stay")
            .description("Keep the bot in voice after everyone leaves")
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "enabled",
                "Omit to flip the current setting",
            )),
        CreateCommand::new("djrole")
            .description("Restrict playback controls to a role")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .dm_permission(false)
            .add_option(CreateCommandOption::new(
                CommandOptionType::Role,
                "role",
                "Role allowed to control playback (omit to clear)",
            )),
        CreateCommand::new("djmode")
            .description("Turn the DJ role restriction on or off")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .dm_permission(false)
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "enabled",
                "Omit to flip the current setting",
            )),
        CreateCommand::new("play")
            .description("Play a song, playlist, album, or URL")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "source",
                    "Song name, YouTube/Music URL or playlist, or a direct audio URL",
                )
                .required(true),
            ),
        CreateCommand::new("next")
            .description("Queue something ahead of everything else")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "source",
                    "Song name, YouTube/Music URL or playlist, or a direct audio URL",
                )
                .required(true),
            ),
        CreateCommand::new("search")
            .description("Search YouTube Music and pick a result to queue")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "query", "What to search for")
                    .required(true),
            ),
        CreateCommand::new("playlist")
            .description("Save the queue as a playlist and play it back")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "save",
                    "Save the queue as a playlist",
                )
                .add_sub_option(playlist_name_option()),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "add",
                    "Add a track to a playlist",
                )
                .add_sub_option(playlist_name_option())
                .add_sub_option(CreateCommandOption::new(
                    CommandOptionType::String,
                    "track",
                    "Song, URL or playlist (omit to save what is playing)",
                )),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "play",
                    "Queue a saved playlist",
                )
                .add_sub_option(playlist_name_option()),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "show",
                    "Show a playlist's tracks",
                )
                .add_sub_option(playlist_name_option()),
            )
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "list",
                "List saved playlists",
            ))
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "delete",
                    "Delete a saved playlist",
                )
                .add_sub_option(playlist_name_option()),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    "limit",
                    "Show or set how many tracks a playlist link queues (default 500)",
                )
                .add_sub_option(
                    CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "count",
                        "Maximum tracks per playlist link (1-2000; omit to view)",
                    )
                    .min_int_value(1)
                    .max_int_value(settings::PLAYLIST_LIMIT_MAX as u64),
                ),
            ),
        CreateCommand::new("pause").description("Pause the current track"),
        CreateCommand::new("resume").description("Resume the current track"),
        CreateCommand::new("skip").description("Skip to the next track"),
        CreateCommand::new("stop").description("Stop playback and clear the queue"),
        CreateCommand::new("queue").description("Show what is playing and what is queued"),
        CreateCommand::new("nowplaying").description("Show the current track and position"),
        CreateCommand::new("volume")
            .description("Set the volume (0-200%)")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "percent",
                    "Volume percentage",
                )
                .required(true)
                .min_int_value(0)
                .max_int_value(200),
            ),
        CreateCommand::new("loop").description("Toggle looping the current track"),
        CreateCommand::new("shuffle").description("Shuffle the queue"),
        CreateCommand::new("jumpsongs")
            .description("Skip the tracks in between when jumping from the panel")
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "enabled",
                "Omit to flip the current setting",
            )),
        CreateCommand::new("fade")
            .description("Fade each track in at its start and out before its end")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "seconds",
                    "How long each fade lasts (0 turns fades off, at most 10)",
                )
                .required(true)
                .min_int_value(0)
                .max_int_value(settings::FADE_MAX),
            ),
        CreateCommand::new("autoplay")
            .description("Carry on with related tracks when the queue runs out")
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "enabled",
                "Omit to flip the current setting",
            ))
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "count",
                    "How many related tracks each refill queues (1-50)",
                )
                .min_int_value(1)
                .max_int_value(settings::AUTOPLAY_BATCH_MAX as u64),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "window",
                    "How many recently played tracks to avoid repeating (0-100)",
                )
                .min_int_value(0)
                .max_int_value(settings::AUTOPLAY_GUARD_MAX as u64),
            ),
        CreateCommand::new("back").description("Play the previous track"),
        CreateCommand::new("clear").description("Clear the queue without stopping playback"),
        CreateCommand::new("remove")
            .description("Remove one track, or a range of tracks, from the queue")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "position",
                    "Queue position, as shown by /queue (1 = next)",
                )
                .required(true)
                .min_int_value(1),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "to",
                    "Last position to remove, for a range (e.g. 1 to 5)",
                )
                .min_int_value(1),
            ),
        CreateCommand::new("move")
            .description("Move a queued track to another position")
            .add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "from", "Position to move")
                    .required(true)
                    .min_int_value(1),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "to",
                    "Position to move it to",
                )
                .required(true)
                .min_int_value(1),
            ),
        CreateCommand::new("skipto")
            .description("Play a queued track now, keeping the ones it skips over")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "position",
                    "Queue position, as shown by /queue (1 = next)",
                )
                .required(true)
                .min_int_value(1),
            ),
        CreateCommand::new("seek")
            .description("Jump to a position in the current track")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "position",
                    "mm:ss, seconds, or +15 / -15",
                )
                .required(true),
            ),
        CreateCommand::new("requestchannel")
            .description("(Legacy) Queue plain messages in a channel, without a panel")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .dm_permission(false)
            .add_option(CreateCommandOption::new(
                CommandOptionType::Channel,
                "channel",
                "Channel to use (omit to clear the setting)",
            )),
    ]
}

/// Parse a `.env` file into `(key, value)` pairs without pulling in a crate.
/// Skips blank lines and `#` comments, strips an optional `export ` prefix and
/// matching single or double quotes around values.
fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = value.trim();
        let unquoted = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        pairs.push((key.to_owned(), unquoted.to_owned()));
    }
    pairs
}

/// Load variables from `path` (if present) before any threads are started,
/// without overwriting variables already set in the process environment.
fn load_dotenv(path: &Path) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    for (key, value) in parse_dotenv(&contents) {
        if env::var_os(&key).is_none() {
            // SAFETY: called once at the top of `main` before the Tokio runtime
            // spawns any worker threads.
            unsafe { env::set_var(&key, &value) };
        }
    }
}

fn read_token(raw: Option<String>) -> anyhow::Result<String> {
    let token = raw.map(|value| value.trim().to_owned()).unwrap_or_default();
    if token.is_empty() {
        anyhow::bail!("TAYAMA_TOKEN is required (set it in .env or the environment)");
    }
    Ok(token)
}

fn main() -> anyhow::Result<()> {
    load_dotenv(Path::new(".env"));
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        // Colour only in a terminal: the journal and `docker compose logs`
        // keep the escape codes as text.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    let token = read_token(env::var("TAYAMA_TOKEN").ok())?;

    stats::spawn_stats();
    // The queue is in memory, so anything left in the attachment folder is an
    // orphan from the previous run.
    attachments::clean_on_start();
    resolve::keep_visitors(settings::data_dir().join("visitors.json"));

    if let Ok(seconds) = env::var("TAYAMA_SECONDS").map(|value| value.parse::<u64>()) {
        let seconds = seconds.map_err(|_| anyhow::anyhow!("TAYAMA_SECONDS must be a number"))?;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            info!("TAYAMA_SECONDS elapsed; exiting");
            std::process::exit(0);
        });
    }

    // Message events are always wanted, without their content, so a floating
    // player knows when chat has pushed it up.
    let mut intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::GUILD_MESSAGES;
    if text_requests_enabled() {
        info!("text-channel requests enabled");
        intents |= GatewayIntents::MESSAGE_CONTENT;
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop_requested().await;
        info!("shutting down");
        let _ = shutdown_tx.send(true);
    });

    info!(version = env!("CARGO_PKG_VERSION"), "starting bot");
    let mut attempt = 0usize;
    loop {
        let mut client = Client::builder(&token, intents)
            .event_handler(Handler)
            .register_songbird()
            .await?;

        let songbird = client
            .data
            .read()
            .await
            .get::<songbird::SongbirdKey>()
            .cloned();
        let shards = Arc::clone(&client.shard_manager);
        let mut stop_client = shutdown_rx.clone();
        let killer = tokio::spawn(async move {
            while !*stop_client.borrow() {
                if stop_client.changed().await.is_err() {
                    return;
                }
            }
            // Leave every voice channel first: a bot that just exits stays shown
            // in them, silent, until Discord times its session out.
            if let Some(songbird) = songbird {
                let calls: Vec<GuildId> = songbird
                    .iter()
                    .map(|(guild_id, _)| GuildId::new(guild_id.0.get()))
                    .collect();
                for guild_id in calls {
                    let _ = actions::leave(&songbird, guild_id).await;
                }
                // The leave goes out over the gateway, which closes next.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            shards.shutdown_all().await;
        });

        let result = client.start().await;
        if *shutdown_rx.borrow() {
            let _ = killer.await;
            return Ok(());
        }
        killer.abort();

        match result {
            Ok(()) => return Ok(()),
            Err(serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents)) => {
                return Err(anyhow::anyhow!(
                    "The bot's Message Content intent is off. Turn it on in the developer portal \
                 (Bot, Privileged Gateway Intents), or set ENABLE_TEXT_REQUESTS=false."
                ));
            }
            Err(err) if is_transient_startup_error(&err) => {
                let delay = STARTUP_BACKOFF
                    .get(attempt)
                    .copied()
                    .unwrap_or_else(|| *STARTUP_BACKOFF.last().unwrap_or(&Duration::from_secs(30)));
                attempt = attempt.saturating_add(1);
                warn!(
                    attempt,
                    delay_secs = delay.as_secs(),
                    error = %err,
                    "transient error starting bot; retrying"
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            return Ok(());
                        }
                    }
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
}

const STARTUP_BACKOFF: &[Duration] = &[
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

fn is_transient_startup_error(err: &serenity::Error) -> bool {
    match err {
        serenity::Error::Http(serenity::http::HttpError::Request(_))
        | serenity::Error::Io(_)
        | serenity::Error::Tungstenite(_) => true,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) => {
            let status = response.status_code.as_u16();
            status == 429 || (500..600).contains(&status)
        }
        serenity::Error::Gateway(
            GatewayError::Closed(_)
            | GatewayError::ReconnectFailure
            | GatewayError::HeartbeatFailed
            | GatewayError::ExpectedHello,
        ) => true,
        _ => false,
    }
}

/// Docker and systemd stop the bot with SIGTERM; Ctrl+C works when run by hand.
#[cfg(unix)]
async fn stop_requested() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[cfg(not(unix))]
async fn stop_requested() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use crate::search::SongHit;

    #[test]
    fn text_requests_are_on_unless_turned_off() {
        assert!(super::parse_text_requests(None));
        assert!(super::parse_text_requests(Some("true")));
        assert!(super::parse_text_requests(Some("")));
        assert!(!super::parse_text_requests(Some("false")));
        assert!(!super::parse_text_requests(Some(" FALSE ")));
    }

    fn hit(title: &str, artist: &str, duration: &str) -> SongHit {
        SongHit {
            video_id: format!("id{}", title.len()),
            title: title.to_owned(),
            artist: artist.to_owned(),
            duration: duration.to_owned(),
        }
    }

    #[test]
    fn search_menu_passes_video_ids_as_values() {
        let hits = vec![
            hit("Hana ni Natte", "Ryokuoushoku Shakai", "3:44"),
            hit("Bling-Bang-Bang-Born", "", ""),
        ];
        let rows = super::search_components(&hits);
        let json = serde_json::to_value(&rows).expect("menu serialises");
        assert_eq!(json.as_array().map(Vec::len), Some(2), "picker + cancel");
        let select = &json[0]["components"][0];
        assert_eq!(select["custom_id"], "search:pick");
        let options = select["options"].as_array().expect("options");
        assert_eq!(options.len(), 2);
        assert_eq!(options[0]["value"], "id13");
        assert_eq!(options[0]["description"], "Ryokuoushoku Shakai · 3:44");
        assert!(options[1].get("description").is_none());
        let cancel = &json[1]["components"][0];
        assert_eq!(cancel["custom_id"], "search:cancel");
        assert_eq!(cancel["label"], "Cancel");
    }

    #[test]
    fn long_labels_are_clipped_to_discord_limits() {
        let long = "a".repeat(160);
        assert_eq!(super::clip(&long, 100).chars().count(), 100);
        assert!(super::clip(&long, 100).ends_with('…'));
        assert_eq!(super::clip("short", 100), "short");
    }

    #[test]
    fn positional_words_become_queue_edits() {
        use super::Control;

        assert_eq!(super::control_for("remove 3"), Some(Control::Remove(3, 3)));
        assert_eq!(super::control_for("RM 1"), Some(Control::Remove(1, 1)));
        assert_eq!(
            super::control_for("remove 1-5"),
            Some(Control::Remove(1, 5))
        );
        assert_eq!(super::control_for("rm 5-2"), Some(Control::Remove(2, 5)));
        assert_eq!(super::control_for("remove 0-3"), None);
        assert_eq!(super::control_for("remove 1-"), None);
        assert_eq!(super::control_for("remove 1-x"), None);
        assert_eq!(super::control_for("move 1 3"), Some(Control::Move(1, 3)));
        assert_eq!(super::control_for("mv 2 4"), Some(Control::Move(2, 4)));
        assert_eq!(super::control_for("skipto 4"), Some(Control::SkipTo(4)));
        assert_eq!(super::control_for("sk 2"), Some(Control::SkipTo(2)));
        // Bare `next` still skips; only the slash command does insertion.
        assert_eq!(super::control_for("next"), Some(Control::Skip));
        // Incomplete or zero positions fall through to a song request.
        assert_eq!(super::control_for("remove"), None);
        assert_eq!(super::control_for("remove 0"), None);
        assert_eq!(super::control_for("move 1"), None);
        assert_eq!(super::control_for("move 1 x"), None);
        assert_eq!(super::control_for("skipto one"), None);
        assert_eq!(
            super::control_for("jumpsongs"),
            Some(super::Control::JumpSongs)
        );
        // `jump songs` is two words, so it is a request.
        assert_eq!(super::control_for("jump songs"), None);
        assert_eq!(
            super::control_for("seek 1:30"),
            Some(super::Control::Seek("1:30".to_owned()))
        );
        assert_eq!(
            super::control_for("seek +15"),
            Some(super::Control::Seek("+15".to_owned()))
        );
        assert_eq!(super::control_for("seek"), None);
        // A song that starts with a control word is still a song.
        assert_eq!(super::control_for("stop this train"), None);
        assert_eq!(super::control_for("skip to my lou"), None);
    }

    #[test]
    fn playlist_command_is_built_from_subcommands() {
        let json = serde_json::to_value(super::commands()).expect("commands serialise");
        let playlist = json
            .as_array()
            .expect("command list")
            .iter()
            .find(|command| command["name"] == "playlist")
            .expect("playlist command must be registered");
        let subs = playlist["options"].as_array().expect("subcommands");
        let names: Vec<&str> = subs.iter().filter_map(|sub| sub["name"].as_str()).collect();
        assert_eq!(
            names,
            ["save", "add", "play", "show", "list", "delete", "limit"]
        );
        for sub in subs {
            assert_eq!(sub["type"], 1, "every action must be a subcommand");
        }
        let add = subs
            .iter()
            .find(|sub| sub["name"] == "add")
            .expect("add subcommand");
        let options = add["options"].as_array().expect("add options");
        assert_eq!(options[0]["name"], "name");
        assert_eq!(options[0]["required"], true);
        assert_eq!(options[1]["name"], "track");
    }

    #[test]
    fn only_playback_changes_are_posted_publicly() {
        use super::is_public_result;

        for name in [
            "play", "next", "skip", "back", "stop", "pause", "resume", "seek", "loop", "shuffle",
            "clear", "remove", "move", "skipto", "volume", "join",
        ] {
            assert!(is_public_result(name, None), "{name}");
        }
        assert!(is_public_result("playlist", Some("play")));
        for action in ["save", "add", "show", "list", "delete", "limit"] {
            assert!(
                !is_public_result("playlist", Some(action)),
                "playlist {action}"
            );
        }
        for name in [
            "leave",
            "queue",
            "nowplaying",
            "search",
            "stay",
            "jumpsongs",
            "djrole",
            "djmode",
            "setup",
            "teardown",
            "requestchannel",
        ] {
            assert!(!is_public_result(name, None), "{name}");
        }
    }

    #[test]
    fn only_the_searcher_picks_from_a_shared_picker() {
        use serenity::all::UserId;

        let owner = UserId::new(1);
        assert_eq!(super::not_your_picker(owner, "sam", owner), None);
        assert_eq!(
            super::not_your_picker(owner, "sam", UserId::new(2)).as_deref(),
            Some("This search is sam's. Type `!song name` for your own.")
        );
    }

    #[test]
    fn requestchannel_requires_manage_guild_and_disables_dms() {
        use serenity::all::Permissions;

        let json = serde_json::to_value(super::commands()).expect("commands serialise");
        let cmd = json
            .as_array()
            .expect("command list")
            .iter()
            .find(|command| command["name"] == "requestchannel")
            .expect("requestchannel command must be registered");
        assert_eq!(
            cmd["default_member_permissions"],
            Permissions::MANAGE_GUILD.bits().to_string()
        );
        assert_eq!(cmd["dm_permission"], false);
    }

    #[test]
    fn startup_error_classification_skips_auth_and_intent_errors() {
        use serenity::all::GatewayError;

        assert!(super::is_transient_startup_error(&serenity::Error::Io(
            std::io::Error::new(std::io::ErrorKind::TimedOut, "dns timeout")
        )));
        assert!(super::is_transient_startup_error(
            &serenity::Error::Gateway(GatewayError::ReconnectFailure)
        ));
        assert!(!super::is_transient_startup_error(
            &serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents)
        ));
        assert!(!super::is_transient_startup_error(
            &serenity::Error::Gateway(GatewayError::InvalidAuthentication)
        ));
        assert!(!super::is_transient_startup_error(&serenity::Error::Other(
            "fatal"
        )));
    }

    #[test]
    fn dotenv_parses_comments_exports_and_quotes() {
        let input = "\
# comment
   
TAYAMA_TOKEN=\"abc.123.xyz\"
export RUST_LOG='debug'
ENABLE_TEXT_REQUESTS = false
EMPTY=
BAD KEY=ignored
NO_EQUALS
";
        let pairs = super::parse_dotenv(input);
        assert_eq!(
            pairs,
            vec![
                ("TAYAMA_TOKEN".to_owned(), "abc.123.xyz".to_owned()),
                ("RUST_LOG".to_owned(), "debug".to_owned()),
                ("ENABLE_TEXT_REQUESTS".to_owned(), "false".to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn token_validation_rejects_missing_and_blank_values() {
        assert!(super::read_token(None).is_err());
        assert!(super::read_token(Some(String::new())).is_err());
        assert!(super::read_token(Some("   \t\n ".to_owned())).is_err());
        assert_eq!(
            super::read_token(Some("  secret-token \n".to_owned())).unwrap(),
            "secret-token"
        );
    }
}
