//! Per-guild settings, persisted as one small JSON file.
//!
//! Writes go to a temporary file and are renamed into place, so a crash mid
//! write cannot leave a half-written settings file behind.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serenity::all::{ChannelId, GuildId, MessageId, RoleId};
use tokio::sync::Mutex;

/// How many related tracks one autoplay refill queues unless a server chose.
pub const AUTOPLAY_BATCH_DEFAULT: usize = 50;
/// Most tracks one refill will queue.
pub const AUTOPLAY_BATCH_MAX: usize = 50;
/// How many recently played tracks autoplay avoids repeating by default.
pub const AUTOPLAY_GUARD_DEFAULT: usize = 50;
/// Most played tracks the repeat guard can remember; also the history's size.
pub const AUTOPLAY_GUARD_MAX: usize = 100;
/// How many tracks a pasted playlist link queues unless a server chose.
pub const PLAYLIST_LIMIT_DEFAULT: usize = 500;
/// Most tracks a pasted playlist link may queue.
pub const PLAYLIST_LIMIT_MAX: usize = 2000;
/// Longest fade in or out, in seconds.
pub const FADE_MAX: u64 = 10;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub guilds: HashMap<String, GuildSettings>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GuildSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_message: Option<String>,
    /// Whether a jump from the panel drops the tracks it skips over (the
    /// historic behaviour, so it is also the default).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub jump_skips: bool,
    /// Voice channel to rejoin on start. Present means "stay in voice" is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stay_channel: Option<String>,
    /// Role allowed to control playback; absent means everyone the bot allows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dj_role: Option<String>,
    /// Whether the DJ role is enforced. `None` means "on when a role is set",
    /// which is how the bot behaved before the toggle existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dj_mode: Option<bool>,
    /// Whether the queue continues with the YouTube Music radio when it runs
    /// dry. Off by default, and stored so a restart keeps the panel's choice.
    #[serde(default, skip_serializing_if = "is_false")]
    pub autoplay: bool,
    /// How many related tracks one autoplay refill queues.
    #[serde(
        default = "default_autoplay_batch",
        skip_serializing_if = "is_default_autoplay_batch"
    )]
    pub autoplay_batch: usize,
    /// How many of the most recently played tracks autoplay refuses to repeat.
    #[serde(
        default = "default_autoplay_guard",
        skip_serializing_if = "is_default_autoplay_guard"
    )]
    pub autoplay_guard: usize,
    /// How many tracks a pasted playlist link queues at most.
    #[serde(
        default = "default_playlist_limit",
        skip_serializing_if = "is_default_playlist_limit"
    )]
    pub playlist_limit: usize,
    /// Seconds each track fades in at its start and out before its end; 0,
    /// the default, plays tracks at full volume from the first frame.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fade_seconds: u64,
    /// The floating player posted outside the panel channel, so a restart can
    /// remove it: the queue it showed does not survive one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating_message: Option<String>,
    /// The one public answer kept above the floating player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_message: Option<String>,
}

impl Default for GuildSettings {
    fn default() -> Self {
        Self {
            request_channel: None,
            panel_channel: None,
            panel_message: None,
            jump_skips: true,
            stay_channel: None,
            dj_role: None,
            dj_mode: None,
            autoplay: false,
            autoplay_batch: AUTOPLAY_BATCH_DEFAULT,
            autoplay_guard: AUTOPLAY_GUARD_DEFAULT,
            playlist_limit: PLAYLIST_LIMIT_DEFAULT,
            fade_seconds: 0,
            floating_channel: None,
            floating_message: None,
            note_channel: None,
            note_message: None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn default_autoplay_batch() -> usize {
    AUTOPLAY_BATCH_DEFAULT
}

fn is_default_autoplay_batch(value: &usize) -> bool {
    *value == AUTOPLAY_BATCH_DEFAULT
}

fn default_autoplay_guard() -> usize {
    AUTOPLAY_GUARD_DEFAULT
}

fn is_default_autoplay_guard(value: &usize) -> bool {
    *value == AUTOPLAY_GUARD_DEFAULT
}

fn default_playlist_limit() -> usize {
    PLAYLIST_LIMIT_DEFAULT
}

fn is_default_playlist_limit(value: &usize) -> bool {
    *value == PLAYLIST_LIMIT_DEFAULT
}

/// The parsed file, read once. One process is the only writer, so the cache
/// cannot go stale except through [`forget_cache`] (tests).
static STATE: LazyLock<Mutex<Option<Settings>>> = LazyLock::new(|| Mutex::new(None));

/// Tests point the loader at a scratch file instead of the real data dir.
#[cfg(test)]
static TEST_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.lock().expect("test path").clone() {
        return path;
    }
    data_dir().join("settings.json")
}

/// The folder everything the bot keeps lives in.
pub fn data_dir() -> PathBuf {
    std::env::var_os("TAYAMA_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("data"), PathBuf::from)
}

#[cfg(test)]
fn set_test_path(path: Option<PathBuf>) {
    *TEST_PATH.lock().expect("test path") = path;
}

#[cfg(test)]
async fn forget_cache() {
    *STATE.lock().await = None;
}

fn load() -> Settings {
    let file_path = path();
    match std::fs::read_to_string(&file_path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(settings) => settings,
            Err(err) => {
                tracing::error!(
                    path = ?file_path,
                    error = %err,
                    "corrupt settings file; preserving backup and starting with defaults"
                );
                preserve_corrupt(&file_path);
                Settings::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(err) => {
            tracing::error!(
                path = ?file_path,
                error = %err,
                "could not read settings file; preserving backup and starting with defaults"
            );
            preserve_corrupt(&file_path);
            Settings::default()
        }
    }
}

fn preserve_corrupt(file_path: &std::path::Path) {
    let mut backup = file_path.as_os_str().to_os_string();
    backup.push(".corrupt");
    let backup = PathBuf::from(backup);
    if let Err(err) = std::fs::copy(file_path, &backup) {
        tracing::error!(
            path = ?file_path,
            backup = ?backup,
            error = %err,
            "could not preserve corrupt settings file"
        );
    }
}

fn save(settings: &Settings) -> Result<()> {
    use std::io::Write;

    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("cannot create {parent:?}"))?;
    }
    let temporary = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(settings)?;
    let mut file = std::fs::File::create(&temporary)
        .with_context(|| format!("cannot create {temporary:?}"))?;
    file.write_all(&json)
        .with_context(|| format!("cannot write {temporary:?}"))?;
    file.sync_all()
        .with_context(|| format!("cannot sync {temporary:?}"))?;
    drop(file);
    std::fs::rename(&temporary, &path).with_context(|| format!("cannot replace {path:?}"))?;
    Ok(())
}

fn parse_channel(value: Option<&String>) -> Option<ChannelId> {
    value
        .and_then(|value| value.parse::<u64>().ok())
        .map(ChannelId::new)
}

pub async fn request_channel(guild_id: GuildId) -> Option<ChannelId> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    let guild = settings.guilds.get(&guild_id.get().to_string())?;
    parse_channel(guild.request_channel.as_ref())
}

pub async fn set_request_channel(guild_id: GuildId, channel: Option<ChannelId>) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.request_channel = channel.map(|id| id.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Whether a panel jump drops the tracks it skips over (default: yes).
pub async fn jump_skips(guild_id: GuildId) -> bool {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .is_none_or(|guild| guild.jump_skips)
}

pub async fn set_jump_skips(guild_id: GuildId, skips: bool) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.jump_skips = skips;
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// The voice channel `/stay` keeps the bot in, if stay mode is on.
pub async fn stay_channel(guild_id: GuildId) -> Option<ChannelId> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .and_then(|guild| parse_channel(guild.stay_channel.as_ref()))
}

pub async fn set_stay_channel(guild_id: GuildId, channel: Option<ChannelId>) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.stay_channel = channel.map(|id| id.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Every guild with stay mode on, for the rejoin on startup.
pub async fn stay_channels() -> Vec<(GuildId, ChannelId)> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .iter()
        .filter_map(|(guild, entry)| {
            let guild_id = guild.parse::<u64>().ok().map(GuildId::new)?;
            let channel = parse_channel(entry.stay_channel.as_ref())?;
            Some((guild_id, channel))
        })
        .collect()
}

pub async fn dj_role(guild_id: GuildId) -> Option<RoleId> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .and_then(|guild| guild.dj_role.as_ref())
        .and_then(|role| parse_role(role))
}

pub async fn set_dj_role(guild_id: GuildId, role: Option<RoleId>) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.dj_role = role.map(|id| id.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Whether DJ mode is currently enforced.
pub async fn dj_mode(guild_id: GuildId) -> bool {
    dj_enforced(guild_id).await.is_some()
}

pub async fn set_dj_mode(guild_id: GuildId, enabled: bool) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.dj_mode = Some(enabled);
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Whether autoplay is on for this guild.
pub async fn autoplay(guild_id: GuildId) -> bool {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .is_some_and(|guild| guild.autoplay)
}

pub async fn set_autoplay(guild_id: GuildId, enabled: bool) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.autoplay = enabled;
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// How many related tracks one autoplay refill queues (25 unless changed).
pub async fn autoplay_batch(guild_id: GuildId) -> usize {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .map_or(AUTOPLAY_BATCH_DEFAULT, |guild| {
            guild.autoplay_batch.clamp(1, AUTOPLAY_BATCH_MAX)
        })
}

pub async fn set_autoplay_batch(guild_id: GuildId, count: usize) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.autoplay_batch = count.clamp(1, AUTOPLAY_BATCH_MAX);
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// How many of the most recently played tracks autoplay refuses to repeat
/// (50 unless changed).
pub async fn autoplay_guard(guild_id: GuildId) -> usize {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .map_or(AUTOPLAY_GUARD_DEFAULT, |guild| {
            guild.autoplay_guard.min(AUTOPLAY_GUARD_MAX)
        })
}

pub async fn set_autoplay_guard(guild_id: GuildId, window: usize) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.autoplay_guard = window.min(AUTOPLAY_GUARD_MAX);
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// How many tracks a pasted playlist link queues at most (500 unless changed).
pub async fn playlist_limit(guild_id: GuildId) -> usize {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .map_or(PLAYLIST_LIMIT_DEFAULT, |guild| {
            guild.playlist_limit.clamp(1, PLAYLIST_LIMIT_MAX)
        })
}

pub async fn set_playlist_limit(guild_id: GuildId, limit: usize) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.playlist_limit = limit.clamp(1, PLAYLIST_LIMIT_MAX);
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// How long each track fades in and out (off unless changed).
pub async fn fade(guild_id: GuildId) -> std::time::Duration {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    let seconds = settings
        .guilds
        .get(&guild_id.get().to_string())
        .map_or(0, |guild| guild.fade_seconds.min(FADE_MAX));
    std::time::Duration::from_secs(seconds)
}

pub async fn set_fade(guild_id: GuildId, seconds: u64) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.fade_seconds = seconds.min(FADE_MAX);
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// The role that should gate playback right now, if any.
pub async fn dj_enforced(guild_id: GuildId) -> Option<RoleId> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    let guild = settings.guilds.get(&guild_id.get().to_string())?;
    let role = guild.dj_role.as_ref().and_then(|role| parse_role(role));
    enforced(role, guild.dj_mode)
}

fn parse_role(value: &str) -> Option<RoleId> {
    value.parse::<u64>().ok().map(RoleId::new)
}

/// A stored role alone means "on" (the behaviour before `/djmode`); an explicit
/// mode wins otherwise.
fn enforced(role: Option<RoleId>, mode: Option<bool>) -> Option<RoleId> {
    match (role, mode) {
        (Some(_), Some(false)) => None,
        (Some(role), _) => Some(role),
        (None, _) => None,
    }
}

/// The pinned panel message for a guild, if one was deployed.
pub async fn panel(guild_id: GuildId) -> Option<(ChannelId, MessageId)> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    let guild = settings.guilds.get(&guild_id.get().to_string())?;
    let channel = parse_channel(guild.panel_channel.as_ref())?;
    let message = guild
        .panel_message
        .as_ref()?
        .parse::<u64>()
        .ok()
        .map(MessageId::new)?;
    Some((channel, message))
}

/// Every guild that has a deployed panel.
pub async fn panels() -> Vec<(GuildId, ChannelId, MessageId)> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .iter()
        .filter_map(|(guild, entry)| {
            let guild_id = guild.parse::<u64>().ok().map(GuildId::new)?;
            let channel = parse_channel(entry.panel_channel.as_ref())?;
            let message = entry
                .panel_message
                .as_ref()?
                .parse::<u64>()
                .ok()
                .map(MessageId::new)?;
            Some((guild_id, channel, message))
        })
        .collect()
}

/// Record a freshly deployed panel together with the channel it manages.
pub async fn set_setup(guild_id: GuildId, channel: ChannelId, message: MessageId) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.request_channel = Some(channel.get().to_string());
    entry.panel_channel = Some(channel.get().to_string());
    entry.panel_message = Some(message.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Update only the panel message id, after the message was re-posted.
pub async fn set_panel(guild_id: GuildId, channel: ChannelId, message: MessageId) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.request_channel = Some(channel.get().to_string());
    entry.panel_channel = Some(channel.get().to_string());
    entry.panel_message = Some(message.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

pub async fn clear_panel(guild_id: GuildId) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.panel_channel = None;
    entry.panel_message = None;
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Every guild with a floating player left from the previous run.
pub async fn floating_panels() -> Vec<(GuildId, ChannelId, MessageId)> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .iter()
        .filter_map(|(guild, entry)| {
            let guild_id = guild.parse::<u64>().ok().map(GuildId::new)?;
            let channel = parse_channel(entry.floating_channel.as_ref())?;
            let message = entry
                .floating_message
                .as_ref()?
                .parse::<u64>()
                .ok()
                .map(MessageId::new)?;
            Some((guild_id, channel, message))
        })
        .collect()
}

/// Every guild with a public answer left from the previous run.
pub async fn floating_notes() -> Vec<(GuildId, ChannelId, MessageId)> {
    let mut state = STATE.lock().await;
    let settings = state.get_or_insert_with(load);
    settings
        .guilds
        .iter()
        .filter_map(|(guild, entry)| {
            let guild_id = guild.parse::<u64>().ok().map(GuildId::new)?;
            let channel = parse_channel(entry.note_channel.as_ref())?;
            let message = entry
                .note_message
                .as_ref()?
                .parse::<u64>()
                .ok()
                .map(MessageId::new)?;
            Some((guild_id, channel, message))
        })
        .collect()
}

pub async fn set_note(guild_id: GuildId, note: Option<(ChannelId, MessageId)>) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.note_channel = note.map(|(channel, _)| channel.get().to_string());
    entry.note_message = note.map(|(_, message)| message.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

pub async fn set_floating(guild_id: GuildId, channel: ChannelId, message: MessageId) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.floating_channel = Some(channel.get().to_string());
    entry.floating_message = Some(message.get().to_string());
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

pub async fn clear_floating(guild_id: GuildId) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    let Some(entry) = settings.guilds.get_mut(&guild_id.get().to_string()) else {
        return Ok(());
    };
    if entry.floating_channel.is_none() && entry.floating_message.is_none() {
        return Ok(());
    }
    entry.floating_channel = None;
    entry.floating_message = None;
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

/// Forget everything `/setup` stored for a guild.
pub async fn clear_setup(guild_id: GuildId) -> Result<()> {
    let mut state = STATE.lock().await;
    let mut settings = state.get_or_insert_with(load).clone();
    if let Some(entry) = settings.guilds.get_mut(&guild_id.get().to_string()) {
        entry.request_channel = None;
        entry.panel_channel = None;
        entry.panel_message = None;
    }
    save(&settings)?;
    *state = Some(settings);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{GuildSettings, Settings};

    /// The tests below swap the global data path, so they must not overlap.
    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn old_settings_files_still_load() {
        let old = r#"{"guilds":{"123":{"request_channel":"456"}}}"#;
        let settings: Settings = serde_json::from_str(old).expect("legacy settings must parse");
        let guild = settings.guilds.get("123").expect("guild entry");
        assert_eq!(guild.request_channel.as_deref(), Some("456"));
        assert!(guild.panel_channel.is_none());
        assert!(guild.panel_message.is_none());
        assert!(guild.jump_skips);
        assert!(guild.stay_channel.is_none());
        assert!(guild.dj_role.is_none());
        assert!(!guild.autoplay);
        assert_eq!(guild.autoplay_batch, super::AUTOPLAY_BATCH_DEFAULT);
        assert_eq!(guild.autoplay_guard, super::AUTOPLAY_GUARD_DEFAULT);
    }

    #[test]
    fn empty_fields_are_not_serialised() {
        let json = serde_json::to_string(&GuildSettings::default()).expect("serialise");
        assert_eq!(json, "{}");
    }

    #[test]
    fn autoplay_numbers_default_and_round_trip() {
        let defaults = GuildSettings::default();
        assert_eq!(defaults.autoplay_batch, super::AUTOPLAY_BATCH_DEFAULT);
        assert_eq!(defaults.autoplay_guard, super::AUTOPLAY_GUARD_DEFAULT);
        // Defaults are left out of the file, as every other default is.
        assert_eq!(serde_json::to_string(&defaults).expect("serialise"), "{}");

        let guild = GuildSettings {
            autoplay_batch: 30,
            autoplay_guard: 40,
            ..GuildSettings::default()
        };
        let json = serde_json::to_string(&guild).expect("serialise");
        assert!(json.contains(r#""autoplay_batch":30"#));
        assert!(json.contains(r#""autoplay_guard":40"#));
        let back: GuildSettings = serde_json::from_str(&json).expect("parse");
        assert_eq!(back.autoplay_batch, 30);
        assert_eq!(back.autoplay_guard, 40);
    }

    #[tokio::test]
    async fn autoplay_numbers_clamp_and_survive_a_restart() {
        use serenity::all::GuildId;

        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-settings-radio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("settings.json")));
        super::forget_cache().await;

        let guild = GuildId::new(4545);
        super::set_autoplay_batch(guild, 99).await.expect("batch");
        super::set_autoplay_guard(guild, 999).await.expect("guard");
        super::forget_cache().await;
        assert_eq!(
            super::autoplay_batch(guild).await,
            super::AUTOPLAY_BATCH_MAX
        );
        assert_eq!(
            super::autoplay_guard(guild).await,
            super::AUTOPLAY_GUARD_MAX
        );

        super::set_autoplay_batch(guild, 0).await.expect("batch");
        super::set_autoplay_guard(guild, 0).await.expect("guard");
        super::forget_cache().await;
        assert_eq!(super::autoplay_batch(guild).await, 1);
        assert_eq!(super::autoplay_guard(guild).await, 0);

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn playlist_limit_defaults_clamps_and_survives_a_restart() {
        use serenity::all::GuildId;

        let _guard = TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "tayama-settings-playlist-limit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("settings.json")));
        super::forget_cache().await;

        let guild = GuildId::new(4747);
        assert_eq!(
            super::playlist_limit(guild).await,
            super::PLAYLIST_LIMIT_DEFAULT
        );
        super::set_playlist_limit(guild, 150).await.expect("limit");
        super::forget_cache().await;
        assert_eq!(super::playlist_limit(guild).await, 150);
        super::set_playlist_limit(guild, 99_999)
            .await
            .expect("clamp high");
        assert_eq!(
            super::playlist_limit(guild).await,
            super::PLAYLIST_LIMIT_MAX
        );
        super::set_playlist_limit(guild, 0)
            .await
            .expect("clamp low");
        assert_eq!(super::playlist_limit(guild).await, 1);

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fade_defaults_off_clamps_and_survives_a_restart() {
        use serenity::all::GuildId;
        use std::time::Duration;

        let _guard = TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("tayama-settings-fade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("settings.json")));
        super::forget_cache().await;

        let guild = GuildId::new(4646);
        assert_eq!(super::fade(guild).await, Duration::ZERO);
        super::set_fade(guild, 3).await.expect("fade");
        super::forget_cache().await;
        assert_eq!(super::fade(guild).await, Duration::from_secs(3));
        super::set_fade(guild, 99).await.expect("fade");
        assert_eq!(
            super::fade(guild).await,
            Duration::from_secs(super::FADE_MAX)
        );

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jump_mode_survives_a_round_trip() {
        let guild = GuildSettings {
            jump_skips: false,
            ..GuildSettings::default()
        };
        let json = serde_json::to_string(&guild).expect("serialise");
        assert_eq!(json, r#"{"jump_skips":false}"#);
        let back: GuildSettings = serde_json::from_str(&json).expect("parse");
        assert!(!back.jump_skips);
    }

    #[test]
    fn dj_mode_follows_the_role_until_it_is_toggled() {
        use serenity::all::RoleId;

        let role = RoleId::new(5);
        assert_eq!(super::enforced(Some(role), None), Some(role));
        assert_eq!(super::enforced(Some(role), Some(true)), Some(role));
        assert_eq!(super::enforced(Some(role), Some(false)), None);
        assert_eq!(super::enforced(None, Some(true)), None);
        assert_eq!(super::enforced(None, Some(false)), None);
    }

    #[test]
    fn voice_settings_round_trip() {
        let guild = GuildSettings {
            stay_channel: Some("9".to_owned()),
            dj_role: Some("8".to_owned()),
            ..GuildSettings::default()
        };
        let json = serde_json::to_string(&guild).expect("serialise");
        assert!(json.contains(r#""stay_channel":"9""#));
        assert!(json.contains(r#""dj_role":"8""#));
        let back: GuildSettings = serde_json::from_str(&json).expect("parse");
        assert_eq!(back.stay_channel.as_deref(), Some("9"));
        assert_eq!(back.dj_role.as_deref(), Some("8"));
        assert!(back.dj_mode.is_none());
    }

    #[tokio::test]
    async fn cache_serves_reads_until_it_is_forgotten() {
        use serenity::all::{ChannelId, GuildId};

        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-settings-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("settings.json")));
        super::forget_cache().await;

        let guild = GuildId::new(4242);
        super::set_request_channel(guild, Some(ChannelId::new(1111)))
            .await
            .expect("the setting must save");

        // Change the file behind the cache's back: reads must not notice.
        let mut on_disk = super::load();
        on_disk
            .guilds
            .get_mut("4242")
            .expect("guild entry")
            .request_channel = Some("2222".to_owned());
        super::save(&on_disk).expect("the file must rewrite");
        assert_eq!(
            super::request_channel(guild).await,
            Some(ChannelId::new(1111))
        );

        super::forget_cache().await;
        assert_eq!(
            super::request_channel(guild).await,
            Some(ChannelId::new(2222))
        );

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn playback_settings_survive_a_restart() {
        use serenity::all::{GuildId, RoleId};

        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-settings-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("settings.json")));
        super::forget_cache().await;

        let guild = GuildId::new(4343);
        super::set_autoplay(guild, true).await.expect("autoplay");
        super::set_jump_skips(guild, false)
            .await
            .expect("jumpsongs");
        super::set_dj_role(guild, Some(RoleId::new(77)))
            .await
            .expect("dj role");
        super::set_dj_mode(guild, true).await.expect("dj mode");

        // A restart forgets the cache and reads the file again.
        super::forget_cache().await;
        assert!(super::autoplay(guild).await);
        assert!(!super::jump_skips(guild).await);
        assert_eq!(super::dj_role(guild).await, Some(RoleId::new(77)));
        assert!(super::dj_mode(guild).await);

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panel_ids_round_trip() {
        let guild = GuildSettings {
            request_channel: Some("1".to_owned()),
            panel_channel: Some("2".to_owned()),
            panel_message: Some("3".to_owned()),
            ..GuildSettings::default()
        };
        let json = serde_json::to_string(&guild).expect("serialise");
        let back: GuildSettings = serde_json::from_str(&json).expect("parse");
        assert_eq!(back.panel_message.as_deref(), Some("3"));
    }

    #[tokio::test]
    async fn floating_player_survives_a_restart_until_cleared() {
        use serenity::all::{ChannelId, GuildId, MessageId};

        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-settings-floating-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("settings.json")));
        super::forget_cache().await;

        let guild = GuildId::new(4444);
        super::set_floating(guild, ChannelId::new(5), MessageId::new(6))
            .await
            .expect("floating player");
        super::forget_cache().await;
        assert_eq!(
            super::floating_panels().await,
            vec![(guild, ChannelId::new(5), MessageId::new(6))]
        );
        assert!(super::panels().await.is_empty());
        super::set_note(guild, Some((ChannelId::new(5), MessageId::new(7))))
            .await
            .expect("note");
        super::forget_cache().await;
        assert_eq!(
            super::floating_notes().await,
            vec![(guild, ChannelId::new(5), MessageId::new(7))]
        );
        super::set_note(guild, None).await.expect("clear note");
        assert!(super::floating_notes().await.is_empty());

        super::clear_floating(guild).await.expect("clear");
        super::forget_cache().await;
        assert!(super::floating_panels().await.is_empty());

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn corrupt_file_is_preserved_before_falling_back_to_defaults() {
        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-settings-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file = dir.join("settings.json");
        std::fs::write(&file, "{ not valid json").expect("write corrupt settings");
        super::set_test_path(Some(file.clone()));
        super::forget_cache().await;

        let loaded = super::load();
        assert!(loaded.guilds.is_empty());
        let backup = dir.join("settings.json.corrupt");
        assert_eq!(
            std::fs::read_to_string(&backup).expect("corrupt backup must exist"),
            "{ not valid json"
        );

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
