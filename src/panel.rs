//! The pinned music panel.
//!
//! One message per guild, owned by the bot, edited in place. Every user message
//! in the managed channel is deleted; the panel is the channel's only content.
//! Rendering is a pure function of queue state, so the panel is continuously
//! reconciled rather than having to be updated from every call site.
//!
//! A server without one gets a floating player instead: the same panel,
//! unpinned, posted under a command's answer and moved back to the bottom of
//! that channel whenever the conversation goes quiet. It goes when the bot
//! leaves voice, or when the server sets up a dedicated channel.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serenity::all::{
    ButtonStyle, ChannelId, ChannelType, ComponentInteraction, ComponentInteractionDataKind,
    Context, CreateActionRow, CreateAllowedMentions, CreateButton, CreateChannel, CreateEmbed,
    CreateEmbedAuthor, CreateEmbedFooter, CreateMessage, CreateSelectMenu, CreateSelectMenuKind,
    CreateSelectMenuOption, EditMessage, GetMessages, GuildId, Http, MessageId,
    PermissionOverwrite, PermissionOverwriteType, Permissions,
};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, error, info, warn};

use crate::queue::{self, Current, Queued};
use crate::{actions, icons, permissions, settings};

// Apple system palette: one accent per state, nothing else is coloured.
const ACCENT_PLAYING: u32 = 0x00FA_233B;
const ACCENT_IDLE: u32 = 0x008E_8E93;

const SEGMENTS: usize = 16;
const FILLED: char = '━';
const EMPTY: char = '─';

/// How often the reconciler looks at every panel.
const TICK: Duration = Duration::from_secs(1);
/// Progress is rendered in 5 s steps: still visibly running, while using
/// less than the clock's share of Discord's edit budget, so a button press or
/// a track change usually finds an edit free straight away.
const POSITION_QUANTUM: u64 = 5;
/// Never edit the same message faster than this. The progress itself only
/// changes every five seconds; the slightly shorter gap lets the tick that
/// lands on that boundary send, while a slow retry is still measured from
/// completion so it cannot walk back into the cooldown.
const MIN_EDIT_GAP: Duration = Duration::from_millis(4500);
/// Action-driven edits may bypass the reconciler gap, but not this floor.
const FORCE_GAP: Duration = Duration::from_secs(2);
/// Discord allows about five edits per five seconds per channel; three leaves
/// room for a flash or a button press without provoking a 429.
const EDIT_WINDOW: Duration = Duration::from_secs(5);
const EDIT_LIMIT: usize = 3;
/// A hung HTTP call must not freeze the reconciler.
const EDIT_TIMEOUT: Duration = Duration::from_secs(10);
/// A clock edit that Discord holds back with a 429 is dropped rather than
/// retried, so a track change never queues behind it. An unthrottled edit
/// takes about 300 ms.
const CLOCK_TIMEOUT: Duration = Duration::from_millis(1500);
/// Each dropped clock edit doubles the clock's gap up to this, and each edit
/// that goes straight through shortens it again, back down to `MIN_EDIT_GAP`. Once a message has been
/// edited for a while, Discord allows it about one edit every six seconds.
const MAX_CLOCK_GAP: Duration = Duration::from_secs(15);
const CLOCK_RECOVERY: Duration = Duration::from_millis(500);
/// A successful edit slower than this was retried around a 429.
const SLOW_EDIT: Duration = Duration::from_secs(2);
/// Repost a panel that keeps being throttled: Discord's per-message edit budget
/// tightens on a message that has been edited for a long time, and a fresh
/// message starts with a clean budget.
const SLOW_EDITS_BEFORE_REPOST: u8 = 5;
/// Never self-heal more often than this, so a slow network cannot cause a
/// repost loop.
const HEAL_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// Ticks between existence checks, so a panel deleted while idle still comes
/// back without waiting for the next edit.
const VERIFY_EVERY: u32 = 300;
const FLASH_TTL: Duration = Duration::from_secs(8);
/// A floating player moves to the bottom once the channel has been quiet this
/// long, so a burst of chat costs one repost rather than one per message.
const BUMP_QUIET: Duration = Duration::from_secs(2);
/// Never repost a floating player more often than this.
const MIN_BUMP_GAP: Duration = Duration::from_secs(5);
/// How long a public answer stays above the floating player.
const NOTE_TTL: Duration = Duration::from_secs(10);

const UP_NEXT_SHOWN: usize = 3;
/// Characters of "title - artist" that fit on one line of the card next to
/// the length, at the usual desktop and phone widths.
const UP_NEXT_LINE: usize = 38;
const QUEUE_MENU: usize = 25;
const PURGE_LIMIT: usize = 200;

static HTTP: OnceLock<Arc<Http>> = OnceLock::new();
static PANELS: LazyLock<DashMap<GuildId, Arc<Panel>>> = LazyLock::new(DashMap::new);
static FLOATING: LazyLock<DashMap<GuildId, Arc<Panel>>> = LazyLock::new(DashMap::new);
/// The last public answer per guild: each new one replaces it, and it goes
/// with the floating player.
static NOTES: LazyLock<DashMap<GuildId, (ChannelId, MessageId)>> = LazyLock::new(DashMap::new);
static FLASHES: LazyLock<DashMap<GuildId, Flash>> = LazyLock::new(DashMap::new);
static TICKER: OnceLock<()> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Pinned in the `/setup` channel.
    Dedicated,
    /// Follows the conversation in the channel where music was started.
    Floating,
}

struct Panel {
    kind: Kind,
    channel: ChannelId,
    inner: AsyncMutex<PanelInner>,
}

struct PanelInner {
    message: MessageId,
    last_embed: Option<String>,
    last_components: Option<String>,
    last_edit: Instant,
    edits: Edits,
    /// How long the clock waits between edits; it grows while Discord throttles.
    clock_gap: Duration,
    /// Consecutive edits that took long enough to have been retried around a 429.
    slow_edits: u8,
    last_repost: Instant,
    broken: bool,
    /// When a floating player should move back to the bottom of its channel.
    bump_after: Option<Instant>,
    last_bump: Instant,
}

/// Sliding-window limiter for panel edits.
#[derive(Default)]
struct Edits {
    times: VecDeque<Instant>,
}

impl Edits {
    fn forget_old(&mut self, now: Instant) {
        while self
            .times
            .front()
            .is_some_and(|then| now.saturating_duration_since(*then) >= EDIT_WINDOW)
        {
            self.times.pop_front();
        }
    }

    /// Record an edit if the window holds fewer than `limit`; the ticker
    /// retries otherwise.
    fn allow(&mut self, now: Instant, limit: usize) -> bool {
        self.forget_old(now);
        if self.times.len() >= limit {
            return false;
        }
        self.times.push_back(now);
        true
    }

    /// How long until the window has room for one more of `limit`.
    fn free_in(&mut self, now: Instant, limit: usize) -> Duration {
        self.forget_old(now);
        match self.times.len().checked_sub(limit) {
            Some(index) => (self.times[index] + EDIT_WINDOW).saturating_duration_since(now),
            None => Duration::ZERO,
        }
    }
}

#[derive(Clone)]
struct Flash {
    text: String,
    until: Instant,
}

struct View {
    current: Option<Current>,
    /// The card is showing the next queued track while its stream is prepared.
    loading: bool,
    position: Duration,
    paused: bool,
    /// The next track was refused by YouTube's bot check, and a retry is coming.
    retrying: bool,
    looping: bool,
    autoplay: bool,
    queue: Vec<Queued>,
    queue_len: usize,
    flash: Option<Flash>,
}

/// Called once on ready, before panels are registered.
pub fn init(http: Arc<Http>) {
    let _ = HTTP.set(http);
}

fn http() -> Option<Arc<Http>> {
    HTTP.get().cloned()
}

/// Register the deployed panel of a guild and keep it up to date.
fn register(guild_id: GuildId, channel: ChannelId, message: MessageId) -> Arc<Panel> {
    let panel = new_panel(Kind::Dedicated, channel, message);
    PANELS.insert(guild_id, Arc::clone(&panel));
    panel
}

fn new_panel(kind: Kind, channel: ChannelId, message: MessageId) -> Arc<Panel> {
    Arc::new(Panel {
        kind,
        channel,
        inner: AsyncMutex::new(PanelInner {
            message,
            last_embed: None,
            last_components: None,
            last_edit: Instant::now()
                .checked_sub(MIN_EDIT_GAP)
                .unwrap_or_else(Instant::now),
            edits: Edits::default(),
            clock_gap: MIN_EDIT_GAP,
            slow_edits: 0,
            last_repost: Instant::now(),
            broken: false,
            bump_after: None,
            last_bump: Instant::now()
                .checked_sub(MIN_BUMP_GAP)
                .unwrap_or_else(Instant::now),
        }),
    })
}

fn map(kind: Kind) -> &'static DashMap<GuildId, Arc<Panel>> {
    match kind {
        Kind::Dedicated => &PANELS,
        Kind::Floating => &FLOATING,
    }
}

fn get(kind: Kind, guild_id: GuildId) -> Option<Arc<Panel>> {
    map(kind).get(&guild_id).map(|panel| Arc::clone(&panel))
}

/// Whether `panel` is still the one registered for the guild: a panel that
/// was replaced or dropped must not post anything more.
fn is_current(guild_id: GuildId, panel: &Arc<Panel>) -> bool {
    map(panel.kind)
        .get(&guild_id)
        .is_some_and(|current| Arc::ptr_eq(&current, panel))
}

pub fn has_panel(guild_id: GuildId) -> bool {
    PANELS.contains_key(&guild_id)
}

pub fn panel_channel(guild_id: GuildId) -> Option<ChannelId> {
    PANELS.get(&guild_id).map(|panel| panel.channel)
}

pub async fn is_panel_message(guild_id: GuildId, message_id: MessageId) -> bool {
    let Some(panel) = PANELS.get(&guild_id).map(|panel| Arc::clone(&panel)) else {
        return false;
    };
    let inner = panel.inner.lock().await;
    inner.message == message_id
}

/// Whether Discord reported that the message no longer exists (HTTP 404 or
/// JSON error code 10008, Unknown Message).
fn is_unknown_message(err: &serenity::Error) -> bool {
    match err {
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) => {
            is_unknown_message_status(response.status_code.as_u16(), response.error.code)
        }
        _ => false,
    }
}

fn is_unknown_message_status(status: u16, code: isize) -> bool {
    status == 404 || code == 10008
}

/// Whether Discord rejected the request due to missing permissions (HTTP 403
/// or JSON error code 50013).
fn is_missing_permissions(err: &serenity::Error) -> bool {
    matches!(
        err,
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response))
            if response.status_code.as_u16() == 403 || response.error.code == 50013
    )
}

/// Refresh requested by an action: it may bypass the reconciler gap, so a
/// button click is visible immediately, but still waits out a short floor.
pub async fn refresh_now(guild_id: GuildId) {
    refresh_inner(guild_id, true).await;
}

/// Refresh both of a guild's panels, side by side, so a forced refresh waits
/// out one floor rather than two.
async fn refresh_inner(guild_id: GuildId, force: bool) {
    let dedicated = get(Kind::Dedicated, guild_id);
    let floating = get(Kind::Floating, guild_id);
    tokio::join!(
        async {
            if let Some(panel) = dedicated {
                refresh_panel(guild_id, &panel, force).await;
            }
        },
        async {
            if let Some(panel) = floating {
                refresh_panel(guild_id, &panel, force).await;
            }
        },
    );
}

async fn refresh_panel(guild_id: GuildId, panel: &Arc<Panel>, force: bool) {
    let Some(http) = http() else { return };

    // The reconciler never queues behind an action's edit: it skips the tick,
    // so one guild's wait cannot hold up every other panel.
    let mut inner = if force {
        panel.inner.lock().await
    } else {
        match panel.inner.try_lock() {
            Ok(inner) => inner,
            Err(_) => return,
        }
    };
    if inner.broken {
        return;
    }
    let elapsed = Instant::now().saturating_duration_since(inner.last_edit);
    if !force && elapsed < inner.clock_gap {
        return;
    }
    // An action (a track change, a button) waits for the floor and for a free
    // edit instead of being dropped, and renders after waiting, so what it
    // sends is current.
    if force {
        let wait = FORCE_GAP
            .saturating_sub(elapsed)
            .max(inner.edits.free_in(Instant::now(), EDIT_LIMIT));
        if !wait.is_zero() {
            tokio::time::sleep(wait.min(EDIT_WINDOW)).await;
        }
    }

    let (embed, components) = render(&view(guild_id).await, panel.kind);
    let embed_key = json_key(&embed);
    let components_key = json_key(&components);
    let embed_changed = inner.last_embed.as_deref() != Some(embed_key.as_str());
    let components_changed = inner.last_components.as_deref() != Some(components_key.as_str());
    if !embed_changed && !components_changed {
        return;
    }
    // Progress ticks leave the last edit of the window to actions, so a
    // track change is never stuck behind the clock.
    let limit = if force { EDIT_LIMIT } else { EDIT_LIMIT - 1 };
    if !inner.edits.allow(Instant::now(), limit) {
        return;
    }

    // Send only the half that changed: progress ticks update the embed while
    // the buttons and the jump menu stay untouched, keeping each PATCH small.
    let mut builder = EditMessage::new().allowed_mentions(CreateAllowedMentions::new());
    if embed_changed {
        builder = builder.embed(embed);
    }
    if components_changed {
        builder = builder.components(components);
    }
    let started = Instant::now();
    let result = tokio::time::timeout(
        if force { EDIT_TIMEOUT } else { CLOCK_TIMEOUT },
        panel.channel.edit_message(&http, inner.message, builder),
    )
    .await;
    // Measure the next gap from when the request finished, not when it began:
    // a slow retry would otherwise make the next tick fire one second later and
    // walk straight back into Discord's per-message cooldown.
    let took = started.elapsed();
    inner.last_edit = Instant::now();
    match result {
        Ok(Ok(_)) => {
            debug!(%guild_id, ms = took.as_millis(), "panel edited");
            if embed_changed {
                inner.last_embed = Some(embed_key);
            }
            if components_changed {
                inner.last_components = Some(components_key);
            }
            if took > SLOW_EDIT {
                inner.slow_edits = inner.slow_edits.saturating_add(1);
            } else {
                inner.slow_edits = 0;
                inner.clock_gap = inner
                    .clock_gap
                    .saturating_sub(CLOCK_RECOVERY)
                    .max(MIN_EDIT_GAP);
            }
            // A message that has been edited for days gets throttled by
            // Discord; a fresh message starts with a clean edit budget.
            if inner.slow_edits >= SLOW_EDITS_BEFORE_REPOST
                && inner.last_repost.elapsed() >= HEAL_COOLDOWN
            {
                inner.slow_edits = 0;
                inner.broken = true;
                drop(inner);
                repost_panel(guild_id, panel).await;
            }
        }
        Ok(Err(err)) => {
            if inner.broken {
                return;
            }
            // The panel may have been deleted: only re-post once Discord
            // confirms the message is gone (404 / 10008), so a transient API
            // error cannot duplicate it.
            warn!(%guild_id, error = %err, "panel edit failed");
            if is_unknown_message(&err) {
                inner.broken = true;
                drop(inner);
                repost_panel(guild_id, panel).await;
                return;
            }
            match panel.channel.message(&http, inner.message).await {
                Ok(_) => {}
                Err(check_err) if is_unknown_message(&check_err) => {
                    inner.broken = true;
                    drop(inner);
                    repost_panel(guild_id, panel).await;
                }
                Err(check_err) => {
                    warn!(%guild_id, error = %check_err, "could not verify panel message; leaving it alone");
                }
            }
        }
        Err(_) if !force => {
            inner.slow_edits = inner.slow_edits.saturating_add(1);
            inner.clock_gap = (inner.clock_gap * 2).min(MAX_CLOCK_GAP);
            debug!(%guild_id, gap_ms = inner.clock_gap.as_millis(), "clock edit throttled");
        }
        Err(_) => {
            warn!(%guild_id, "panel edit timed out; retrying on the next tick");
        }
    }
}

/// Post a fresh dedicated panel (the previous one is gone or unreadable).
pub async fn repost(guild_id: GuildId) {
    let Some(panel) = get(Kind::Dedicated, guild_id) else {
        return;
    };
    let mut inner = panel.inner.lock().await;
    if inner.broken {
        return;
    }
    inner.broken = true;
    drop(inner);
    repost_panel(guild_id, &panel).await;
}

async fn repost_panel(guild_id: GuildId, panel: &Arc<Panel>) {
    let Some(http) = http() else { return };

    let mut inner = panel.inner.lock().await;
    // `broken` is the claim: the caller that saw a missing or throttled panel
    // set it, and every other refresher bails out above.
    if !inner.broken || !is_current(guild_id, panel) {
        return;
    }
    // A repost replaces the old message; if it still exists and cannot be
    // removed, resume editing it and try the repost again after the next
    // cooldown rather than leaving two panels or a stranded one.
    let old = inner.message;
    if panel.channel.delete_message(&http, old).await.is_err()
        && panel.channel.message(&http, old).await.is_ok()
    {
        inner.broken = false;
        return;
    }

    let (embed, components) = render(&view(guild_id).await, panel.kind);
    let embed_key = json_key(&embed);
    let components_key = json_key(&components);
    let builder = CreateMessage::new()
        .embed(embed)
        .components(components)
        .allowed_mentions(CreateAllowedMentions::new());
    match panel.channel.send_message(&http, builder).await {
        Ok(message) => {
            if panel.kind == Kind::Dedicated {
                let _ = message.pin(&http).await;
            }
            inner.message = message.id;
            inner.last_embed = Some(embed_key);
            inner.last_components = Some(components_key);
            inner.last_edit = Instant::now();
            inner.slow_edits = 0;
            inner.last_repost = Instant::now();
            inner.broken = false;
            persist(guild_id, panel, message.id).await;
            info!(%guild_id, message = %message.id, "posted the music panel");
        }
        Err(err) => {
            inner.broken = true;
            error!(%guild_id, error = %err, "could not post the music panel");
        }
    }
}

async fn persist(guild_id: GuildId, panel: &Panel, message: MessageId) {
    let saved = match panel.kind {
        Kind::Dedicated => settings::set_panel(guild_id, panel.channel, message).await,
        Kind::Floating => settings::set_floating(guild_id, panel.channel, message).await,
    };
    if let Err(err) = saved {
        error!(%guild_id, %err, "could not persist the panel id");
    }
}

/// Post a floating player in `channel`, unless the guild already has one or
/// has a dedicated panel. The first channel keeps it.
pub async fn anchor_floating(guild_id: GuildId, channel: ChannelId) {
    if has_panel(guild_id) || FLOATING.contains_key(&guild_id) {
        return;
    }
    let Some(http) = http() else { return };

    let (embed, components) = render(&view(guild_id).await, Kind::Floating);
    let embed_key = json_key(&embed);
    let components_key = json_key(&components);
    let builder = CreateMessage::new()
        .embed(embed)
        .components(components)
        .allowed_mentions(CreateAllowedMentions::new());
    let message = match channel.send_message(&http, builder).await {
        Ok(message) => message,
        Err(err) => {
            warn!(%guild_id, %channel, error = %err, "could not post the floating player");
            return;
        }
    };

    let panel = new_panel(Kind::Floating, channel, message.id);
    {
        let mut inner = panel.inner.lock().await;
        inner.last_embed = Some(embed_key);
        inner.last_components = Some(components_key);
        inner.last_edit = Instant::now();
        inner.last_bump = Instant::now();
    }
    // Two commands answered at once can both get here: the first one wins.
    match FLOATING.entry(guild_id) {
        dashmap::Entry::Occupied(_) => {
            let _ = channel.delete_message(&http, message.id).await;
            return;
        }
        dashmap::Entry::Vacant(slot) => {
            slot.insert(Arc::clone(&panel));
        }
    }
    persist(guild_id, &panel, message.id).await;
    info!(%guild_id, %channel, message = %message.id, "posted the floating player");
}

/// Whether a message posted next to a floating player should move it down.
/// Only a message newer than the player sits under it (ids are time-ordered),
/// and the bot's own component messages (a fresh player) never count, so a
/// repost cannot set off another.
fn pushes_player_up(
    player: MessageId,
    message: MessageId,
    from_me: bool,
    has_components: bool,
) -> bool {
    message > player && !(from_me && has_components)
}

/// A message arrived somewhere: if it sits under the floating player, move
/// the player back to the bottom once the channel goes quiet.
pub async fn note_message(
    guild_id: GuildId,
    channel: ChannelId,
    message: MessageId,
    from_me: bool,
    has_components: bool,
) {
    let Some(panel) = get(Kind::Floating, guild_id) else {
        return;
    };
    if panel.channel != channel {
        return;
    }
    let mut inner = panel.inner.lock().await;
    if pushes_player_up(inner.message, message, from_me, has_components) {
        inner.bump_after = Some(Instant::now() + BUMP_QUIET);
    }
}

fn bump_due(bump_after: Option<Instant>, last_bump: Instant, now: Instant) -> bool {
    bump_after.is_some_and(|due| now >= due)
        && now.saturating_duration_since(last_bump) >= MIN_BUMP_GAP
}

/// Move the floating player to the bottom: post the new one first, then
/// delete the old one, so the channel is never left without a player.
async fn bump(guild_id: GuildId, panel: &Arc<Panel>) {
    let Some(http) = http() else { return };

    let mut inner = panel.inner.lock().await;
    let now = Instant::now();
    if inner.broken
        || !is_current(guild_id, panel)
        || !bump_due(inner.bump_after, inner.last_bump, now)
    {
        return;
    }
    inner.bump_after = None;
    inner.last_bump = now;

    let (embed, components) = render(&view(guild_id).await, panel.kind);
    let embed_key = json_key(&embed);
    let components_key = json_key(&components);
    let builder = CreateMessage::new()
        .embed(embed)
        .components(components)
        .allowed_mentions(CreateAllowedMentions::new());
    match panel.channel.send_message(&http, builder).await {
        Ok(message) => {
            let old = std::mem::replace(&mut inner.message, message.id);
            inner.last_embed = Some(embed_key);
            inner.last_components = Some(components_key);
            inner.last_edit = Instant::now();
            inner.edits = Edits::default();
            inner.slow_edits = 0;
            let _ = panel.channel.delete_message(&http, old).await;
            persist(guild_id, panel, message.id).await;
            debug!(%guild_id, message = %message.id, "moved the floating player down");
        }
        Err(err) => {
            warn!(%guild_id, error = %err, "could not move the floating player");
        }
    }
}

/// Keep `message` as the guild's one public answer and delete the previous.
/// It goes by itself after [`NOTE_TTL`] unless a newer one replaced it.
pub async fn replace_note(guild_id: GuildId, channel: ChannelId, message: MessageId) {
    let old = NOTES.insert(guild_id, (channel, message));
    if let (Some((old_channel, old_message)), Some(http)) = (old, http()) {
        let _ = old_channel.delete_message(&http, old_message).await;
    }
    if let Err(err) = settings::set_note(guild_id, Some((channel, message))).await {
        error!(%guild_id, %err, "could not persist the public answer");
    }
    tokio::spawn(async move {
        tokio::time::sleep(NOTE_TTL).await;
        if NOTES
            .remove_if(&guild_id, |_, (_, current)| *current == message)
            .is_none()
        {
            return;
        }
        if let Some(http) = http() {
            let _ = channel.delete_message(&http, message).await;
        }
        if let Err(err) = settings::set_note(guild_id, None).await {
            error!(%guild_id, %err, "could not clear the public answer");
        }
    });
}

async fn drop_note(guild_id: GuildId) {
    let Some((_, (channel, message))) = NOTES.remove(&guild_id) else {
        return;
    };
    if let Some(http) = http() {
        let _ = channel.delete_message(&http, message).await;
    }
    if let Err(err) = settings::set_note(guild_id, None).await {
        error!(%guild_id, %err, "could not clear the public answer");
    }
}

/// Remove the floating player and the answer above it, so leaving voice
/// leaves nothing behind.
pub async fn drop_floating(guild_id: GuildId) {
    drop_note(guild_id).await;
    let Some((_, panel)) = FLOATING.remove(&guild_id) else {
        return;
    };
    let message = panel.inner.lock().await.message;
    if let Some(http) = http() {
        let _ = panel.channel.delete_message(&http, message).await;
    }
    if let Err(err) = settings::clear_floating(guild_id).await {
        error!(%guild_id, %err, "could not clear the floating player");
    }
    info!(%guild_id, "removed the floating player");
}

/// Someone deleted the floating player while the bot is still in voice.
pub async fn floating_deleted(guild_id: GuildId, message: MessageId) {
    let Some(panel) = get(Kind::Floating, guild_id) else {
        return;
    };
    let mut inner = panel.inner.lock().await;
    if inner.message != message || inner.broken {
        return;
    }
    inner.broken = true;
    drop(inner);
    repost_panel(guild_id, &panel).await;
}

fn floating_channel(guild_id: GuildId) -> Option<ChannelId> {
    FLOATING.get(&guild_id).map(|panel| panel.channel)
}

/// Undo `/setup`: remove the panel, stop managing the channel, forget the
/// stored voice channel. Optionally delete the channel itself.
pub async fn teardown(
    ctx: &Context,
    guild_id: GuildId,
    delete_channel: bool,
) -> Result<String, String> {
    let existing = settings::panel(guild_id).await;
    PANELS.remove(&guild_id);
    FLASHES.remove(&guild_id);

    let mut deleted = None;
    if let Some((channel_id, message_id)) = existing {
        let _ = channel_id.delete_message(&ctx.http, message_id).await;
        if delete_channel {
            let name = {
                ctx.cache.guild(guild_id).and_then(|guild| {
                    guild
                        .channels
                        .get(&channel_id)
                        .map(|channel| channel.name.clone())
                })
            };
            match channel_id.delete(&ctx.http).await {
                Ok(_) => deleted = Some(name.unwrap_or_else(|| channel_id.to_string())),
                Err(err) => {
                    warn!(%channel_id, error = %err, "could not delete the managed channel")
                }
            }
        }
    }

    settings::clear_setup(guild_id)
        .await
        .map_err(|err| crate::actions::failure("clear the settings", err))?;

    Ok(match (existing.is_some(), deleted) {
        (true, Some(name)) => format!("Panel removed and #{name} deleted."),
        (true, None) => "Music panel removed; the channel is no longer managed.".to_owned(),
        (false, _) => "There was no music panel to remove.".to_owned(),
    })
}

/// A channel was deleted: stop tracking any panel that lived in it.
pub async fn forget_channel(guild_id: GuildId, channel: ChannelId) {
    if floating_channel(guild_id) == Some(channel) {
        FLOATING.remove(&guild_id);
        if let Err(err) = settings::clear_floating(guild_id).await {
            error!(%guild_id, %err, "could not clear the floating player");
        }
    }
    let Some(panel) = get(Kind::Dedicated, guild_id) else {
        return;
    };
    if panel.channel != channel {
        return;
    }
    PANELS.remove(&guild_id);
    if let Err(err) = settings::clear_panel(guild_id).await {
        error!(%guild_id, %err, "could not clear the panel setting");
    }
    info!(%guild_id, %channel, "managed channel deleted");
}

/// Drop all in-memory panel state for a guild the bot left or was kicked from.
pub async fn forget_guild(guild_id: GuildId) {
    PANELS.remove(&guild_id);
    FLOATING.remove(&guild_id);
    NOTES.remove(&guild_id);
    FLASHES.remove(&guild_id);
}

/// Set or replace the message that the next render should mention.
pub fn flash(guild_id: GuildId, text: impl Into<String>) {
    let text = truncate(text.into().trim().trim_end_matches('.'), 90);
    if text.is_empty() {
        return;
    }
    FLASHES.insert(
        guild_id,
        Flash {
            text,
            until: Instant::now() + FLASH_TTL,
        },
    );
}

fn live_flash(guild_id: GuildId) -> Option<Flash> {
    let flash = {
        let entry = FLASHES.get(&guild_id)?;
        entry.clone()
    };
    if flash.until <= Instant::now() {
        FLASHES.remove(&guild_id);
        return None;
    }
    Some(flash)
}

/// Create (or adopt) the channel, post and pin the panel, persist everything.
pub async fn setup(
    ctx: &Context,
    guild_id: GuildId,
    channel: Option<ChannelId>,
    name: Option<String>,
) -> Result<String, String> {
    let existing = settings::panel(guild_id).await;

    let (channel_id, created) = match channel {
        Some(id) => {
            match channel_kind(ctx, guild_id, id) {
                Some(ChannelType::Text) => {}
                Some(_) => return Err("Pick a text channel.".to_owned()),
                None => return Err("I can't see that channel.".to_owned()),
            }
            (id, false)
        }
        None => match existing {
            Some((id, _)) if channel_kind(ctx, guild_id, id).is_some() => (id, false),
            _ => (create_managed_channel(ctx, guild_id, name).await?, true),
        },
    };

    // A server with a dedicated panel has no floating player.
    drop_floating(guild_id).await;

    if let Some((old_channel, old_message)) = existing
        && old_channel != channel_id
    {
        let _ = old_channel.delete_message(&ctx.http, old_message).await;
    }

    let reusable = match existing {
        Some((old_channel, old_message)) if old_channel == channel_id => {
            channel_id.message(&ctx.http, old_message).await.ok()
        }
        _ => None,
    };

    let (message, payload) = match reusable {
        Some(message) => {
            if !message.pinned {
                let _ = message.pin(&ctx.http).await;
            }
            (message, None)
        }
        None => {
            let (embed, components) = render(&view(guild_id).await, Kind::Dedicated);
            let payload = (json_key(&embed), json_key(&components));
            let message = channel_id
                .send_message(
                    &ctx.http,
                    CreateMessage::new()
                        .embed(embed)
                        .components(components)
                        .allowed_mentions(CreateAllowedMentions::new()),
                )
                .await
                .map_err(|err| crate::actions::failure("post the panel", err))?;
            let _ = message.pin(&ctx.http).await;
            (message, Some(payload))
        }
    };

    settings::set_setup(guild_id, channel_id, message.id)
        .await
        .map_err(|err| crate::actions::failure("save the setup", err))?;
    let panel = register(guild_id, channel_id, message.id);
    if let Some((embed_key, components_key)) = payload {
        let mut inner = panel.inner.lock().await;
        inner.last_embed = Some(embed_key);
        inner.last_components = Some(components_key);
        inner.last_edit = Instant::now();
    } else {
        drop(panel);
        refresh_now(guild_id).await;
    }

    if !created {
        // Adopted channels may have history; the panel is the only thing kept.
        let http = ctx.http.clone();
        let keep = message.id;
        tokio::spawn(async move { purge(http, channel_id, keep).await });
    }

    Ok(format!("Music is ready in <#{channel_id}>."))
}

async fn create_managed_channel(
    ctx: &Context,
    guild_id: GuildId,
    name: Option<String>,
) -> Result<ChannelId, String> {
    let bot = { ctx.cache.current_user().id };
    let name = sanitize_name(name.as_deref().unwrap_or("music"));

    let allow_everyone = Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY
        // Dropping an audio file into the channel is a request, so uploading
        // has to stay possible.
        | Permissions::ATTACH_FILES;
    let deny_everyone = Permissions::ADD_REACTIONS
        | Permissions::EMBED_LINKS
        | Permissions::MENTION_EVERYONE
        | Permissions::SEND_TTS_MESSAGES
        | Permissions::CREATE_PUBLIC_THREADS
        | Permissions::CREATE_PRIVATE_THREADS
        | Permissions::SEND_MESSAGES_IN_THREADS
        | Permissions::USE_EXTERNAL_EMOJIS
        | Permissions::USE_EXTERNAL_STICKERS
        | Permissions::CREATE_INSTANT_INVITE;
    let allow_bot = Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::EMBED_LINKS
        | Permissions::MANAGE_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY;

    let builder = CreateChannel::new(name.clone())
        .kind(ChannelType::Text)
        .topic("Type a song name — requests are cleaned up automatically.")
        .permissions(vec![
            PermissionOverwrite {
                allow: allow_everyone,
                deny: deny_everyone,
                kind: PermissionOverwriteType::Role(guild_id.everyone_role()),
            },
            PermissionOverwrite {
                allow: allow_bot,
                deny: Permissions::empty(),
                kind: PermissionOverwriteType::Member(bot),
            },
        ]);

    let channel = match guild_id.create_channel(&ctx.http, builder).await {
        Ok(channel) => channel,
        Err(err) if is_missing_permissions(&err) => {
            warn!(
                %guild_id,
                error = %err,
                "missing permissions for channel overwrites; retrying without overwrites"
            );
            let fallback = CreateChannel::new(name)
                .kind(ChannelType::Text)
                .topic("Type a song name — requests are cleaned up automatically.");
            guild_id
                .create_channel(&ctx.http, fallback)
                .await
                .map_err(|err| crate::actions::failure("create the channel", err))?
        }
        Err(err) => return Err(crate::actions::failure("create the channel", err)),
    };
    info!(%guild_id, channel = %channel.id, "created the managed music channel");
    Ok(channel.id)
}

fn channel_kind(ctx: &Context, guild_id: GuildId, channel_id: ChannelId) -> Option<ChannelType> {
    let guild = ctx.cache.guild(guild_id)?;
    guild.channels.get(&channel_id).map(|channel| channel.kind)
}

fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    for character in raw.chars() {
        if character.is_ascii_alphanumeric() {
            out.push(character.to_ascii_lowercase());
        } else if matches!(character, ' ' | '-' | '_') && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-');
    if out.is_empty() {
        "music".to_owned()
    } else {
        out.chars().take(90).collect()
    }
}

/// Remove everything except the panel from an adopted channel.
async fn purge(http: Arc<Http>, channel: ChannelId, keep: MessageId) {
    let mut before: Option<MessageId> = None;
    let mut removed = 0_usize;
    while removed < PURGE_LIMIT {
        let mut builder = GetMessages::new().limit(100);
        if let Some(id) = before {
            builder = builder.before(id);
        }
        let messages = match channel.messages(&http, builder).await {
            Ok(messages) => messages,
            Err(err) => {
                warn!(%channel, error = %err, "could not list old messages");
                return;
            }
        };
        if messages.is_empty() {
            break;
        }
        before = messages.last().map(|message| message.id);
        for message in messages {
            if message.id == keep {
                continue;
            }
            if message.delete(&http).await.is_ok() {
                removed += 1;
            }
            if removed >= PURGE_LIMIT {
                break;
            }
        }
        if before.is_none() {
            break;
        }
    }
    info!(%channel, removed, "cleared messages from the managed channel");
}

async fn verify(guild_id: GuildId, panel: &Arc<Panel>) {
    let Some(http) = http() else { return };

    let mut inner = panel.inner.lock().await;
    match panel.channel.message(&http, inner.message).await {
        Ok(message) => {
            if panel.kind == Kind::Dedicated && !message.pinned {
                let _ = message.pin(&http).await;
            }
        }
        Err(err) if is_unknown_message(&err) => {
            if inner.broken {
                return;
            }
            inner.broken = true;
            drop(inner);
            repost_panel(guild_id, panel).await;
        }
        Err(err) => {
            warn!(%guild_id, error = %err, "could not verify panel message; leaving it alone");
        }
    }
}

/// Restore panels after a restart, then start the ticker.
pub async fn restore(ctx: &Context) {
    init(ctx.http.clone());

    for (guild_id, channel, message) in settings::panels().await {
        let panel = register(guild_id, channel, message);
        tokio::spawn(async move { verify(guild_id, &panel).await });
    }

    // The queue a floating player showed is gone with the old process, and
    // so is the answer above it.
    for (guild_id, channel, message) in settings::floating_notes().await {
        let http = ctx.http.clone();
        tokio::spawn(async move {
            let _ = channel.delete_message(&http, message).await;
            if let Err(err) = settings::set_note(guild_id, None).await {
                error!(%guild_id, %err, "could not clear the public answer");
            }
        });
    }
    for (guild_id, channel, message) in settings::floating_panels().await {
        let http = ctx.http.clone();
        tokio::spawn(async move {
            let _ = channel.delete_message(&http, message).await;
            if let Err(err) = settings::clear_floating(guild_id).await {
                error!(%guild_id, %err, "could not clear the floating player");
            }
        });
    }

    start_ticker();
}

fn start_ticker() {
    if TICKER.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ticks = 0u32;
        loop {
            interval.tick().await;
            ticks = ticks.wrapping_add(1);
            let panels: Vec<(GuildId, Arc<Panel>)> = PANELS
                .iter()
                .chain(FLOATING.iter())
                .map(|panel| (*panel.key(), Arc::clone(panel.value())))
                .collect();
            let check = ticks.is_multiple_of(VERIFY_EVERY);
            // Every panel at once, so one that Discord is throttling cannot hold
            // up the clocks of the others. The tick still waits for them all,
            // so a slow panel never piles up a queue of its own.
            let mut work = tokio::task::JoinSet::new();
            for (guild_id, panel) in panels {
                work.spawn(async move {
                    if check {
                        verify(guild_id, &panel).await;
                    }
                    if panel.kind == Kind::Floating {
                        bump(guild_id, &panel).await;
                    }
                    refresh_panel(guild_id, &panel, false).await;
                });
            }
            while work.join_next().await.is_some() {}
        }
    });
}

async fn view(guild_id: GuildId) -> View {
    let snapshot = queue::snapshot(guild_id).await;
    // Tracks queued, but none on air or on its way: play starts them.
    let stalled = snapshot.current.is_none() && !snapshot.active && !snapshot.preparing;

    // Between a skip and the next stream becoming ready the current track is
    // gone but the queue already knows what comes next: show that immediately.
    let (current, loading) = match snapshot.current {
        // A handle exists for the old track until the new one starts, so the
        // explicit `preparing` flag decides whether the card shows progress.
        Some(current) => (Some(current), snapshot.preparing || !snapshot.active),
        // Nothing claimed yet (the transition just started): name the next one.
        None => match snapshot.queue.first() {
            Some(next) => (
                Some(Current {
                    title: next.title.clone(),
                    artist: next.artist.clone(),
                    duration: next.duration,
                    requester: next.requester.clone(),
                    video_id: next.source.video_id().map(str::to_owned),
                    wide: None,
                    cover: next.source.video_id().and_then(queue::cached_cover),
                    live: false,
                }),
                true,
            ),
            None => (None, false),
        },
    };

    View {
        current,
        loading,
        // Quantised so the payload only changes when the clock visibly moves.
        position: Duration::from_secs(
            snapshot.position.as_secs() / POSITION_QUANTUM * POSITION_QUANTUM,
        ),
        paused: snapshot.paused || (stalled && snapshot.queue_len > 0),
        retrying: snapshot.retrying,
        looping: snapshot.looping,
        autoplay: snapshot.autoplay,
        queue: snapshot.queue,
        queue_len: snapshot.queue_len,
        flash: live_flash(guild_id),
    }
}

/// The fallback cover when YouTube Music's own artwork is unknown, in the
/// shape of the video: 16:9 for a wide one, otherwise the 4:3 image.
fn cover(video_id: &str, wide: Option<bool>) -> String {
    let size = if wide == Some(false) {
        "hqdefault"
    } else {
        "hq720"
    };
    format!("https://i.ytimg.com/vi/{video_id}/{size}.jpg")
}

/// A stable key for "did anything visible change?".
fn json_key<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Shown for as long as a retry is coming, unlike a flash.
const RETRYING: &str = "YouTube is refusing the bot right now · trying again soon";

fn render(view: &View, kind: Kind) -> (CreateEmbed, Vec<CreateActionRow>) {
    // One accent, for playing. Paused and idle are the same quiet grey: a
    // dimmed state, not a second colour.
    let accent = if view.current.is_some() && !view.paused {
        ACCENT_PLAYING
    } else {
        ACCENT_IDLE
    };
    let mut embed = CreateEmbed::new().color(accent);

    match &view.current {
        Some(current) => {
            let state = if view.retrying {
                "Waiting for YouTube"
            } else if view.loading && view.paused {
                "Stopped"
            } else if view.loading {
                "Loading"
            } else if view.paused {
                "Paused"
            } else if current.live {
                "Live"
            } else {
                "Now Playing"
            };
            embed = embed
                .author(CreateEmbedAuthor::new(state))
                .title(truncate(&current.title, 80))
                .description(now_playing(view, current));
            if let Some(video_id) = &current.video_id {
                embed = embed.url(watch_url(video_id));
                // While loading, an unknown cover is left out rather than
                // guessed: a placeholder in the wrong shape would jump.
                match (&current.cover, view.loading) {
                    (Some(art), _) => embed = embed.image(art.clone()),
                    (None, false) => embed = embed.image(cover(video_id, current.wide)),
                    (None, true) => {}
                }
            }
        }
        None => {
            let hint = match kind {
                Kind::Dedicated => {
                    "Type a song name or paste a link.\n-# Start with ! to pick from the results."
                }
                Kind::Floating => "Use /play to add a song.",
            };
            embed = embed.title("Nothing Playing").description(hint);
        }
    }

    if !view.queue.is_empty() {
        // No count in the name: "and 6 more" under the list already says it.
        embed = embed.field("Up Next", up_next(view), false);
    }

    // The footer holds one transient answer, so it changes without moving
    // the card. Modes are not repeated there: their buttons light up.
    if let Some(flash) = &view.flash {
        embed = embed.footer(CreateEmbedFooter::new(flash.text.clone()));
    } else if view.retrying {
        embed = embed.footer(CreateEmbedFooter::new(RETRYING));
    }

    (embed, components(view))
}

/// Artist, the bar between elapsed time and length, and who asked for it.
fn now_playing(view: &View, current: &Current) -> String {
    let mut lines = Vec::new();
    if let Some(artist) = current
        .artist
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
    {
        lines.push(truncate(artist, 70));
    }
    if !view.loading {
        let elapsed = queue::format_clock(view.position);
        lines.push(match current.duration {
            // A live stream has no end to draw a bar towards.
            _ if current.live => format!("{elapsed} · Live"),
            Some(duration) => format!(
                "{elapsed}  {}  {}",
                tint(
                    &bar(view.position, duration),
                    current.video_id.as_deref().map(watch_url).as_deref(),
                ),
                queue::format_clock(duration)
            ),
            None => elapsed,
        });
    }
    if let Some(requester) = &current.requester {
        lines.push(format!("-# Requested by {}", truncate(&requester.name, 32)));
    }
    lines.join("\n")
}

/// One line per track: `1. Baba Yaga - Light · 2:31`, numbered as `remove`,
/// `move` and `skipto` count. The title and artist are cut together so the
/// length never wraps onto a line of its own.
fn up_next(view: &View) -> String {
    let mut lines = Vec::new();
    for (index, item) in view.queue.iter().take(UP_NEXT_SHOWN).enumerate() {
        let number = index + 1;
        let name = match item
            .artist
            .as_deref()
            .map(str::trim)
            .filter(|artist| !artist.is_empty())
        {
            Some(artist) => format!("{} - {artist}", item.title.trim()),
            None => item.title.trim().to_owned(),
        };
        // The number takes room from the name, so the line stays one line.
        let room = UP_NEXT_LINE.saturating_sub(format!("{number}. ").len());
        // `1\.`: escaped, so Discord shows the number as written instead of
        // indenting the lines as a list.
        let mut line = format!("{number}\\. {}", truncate(&name, room));
        if let Some(duration) = item.duration {
            line.push_str(&format!(" · {}", queue::format_clock(duration)));
        }
        lines.push(line);
    }
    if view.queue_len > UP_NEXT_SHOWN {
        lines.push(format!("-# and {} more", view.queue_len - UP_NEXT_SHOWN));
    }
    lines.join("\n")
}

fn components(view: &View) -> Vec<CreateActionRow> {
    let idle = view.current.is_none();
    let mode = |on: bool| {
        if on {
            ButtonStyle::Primary
        } else {
            ButtonStyle::Secondary
        }
    };
    // The toggle stays grey like the other transport buttons; only the modes
    // that are on turn blue.
    let playing = !view.paused && !idle;
    let (toggle_icon, toggle_label) = if playing {
        ("pause", "Pause")
    } else {
        ("play", "Play")
    };

    // Two rows of three icon-only buttons: Discord sizes a button to its
    // content and aligns rows on the left, so equal rows are what keep the
    // panel even.
    let mut rows = vec![
        CreateActionRow::Buttons(vec![
            control(
                "panel:prev",
                "previous",
                "Previous",
                ButtonStyle::Secondary,
                idle,
            ),
            control(
                "panel:toggle",
                toggle_icon,
                toggle_label,
                ButtonStyle::Secondary,
                idle,
            ),
            control("panel:next", "next", "Next", ButtonStyle::Secondary, idle),
        ]),
        CreateActionRow::Buttons(vec![
            control("panel:loop", "repeat", "Repeat", mode(view.looping), idle),
            // A setting, not a transport control: usable even when idle.
            control(
                "panel:autoplay",
                "autoplay",
                "Autoplay",
                mode(view.autoplay),
                false,
            ),
            control("panel:stop", "stop", "Stop", ButtonStyle::Secondary, idle),
        ]),
    ];

    // One queued track is not a choice; the menu only earns its row when there
    // is somewhere else to jump to.
    if !idle && view.queue.len() > 1 {
        let options = view
            .queue
            .iter()
            .take(QUEUE_MENU)
            .enumerate()
            .map(|(index, item)| {
                let mut option = CreateSelectMenuOption::new(
                    format!("{}. {}", index + 1, truncate(&item.title, 90)),
                    // The id, not the current position: by the time the click
                    // arrives the queue may have moved underneath the menu.
                    item.id.to_string(),
                );
                let detail: Vec<String> = item
                    .artist
                    .as_deref()
                    .map(str::trim)
                    .filter(|artist| !artist.is_empty())
                    .map(|artist| truncate(artist, 60))
                    .into_iter()
                    .chain(item.duration.map(queue::format_clock))
                    .collect();
                if !detail.is_empty() {
                    option = option.description(detail.join(" · "));
                }
                option
            })
            .collect();
        // Above the buttons, between them and the card: a menu that is
        // opened by mistake does nothing, a button pressed by mistake does.
        rows.insert(
            0,
            CreateActionRow::SelectMenu(
                CreateSelectMenu::new("panel:jump", CreateSelectMenuKind::String { options })
                    .placeholder("Up Next"),
            ),
        );
    }

    rows
}

/// An icon-only control, or its name when the icon could not be uploaded.
fn control(id: &str, icon: &str, label: &str, style: ButtonStyle, disabled: bool) -> CreateButton {
    let button = CreateButton::new(id).style(style).disabled(disabled);
    match icons::icon(icon) {
        Some(emoji) => button.emoji(emoji),
        None => button.label(label),
    }
}

fn bar(position: Duration, duration: Duration) -> String {
    let total = duration.as_secs().max(1);
    let played = position.as_secs().min(total);
    let filled = ((played as f64 / total as f64) * SEGMENTS as f64).round() as usize;
    let filled = filled.min(SEGMENTS);
    let mut out = String::with_capacity(SEGMENTS * 3);
    for index in 0..SEGMENTS {
        out.push(if index < filled { FILLED } else { EMPTY });
    }
    out
}

/// Discord draws `━` and `─` at nearly the same weight, and plain text has no
/// colour, so the played part is made a link to the track: links are the one
/// text Discord colours.
fn tint(bar: &str, link: Option<&str>) -> String {
    let split = bar.find(EMPTY).unwrap_or(bar.len());
    let (played, rest) = bar.split_at(split);
    match link {
        Some(link) if !played.is_empty() => format!("[{played}]({link}){rest}"),
        _ => bar.to_owned(),
    }
}

fn watch_url(video_id: &str) -> String {
    format!("https://music.youtube.com/watch?v={video_id}")
}

/// Trim to `limit` characters on a word boundary, adding an ellipsis.
fn truncate(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    if let Some(cut) = out.rfind(' ')
        && cut > limit / 2
    {
        out.truncate(cut);
    }
    out.push('…');
    out
}

enum Action {
    Prev,
    Toggle,
    Next,
    Loop,
    Autoplay,
    Stop,
    Jump(u64),
}

fn action_for(custom_id: &str, kind: &ComponentInteractionDataKind) -> Option<Action> {
    match custom_id {
        "panel:prev" => Some(Action::Prev),
        "panel:toggle" => Some(Action::Toggle),
        "panel:next" => Some(Action::Next),
        "panel:loop" => Some(Action::Loop),
        "panel:autoplay" => Some(Action::Autoplay),
        "panel:stop" => Some(Action::Stop),
        "panel:jump" => match kind {
            ComponentInteractionDataKind::StringSelect { values } => {
                values.first()?.parse::<u64>().ok().map(Action::Jump)
            }
            _ => None,
        },
        _ => None,
    }
}

async fn execute(guild_id: GuildId, action: Action) -> Result<String, String> {
    match action {
        Action::Prev => match queue::back(guild_id).await {
            Some(title) => Ok(format!("Playing previous · {title}")),
            None => Err("There is no previous track.".to_owned()),
        },
        Action::Toggle => {
            let snapshot = queue::snapshot(guild_id).await;
            // With nothing on air the button is play, for a queue that stands
            // still.
            if snapshot.paused || snapshot.current.is_none() {
                actions::resume(guild_id)
                    .await
                    .map(|_| "Resumed".to_owned())
            } else {
                actions::pause(guild_id).await.map(|_| "Paused".to_owned())
            }
        }
        Action::Next => actions::skip(guild_id).await.map(|_| "Skipped".to_owned()),
        Action::Loop => queue::toggle_loop(guild_id).await.map(|looping| {
            if looping {
                "Repeat on".to_owned()
            } else {
                "Repeat off".to_owned()
            }
        }),
        Action::Autoplay => {
            let autoplay = queue::toggle_autoplay(guild_id).await?;
            Ok(if autoplay {
                "Autoplay on"
            } else {
                "Autoplay off"
            }
            .to_owned())
        }
        Action::Stop => actions::stop(guild_id).await.map(|_| "Stopped".to_owned()),
        Action::Jump(id) => {
            let skips = settings::jump_skips(guild_id).await;
            queue::jump(guild_id, id, skips).await
        }
    }
}

/// Handle a click on any panel control.
pub async fn handle_component(ctx: &Context, component: &ComponentInteraction) {
    let Some(guild_id) = component.guild_id else {
        return;
    };
    if component.defer(&ctx.http).await.is_err() {
        return;
    }

    if !permissions::is_dj_member(
        component.member.as_ref(),
        settings::dj_enforced(guild_id).await,
    ) {
        flash(guild_id, "Only the DJ can do that.");
        refresh_now(guild_id).await;
        return;
    }

    let Some(action) = action_for(&component.data.custom_id, &component.data.kind) else {
        return;
    };
    // A button's result is already on the card (the state, the track, the lit
    // button), so only a refusal needs words.
    if let Err(text) = execute(guild_id, action).await {
        flash(guild_id, text);
    }
    refresh_now(guild_id).await;
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        ACCENT_IDLE, ACCENT_PLAYING, EDIT_LIMIT, EDIT_WINDOW, Edits, FILLED, Kind, MIN_BUMP_GAP,
        SEGMENTS, View, action_for, bar, bump_due, pushes_player_up, render,
    };
    use crate::queue::{Current, Queued, RequestedBy, Source};
    use serenity::all::MessageId;
    use serenity::all::{ComponentInteractionDataKind, UserId};

    fn current(video_id: Option<&str>) -> Current {
        Current {
            title: "Hana ni Natte".to_owned(),
            artist: Some("Ryokuoushoku Shakai".to_owned()),
            duration: Some(Duration::from_secs(224)),
            requester: Some(RequestedBy {
                id: UserId::new(1),
                name: "sam".to_owned(),
            }),
            video_id: video_id.map(str::to_owned),
            wide: None,
            cover: None,
            live: false,
        }
    }

    fn sample(current: Option<Current>, paused: bool) -> View {
        View {
            current,
            loading: false,
            position: Duration::from_secs(80),
            paused,
            retrying: false,
            looping: false,
            autoplay: false,
            queue: Vec::new(),
            queue_len: 0,
            flash: None,
        }
    }

    #[test]
    fn a_live_stream_says_live_instead_of_drawing_a_bar() {
        let mut live = current(Some("4t4AQ15yj1M"));
        live.live = true;
        live.duration = None;

        let playing = embed_json(&sample(Some(live.clone()), false));
        assert_eq!(playing["author"]["name"], "Live");
        let description = playing["description"].as_str().expect("description");
        assert!(description.contains("1:20 · Live"), "{description}");
        assert!(!description.contains(FILLED), "no bar for a live stream");

        // Paused and loading say so, as they do for any track.
        assert_eq!(
            embed_json(&sample(Some(live.clone()), true))["author"]["name"],
            "Paused"
        );
        let mut loading = sample(Some(live), false);
        loading.loading = true;
        assert_eq!(embed_json(&loading)["author"]["name"], "Loading");
    }

    fn embed_json(view: &View) -> serde_json::Value {
        let (embed, _) = render(view, Kind::Dedicated);
        serde_json::to_value(&embed).expect("embed serialises")
    }

    fn rows_json(view: &View) -> serde_json::Value {
        let (_, rows) = render(view, Kind::Dedicated);
        serde_json::to_value(&rows).expect("components serialise")
    }

    #[test]
    fn bar_fills_proportionally_and_never_overflows() {
        let text = bar(Duration::ZERO, Duration::from_secs(100));
        assert_eq!(text.chars().count(), SEGMENTS);
        assert_eq!(text.chars().filter(|c| *c == FILLED).count(), 0);

        let text = bar(Duration::from_secs(50), Duration::from_secs(100));
        assert_eq!(text.chars().filter(|c| *c == FILLED).count(), SEGMENTS / 2);

        let text = bar(Duration::from_secs(120), Duration::from_secs(100));
        assert_eq!(text.chars().filter(|c| *c == FILLED).count(), SEGMENTS);
    }

    #[test]
    fn the_played_part_of_the_bar_is_a_link() {
        let half = bar(Duration::from_secs(50), Duration::from_secs(100));
        let tinted = super::tint(&half, Some("https://x"));
        let played: String = std::iter::repeat_n(FILLED, SEGMENTS / 2).collect();
        assert!(tinted.starts_with(&format!("[{played}](https://x)")));
        assert!(tinted.ends_with(super::EMPTY));
        // Nothing played yet, or nowhere to link: the plain bar.
        let empty = bar(Duration::ZERO, Duration::from_secs(100));
        assert_eq!(super::tint(&empty, Some("https://x")), empty);
        assert_eq!(super::tint(&half, None), half);
    }

    #[test]
    fn edits_stay_inside_discords_bucket() {
        let mut edits = Edits::default();
        let start = Instant::now();
        for _ in 0..EDIT_LIMIT {
            assert!(edits.allow(start, EDIT_LIMIT));
        }
        assert!(!edits.allow(start, EDIT_LIMIT));
        // The oldest edit leaves the window, so one more slot opens up.
        assert!(edits.allow(start + EDIT_WINDOW, EDIT_LIMIT));
    }

    #[test]
    fn progress_ticks_leave_room_for_a_track_change() {
        let mut edits = Edits::default();
        let start = Instant::now();
        for _ in 0..EDIT_LIMIT - 1 {
            assert!(edits.allow(start, EDIT_LIMIT - 1));
        }
        assert!(
            !edits.allow(start, EDIT_LIMIT - 1),
            "the clock stops at its share"
        );
        assert_eq!(edits.free_in(start, EDIT_LIMIT), Duration::ZERO);
        assert!(
            edits.allow(start, EDIT_LIMIT),
            "the action gets the reserved edit"
        );
        // Full now: the next action learns how long to wait, not just "no".
        let later = start + Duration::from_secs(1);
        assert_eq!(
            edits.free_in(later, EDIT_LIMIT),
            EDIT_WINDOW - Duration::from_secs(1)
        );
    }

    #[test]
    fn idle_panel_is_grey_and_only_has_buttons() {
        let view = sample(None, false);
        let embed = embed_json(&view);
        assert_eq!(embed["color"], serde_json::json!(ACCENT_IDLE));
        assert_eq!(embed["title"], "Nothing Playing");
        assert!(embed.get("fields").is_none());
        assert!(embed.get("footer").is_none(), "nothing to say while idle");

        let rows = rows_json(&view);
        assert_eq!(rows.as_array().map(Vec::len), Some(2));
        let transport = rows[0]["components"].as_array().expect("transport");
        assert_eq!(transport.len(), 3);
        // Idle dims the controls instead of hiding them, so the card never reflows.
        assert!(transport.iter().all(|button| button["disabled"] == true));
        let modes = rows[1]["components"].as_array().expect("modes");
        assert_eq!(modes.len(), 3, "rows of equal length keep the panel even");
        // Autoplay is a setting and stays usable while idle.
        assert_eq!(modes[1]["custom_id"], "panel:autoplay");
        assert_eq!(modes[1]["disabled"], false);
    }

    #[test]
    fn idle_hint_matches_the_panel() {
        let view = sample(None, false);
        let (dedicated, _) = render(&view, Kind::Dedicated);
        let (floating, _) = render(&view, Kind::Floating);
        let dedicated = serde_json::to_value(&dedicated).expect("embed");
        let floating = serde_json::to_value(&floating).expect("embed");
        assert!(
            dedicated["description"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Type a song name")
        );
        assert_eq!(floating["description"], "Use /play to add a song.");
    }

    #[test]
    fn only_playing_is_coloured_and_every_button_is_grey() {
        let playing = sample(Some(current(None)), false);
        assert_eq!(
            embed_json(&playing)["color"],
            serde_json::json!(ACCENT_PLAYING)
        );
        // Two button rows; no jump menu with an empty queue.
        assert_eq!(rows_json(&playing).as_array().map(Vec::len), Some(2));
        // Every transport button is grey, playing or not; only the modes that
        // are on turn blue.
        let transport = &rows_json(&playing)[0]["components"];
        assert_eq!(transport[0]["style"], serde_json::json!(2));
        assert_eq!(transport[1]["style"], serde_json::json!(2));
        assert_eq!(transport[2]["style"], serde_json::json!(2));

        let paused = sample(Some(current(None)), true);
        assert_eq!(embed_json(&paused)["color"], serde_json::json!(ACCENT_IDLE));
        let rows = rows_json(&paused);
        for row in rows.as_array().expect("rows") {
            for button in row["components"].as_array().expect("buttons") {
                assert_eq!(button["style"], serde_json::json!(2), "{button}");
            }
        }
    }

    #[test]
    fn buttons_fall_back_to_their_names_without_icons() {
        // No icons were uploaded in a test run.
        let rows = rows_json(&sample(Some(current(None)), true));
        let labels: Vec<&str> = rows
            .as_array()
            .expect("rows")
            .iter()
            .flat_map(|row| row["components"].as_array().expect("buttons"))
            .map(|button| button["label"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            labels,
            ["Previous", "Play", "Next", "Repeat", "Autoplay", "Stop"]
        );
        assert!(
            !serde_json::to_string(&rows)
                .expect("json")
                .contains("\"emoji\"")
        );
    }

    #[test]
    fn description_carries_artist_bar_and_requester() {
        let view = sample(Some(current(Some("abc"))), false);
        let embed = embed_json(&view);
        let description = embed["description"].as_str().expect("description");
        let lines: Vec<&str> = description.lines().collect();
        assert_eq!(lines[0], "Ryokuoushoku Shakai");
        assert!(lines[1].starts_with("1:20  "));
        assert!(lines[1].contains(FILLED));
        assert!(
            lines[1].ends_with("  3:44"),
            "the full length, not the time left"
        );
        assert_eq!(lines[2], "-# Requested by sam");
        assert_eq!(embed["title"], "Hana ni Natte");
        assert!(
            embed["url"].as_str().unwrap_or_default().contains("abc"),
            "the title links to the track"
        );
        assert!(embed.get("footer").is_none(), "no modes on, nothing to say");
    }

    #[test]
    fn loading_card_names_the_next_track_without_a_bar() {
        let mut view = sample(Some(current(Some("abc"))), false);
        view.loading = true;
        let embed = embed_json(&view);
        assert_eq!(embed["author"]["name"], "Loading");
        let description = embed["description"].as_str().unwrap_or_default();
        assert!(description.starts_with("Ryokuoushoku Shakai"));
        assert!(!description.contains(FILLED));
        assert_eq!(embed["title"], "Hana ni Natte");
    }

    #[test]
    fn unknown_duration_shows_no_bar_and_no_total() {
        let mut track = current(Some("abc"));
        track.duration = None;
        let view = sample(Some(track), false);
        let description = embed_json(&view)["description"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(!description.contains(FILLED));
        assert_eq!(
            description,
            "Ryokuoushoku Shakai\n1:20\n-# Requested by sam"
        );
    }

    #[test]
    fn up_next_is_capped_and_counted() {
        let mut view = sample(Some(current(None)), false);
        view.queue = (0..8)
            .map(|index| {
                Queued::new(
                    Source::Youtube("id".to_owned()),
                    format!("Track {index}"),
                    Some("Artist".to_owned()),
                    Some(Duration::from_secs(120)),
                    None,
                )
            })
            .collect();
        view.queue_len = 8;
        let embed = embed_json(&view);
        let field = &embed["fields"][0];
        assert_eq!(field["name"], "Up Next");
        let value = field["value"].as_str().expect("field value");
        // Three tracks, one line each, then the rest.
        assert_eq!(value.lines().count(), 4);
        assert!(value.starts_with("1\\. Track 0 - Artist · 2:00\n2\\. Track 1 - Artist · 2:00\n"));
        assert!(value.ends_with("-# and 5 more"));
        // A queue worth jumping into gets its own menu.
        let rows = rows_json(&view);
        assert_eq!(rows.as_array().map(Vec::len), Some(3));
        assert_eq!(
            rows[0]["components"][0]["placeholder"], "Up Next",
            "the menu comes first"
        );
        assert_eq!(
            rows[0]["components"][0]["options"][0]["description"],
            "Artist · 2:00"
        );

        // A long title and artist are cut together, keeping the length.
        view.queue[0].title = "Catch Me Outside 2".to_owned();
        view.queue[0].artist = Some("Ski Mask the Slump God".to_owned());
        let value = embed_json(&view)["fields"][0]["value"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let first = value.lines().next().unwrap_or_default();
        assert!(first.ends_with("… · 2:00"), "{first}");
        assert!(first.starts_with("1\\. Catch Me"), "{first}");
        assert!(first.chars().count() <= super::UP_NEXT_LINE + "\\ · 2:00".len());
    }

    #[test]
    fn jump_menu_needs_at_least_two_queued_tracks() {
        let mut view = sample(Some(current(None)), false);
        let first = Queued::new(
            Source::Youtube("next".to_owned()),
            "Next".to_owned(),
            None,
            Some(Duration::from_secs(120)),
            None,
        );
        let second = Queued::new(
            Source::Youtube("later".to_owned()),
            "Later".to_owned(),
            None,
            Some(Duration::from_secs(120)),
            None,
        );
        let ids = (first.id, second.id);
        view.queue = vec![first];
        view.queue_len = 1;
        let rows = rows_json(&view);
        assert_eq!(
            rows.as_array().map(Vec::len),
            Some(2),
            "one queued track leaves no jump menu"
        );

        view.queue.push(second);
        view.queue_len = 2;
        let rows = rows_json(&view);
        assert_eq!(rows.as_array().map(Vec::len), Some(3));
        let menu = &rows[0]["components"][0];
        assert_eq!(menu["custom_id"], "panel:jump");
        assert_eq!(menu["options"].as_array().map(Vec::len), Some(2));
        assert_eq!(menu["options"][0]["label"], "1. Next");
        assert_eq!(menu["options"][0]["value"], ids.0.to_string());
        assert_eq!(menu["options"][1]["value"], ids.1.to_string());
    }

    #[test]
    fn a_refused_track_says_it_is_being_waited_for() {
        let mut view = sample(Some(current(Some("dQw4w9WgXcQ"))), true);
        view.loading = true;
        view.retrying = true;
        let embed = embed_json(&view);
        assert_eq!(embed["author"]["name"], "Waiting for YouTube");
        assert_eq!(embed["footer"]["text"], super::RETRYING);

        // An answer to a button press still gets its moment.
        view.flash = Some(super::Flash {
            text: "Skipped".to_owned(),
            until: Instant::now() + Duration::from_secs(5),
        });
        assert_eq!(embed_json(&view)["footer"]["text"], "Skipped");

        // Once the retries are used up, only play is left.
        view.retrying = false;
        assert_eq!(embed_json(&view)["author"]["name"], "Stopped");
    }

    #[test]
    fn flash_takes_the_footer_and_leaves_the_description_alone() {
        let mut view = sample(Some(current(None)), false);
        view.looping = true;
        let before = embed_json(&view);
        assert!(before.get("footer").is_none());

        view.flash = Some(super::Flash {
            text: "Added to queue · Hana ni Natte".to_owned(),
            until: std::time::Instant::now() + Duration::from_secs(5),
        });
        let after = embed_json(&view);
        assert_eq!(after["footer"]["text"], "Added to queue · Hana ni Natte");
        assert_eq!(after["description"], before["description"]);

        let mut idle = sample(None, false);
        idle.flash = view.flash.clone();
        assert_eq!(
            embed_json(&idle)["footer"]["text"],
            "Added to queue · Hana ni Natte"
        );
    }

    #[test]
    fn titles_are_trimmed_on_a_word_boundary() {
        let title = "a very long title ".repeat(20);
        let short = super::truncate(&title, 40);
        assert!(short.chars().count() <= 40);
        assert!(short.ends_with('…'));
        assert_eq!(super::truncate("short", 40), "short");
    }

    #[test]
    fn channel_names_are_sanitised() {
        assert_eq!(super::sanitize_name("Music Requests"), "music-requests");
        assert_eq!(super::sanitize_name("  ᛕ  "), "music");
        assert_eq!(super::sanitize_name("a__b"), "a-b");
    }

    fn action_kind(custom_id: &str, value: &str) -> Option<super::Action> {
        action_for(
            custom_id,
            &ComponentInteractionDataKind::StringSelect {
                values: vec![value.to_owned()],
            },
        )
    }

    #[test]
    #[ignore = "prints a human-readable preview of the three panel states"]
    fn preview() {
        let cases = [
            ("idle", sample(None, false)),
            ("playing", sample(Some(current(Some("dQw4w9WgXcQ"))), false)),
            ("paused", sample(Some(current(Some("dQw4w9WgXcQ"))), true)),
        ];
        for (label, view) in cases {
            let (embed, rows) = render(&view, Kind::Dedicated);
            let embed = serde_json::to_value(&embed).expect("embed");
            println!("\n=== {label} ===");
            println!(
                "author:      {}",
                embed["author"]["name"].as_str().unwrap_or("")
            );
            println!("title:       {}", embed["title"].as_str().unwrap_or(""));
            println!("description:");
            println!("{}", embed["description"].as_str().unwrap_or(""));
            if let Some(fields) = embed["fields"].as_array() {
                for field in fields {
                    println!("field `{}`:", field["name"].as_str().unwrap_or(""));
                    println!("{}", field["value"].as_str().unwrap_or(""));
                }
            }
            println!(
                "footer:      {}",
                embed["footer"]["text"].as_str().unwrap_or("")
            );
            let rows = serde_json::to_value(&rows).expect("components");
            println!("components:  {rows}");
        }
    }

    #[test]
    fn no_decorative_glyphs_in_the_text() {
        // The idle card carries no author line.
        let idle = embed_json(&sample(None, false));
        assert!(idle.get("author").is_none());

        let mut playing = sample(Some(current(None)), false);
        playing.looping = true;
        playing.autoplay = true;
        assert_eq!(embed_json(&playing)["author"]["name"], "Now Playing");
        let paused = embed_json(&sample(Some(current(None)), true));
        assert_eq!(paused["author"]["name"], "Paused");

        // Nothing outside plain letters, digits and the few marks the layout uses.
        let rendered = serde_json::to_string(&embed_json(&playing)).expect("json")
            + &serde_json::to_string(&rows_json(&playing)).expect("json");
        for character in rendered.chars() {
            assert!(
                character.is_ascii() || matches!(character, '·' | '…' | FILLED | super::EMPTY),
                "unexpected {character:?}"
            );
        }
    }

    #[test]
    fn jump_and_autoplay_actions_parse() {
        assert!(matches!(
            action_kind("panel:jump", "3"),
            Some(super::Action::Jump(3))
        ));
        assert!(matches!(
            action_kind("panel:autoplay", "0"),
            Some(super::Action::Autoplay)
        ));

        assert!(action_kind("panel:jump", "loud").is_none());
        assert!(action_kind("panel:nonsense", "1").is_none());
    }

    #[test]
    fn modes_show_on_their_buttons_not_in_the_footer() {
        let mut view = sample(Some(current(None)), false);
        view.autoplay = true;
        view.looping = true;
        assert!(embed_json(&view).get("footer").is_none());
    }

    #[test]
    fn active_modes_light_up() {
        let mut view = sample(Some(current(None)), false);
        view.autoplay = true;
        let rows = rows_json(&view);
        // Primary (1) when enabled, Secondary (2) when off.
        assert_eq!(rows[1]["components"][1]["style"], serde_json::json!(1));
        assert_eq!(rows[1]["components"][0]["style"], serde_json::json!(2));
        view.looping = true;
        assert_eq!(
            rows_json(&view)[1]["components"][0]["style"],
            serde_json::json!(1)
        );
    }

    #[test]
    fn floating_player_waits_for_quiet_and_keeps_its_gap() {
        let start = Instant::now();
        let long_ago = start;
        let later = start + MIN_BUMP_GAP + Duration::from_secs(1);

        assert!(
            !bump_due(None, long_ago, later),
            "nothing was posted under it"
        );
        let due = later + Duration::from_secs(2);
        assert!(!bump_due(Some(due), long_ago, later), "chat is still going");
        assert!(bump_due(Some(due), long_ago, due));
        assert!(
            !bump_due(Some(due), due - Duration::from_secs(1), due),
            "it moved a moment ago"
        );
    }

    #[test]
    fn only_other_messages_push_the_player_up() {
        let player = MessageId::new(10);
        assert!(!pushes_player_up(player, player, true, true));
        assert!(
            !pushes_player_up(player, MessageId::new(9), true, false),
            "the answer above it"
        );
        assert!(
            !pushes_player_up(player, MessageId::new(11), true, true),
            "a fresh player"
        );
        assert!(
            pushes_player_up(player, MessageId::new(11), true, false),
            "an answer"
        );
        assert!(pushes_player_up(player, MessageId::new(11), false, false));
        assert!(
            pushes_player_up(player, MessageId::new(11), false, true),
            "another bot's buttons"
        );
    }

    #[test]
    fn cover_follows_the_shape_of_the_video() {
        assert!(super::cover("a", Some(true)).ends_with("/a/hq720.jpg"));
        assert!(super::cover("a", None).ends_with("/a/hq720.jpg"));
        assert!(super::cover("a", Some(false)).ends_with("/a/hqdefault.jpg"));
    }

    #[test]
    fn unknown_message_matches_only_404_or_10008() {
        assert!(super::is_unknown_message_status(404, 0));
        assert!(super::is_unknown_message_status(400, 10008));
        assert!(super::is_unknown_message_status(404, 10008));
        assert!(!super::is_unknown_message_status(500, 0));
        assert!(!super::is_unknown_message_status(429, 0));
        assert!(!super::is_unknown_message_status(403, 50013));
        assert!(!super::is_unknown_message(&serenity::Error::Other(
            "transient"
        )));
    }

    #[tokio::test]
    async fn repost_marks_panel_broken_and_forget_guild_clears_state() {
        use serenity::all::{ChannelId, GuildId};

        let guild_id = GuildId::new(987_654_321);
        let channel_id = ChannelId::new(123);
        let message_id = MessageId::new(456);
        let panel = super::register(guild_id, channel_id, message_id);
        super::FLOATING.insert(
            guild_id,
            super::new_panel(Kind::Floating, channel_id, message_id),
        );
        super::NOTES.insert(guild_id, (channel_id, message_id));
        super::FLASHES.insert(
            guild_id,
            super::Flash {
                text: "hi".to_owned(),
                until: Instant::now() + Duration::from_secs(5),
            },
        );

        assert!(!panel.inner.lock().await.broken);
        super::repost(guild_id).await;
        assert!(panel.inner.lock().await.broken);

        super::forget_guild(guild_id).await;
        assert!(!super::PANELS.contains_key(&guild_id));
        assert!(!super::FLOATING.contains_key(&guild_id));
        assert!(!super::NOTES.contains_key(&guild_id));
        assert!(!super::FLASHES.contains_key(&guild_id));
    }
}
