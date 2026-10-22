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

#[derive(Default, Serialize, Deserialize)]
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
        }
    }
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// Serialises read-modify-write cycles within this process.
static LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn path() -> PathBuf {
    let dir = std::env::var("TAYAMA_DATA_DIR").unwrap_or_else(|_| "/opt/tayama/data".to_owned());
    PathBuf::from(dir).join("settings.json")
}

fn load() -> Settings {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save(settings: &Settings) -> Result<()> {
    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("cannot create {parent:?}"))?;
    }
    let temporary = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(settings)?;
    std::fs::write(&temporary, json).with_context(|| format!("cannot write {temporary:?}"))?;
    std::fs::rename(&temporary, &path).with_context(|| format!("cannot replace {path:?}"))?;
    Ok(())
}

fn parse_channel(value: Option<&String>) -> Option<ChannelId> {
    value
        .and_then(|value| value.parse::<u64>().ok())
        .map(ChannelId::new)
}

pub async fn request_channel(guild_id: GuildId) -> Option<ChannelId> {
    let _guard = LOCK.lock().await;
    let settings = load();
    let guild = settings.guilds.get(&guild_id.get().to_string())?;
    parse_channel(guild.request_channel.as_ref())
}

pub async fn set_request_channel(guild_id: GuildId, channel: Option<ChannelId>) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.request_channel = channel.map(|id| id.get().to_string());
    save(&settings)
}

/// Whether a panel jump drops the tracks it skips over (default: yes).
pub async fn jump_skips(guild_id: GuildId) -> bool {
    let _guard = LOCK.lock().await;
    let settings = load();
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .is_none_or(|guild| guild.jump_skips)
}

pub async fn set_jump_skips(guild_id: GuildId, skips: bool) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.jump_skips = skips;
    save(&settings)
}

/// The voice channel `/stay` keeps the bot in, if stay mode is on.
pub async fn stay_channel(guild_id: GuildId) -> Option<ChannelId> {
    let _guard = LOCK.lock().await;
    let settings = load();
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .and_then(|guild| parse_channel(guild.stay_channel.as_ref()))
}

pub async fn set_stay_channel(guild_id: GuildId, channel: Option<ChannelId>) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.stay_channel = channel.map(|id| id.get().to_string());
    save(&settings)
}

/// Every guild with stay mode on, for the rejoin on startup.
pub async fn stay_channels() -> Vec<(GuildId, ChannelId)> {
    let _guard = LOCK.lock().await;
    let settings = load();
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
    let _guard = LOCK.lock().await;
    let settings = load();
    settings
        .guilds
        .get(&guild_id.get().to_string())
        .and_then(|guild| guild.dj_role.as_ref())
        .and_then(|role| parse_role(role))
}

pub async fn set_dj_role(guild_id: GuildId, role: Option<RoleId>) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.dj_role = role.map(|id| id.get().to_string());
    save(&settings)
}

/// Whether DJ mode is currently enforced.
pub async fn dj_mode(guild_id: GuildId) -> bool {
    dj_enforced(guild_id).await.is_some()
}

pub async fn set_dj_mode(guild_id: GuildId, enabled: bool) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.dj_mode = Some(enabled);
    save(&settings)
}

/// The role that should gate playback right now, if any.
pub async fn dj_enforced(guild_id: GuildId) -> Option<RoleId> {
    let _guard = LOCK.lock().await;
    let settings = load();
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
    let _guard = LOCK.lock().await;
    let settings = load();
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
    let _guard = LOCK.lock().await;
    let settings = load();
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
pub async fn set_setup(
    guild_id: GuildId,
    channel: ChannelId,
    message: MessageId,
) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.request_channel = Some(channel.get().to_string());
    entry.panel_channel = Some(channel.get().to_string());
    entry.panel_message = Some(message.get().to_string());
    save(&settings)
}

/// Update only the panel message id, after the message was re-posted.
pub async fn set_panel(guild_id: GuildId, channel: ChannelId, message: MessageId) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.request_channel = Some(channel.get().to_string());
    entry.panel_channel = Some(channel.get().to_string());
    entry.panel_message = Some(message.get().to_string());
    save(&settings)
}

pub async fn clear_panel(guild_id: GuildId) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    let entry = settings
        .guilds
        .entry(guild_id.get().to_string())
        .or_default();
    entry.panel_channel = None;
    entry.panel_message = None;
    save(&settings)
}

/// Forget everything `/setup` stored for a guild.
pub async fn clear_setup(guild_id: GuildId) -> Result<()> {
    let _guard = LOCK.lock().await;
    let mut settings = load();
    if let Some(entry) = settings.guilds.get_mut(&guild_id.get().to_string()) {
        entry.request_channel = None;
        entry.panel_channel = None;
        entry.panel_message = None;
    }
    save(&settings)
}

#[cfg(test)]
mod tests {
    use super::{GuildSettings, Settings};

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
    }

    #[test]
    fn empty_fields_are_not_serialised() {
        let json = serde_json::to_string(&GuildSettings::default()).expect("serialise");
        assert_eq!(json, "{}");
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
}
