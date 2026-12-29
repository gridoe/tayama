//! Saved playlists, persisted as one small JSON file next to the settings.
//!
//! Playlists are per guild and hold YouTube video ids only, so playing one back
//! needs no search. The file is rewritten whole on every change, with the same
//! temporary-file + rename trick the settings use.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serenity::all::GuildId;
use tokio::sync::Mutex;

/// How many playlists one guild may keep.
pub const MAX_PLAYLISTS: usize = 50;
/// How many tracks one playlist may hold.
pub const MAX_SAVED_TRACKS: usize = 200;
/// Longest playlist name, in characters.
pub const MAX_NAME_LEN: usize = 50;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    guilds: HashMap<String, HashMap<String, Playlist>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Playlist {
    pub name: String,
    #[serde(default)]
    pub tracks: Vec<SavedTrack>,
}

/// One saved track: a YouTube video id plus the metadata the panel needs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedTrack {
    pub video_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
}

pub struct Summary {
    pub name: String,
    pub tracks: usize,
}

pub struct SaveOutcome {
    pub name: String,
    pub tracks: usize,
    pub created: bool,
    /// Tracks dropped because the playlist would exceed [`MAX_SAVED_TRACKS`].
    pub dropped: usize,
}

pub struct AddOutcome {
    pub name: String,
    pub added: usize,
    pub total: usize,
    /// Tracks dropped because the playlist was already full.
    pub dropped: usize,
}

/// The parsed file, read once. One process is the only writer.
static STATE: LazyLock<Mutex<Option<Store>>> = LazyLock::new(|| Mutex::new(None));

/// Tests point the loader at a scratch file instead of the real data dir.
#[cfg(test)]
static TEST_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.lock().expect("test path").clone() {
        return path;
    }
    let dir = std::env::var("TAYAMA_DATA_DIR").unwrap_or_else(|_| "/opt/tayama/data".to_owned());
    PathBuf::from(dir).join("playlists.json")
}

#[cfg(test)]
fn set_test_path(path: Option<PathBuf>) {
    *TEST_PATH.lock().expect("test path") = path;
}

#[cfg(test)]
async fn forget_cache() {
    *STATE.lock().await = None;
}

fn load() -> Store {
    let file_path = path();
    match std::fs::read_to_string(&file_path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(store) => store,
            Err(err) => {
                tracing::error!(
                    path = ?file_path,
                    error = %err,
                    "corrupt playlists file; preserving backup and starting with defaults"
                );
                preserve_corrupt(&file_path);
                Store::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Store::default(),
        Err(err) => {
            tracing::error!(
                path = ?file_path,
                error = %err,
                "could not read playlists file; preserving backup and starting with defaults"
            );
            preserve_corrupt(&file_path);
            Store::default()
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
            "could not preserve corrupt playlists file"
        );
    }
}

fn save_store(store: &Store) -> Result<()> {
    use std::io::Write;

    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("cannot create {parent:?}"))?;
    }
    let temporary = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(store)?;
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

/// Trim, collapse runs of whitespace and cap the length; keeps the case.
fn collapse(name: &str) -> String {
    let mut clean = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() > MAX_NAME_LEN {
        clean = clean.chars().take(MAX_NAME_LEN).collect();
    }
    clean
}

/// The lookup key: lowercased, so `Chill` and `chill` are the same playlist.
pub fn key(name: &str) -> Option<String> {
    let clean = collapse(name);
    (!clean.is_empty()).then(|| clean.to_lowercase())
}

/// The spelling stored and shown. `None` when the name is only whitespace.
pub fn display_name(name: &str) -> Option<String> {
    let clean = collapse(name);
    (!clean.is_empty()).then_some(clean)
}

fn upsert(
    store: &mut Store,
    guild_id: GuildId,
    name: &str,
    tracks: Vec<SavedTrack>,
) -> Result<SaveOutcome, String> {
    let Some(key) = key(name) else {
        return Err("Playlist names can't be empty.".to_owned());
    };
    let display = display_name(name).unwrap_or_default();
    let guild = store.guilds.entry(guild_id.get().to_string()).or_default();
    let created = !guild.contains_key(&key);
    if created && guild.len() >= MAX_PLAYLISTS {
        return Err(format!(
            "You already have {MAX_PLAYLISTS} playlists; delete one first."
        ));
    }

    let dropped = tracks.len().saturating_sub(MAX_SAVED_TRACKS);
    let tracks: Vec<SavedTrack> = tracks.into_iter().take(MAX_SAVED_TRACKS).collect();
    let entry = guild.entry(key).or_insert_with(|| Playlist {
        name: display,
        tracks: Vec::new(),
    });
    entry.tracks = tracks;
    Ok(SaveOutcome {
        name: entry.name.clone(),
        tracks: entry.tracks.len(),
        created,
        dropped,
    })
}

fn append(
    store: &mut Store,
    guild_id: GuildId,
    name: &str,
    tracks: Vec<SavedTrack>,
) -> Result<AddOutcome, String> {
    let Some(key) = key(name) else {
        return Err("Playlist names can't be empty.".to_owned());
    };
    let display = display_name(name).unwrap_or_default();
    let guild = store.guilds.entry(guild_id.get().to_string()).or_default();
    let created = !guild.contains_key(&key);
    if created && guild.len() >= MAX_PLAYLISTS {
        return Err(format!(
            "You already have {MAX_PLAYLISTS} playlists; delete one first."
        ));
    }

    let entry = guild.entry(key).or_insert_with(|| Playlist {
        name: display,
        tracks: Vec::new(),
    });
    let room = MAX_SAVED_TRACKS.saturating_sub(entry.tracks.len());
    let added = tracks.len().min(room);
    let dropped = tracks.len() - added;
    entry.tracks.extend(tracks.into_iter().take(added));
    Ok(AddOutcome {
        name: entry.name.clone(),
        added,
        total: entry.tracks.len(),
        dropped,
    })
}

fn find<'a>(store: &'a Store, guild_id: GuildId, name: &str) -> Option<&'a Playlist> {
    let key = key(name)?;
    store.guilds.get(&guild_id.get().to_string())?.get(&key)
}

fn remove(store: &mut Store, guild_id: GuildId, name: &str) -> bool {
    let Some(key) = key(name) else {
        return false;
    };
    let Some(guild) = store.guilds.get_mut(&guild_id.get().to_string()) else {
        return false;
    };
    guild.remove(&key).is_some()
}

fn summaries(store: &Store, guild_id: GuildId) -> Vec<Summary> {
    let mut list: Vec<Summary> = store
        .guilds
        .get(&guild_id.get().to_string())
        .map(|guild| {
            guild
                .values()
                .map(|playlist| Summary {
                    name: playlist.name.clone(),
                    tracks: playlist.tracks.len(),
                })
                .collect()
        })
        .unwrap_or_default();
    list.sort_by_key(|summary| summary.name.to_lowercase());
    list
}

/// Replace (or create) a playlist with `tracks`.
pub async fn save(
    guild_id: GuildId,
    name: &str,
    tracks: Vec<SavedTrack>,
) -> Result<SaveOutcome, String> {
    let mut state = STATE.lock().await;
    let mut store = state.get_or_insert_with(load).clone();
    let outcome = upsert(&mut store, guild_id, name, tracks)?;
    save_store(&store).map_err(|err| crate::actions::failure("save the playlist", err))?;
    *state = Some(store);
    Ok(outcome)
}

/// Append tracks to a playlist, creating it when missing.
pub async fn add(
    guild_id: GuildId,
    name: &str,
    tracks: Vec<SavedTrack>,
) -> Result<AddOutcome, String> {
    let mut state = STATE.lock().await;
    let mut store = state.get_or_insert_with(load).clone();
    let outcome = append(&mut store, guild_id, name, tracks)?;
    save_store(&store).map_err(|err| crate::actions::failure("save the playlist", err))?;
    *state = Some(store);
    Ok(outcome)
}

pub async fn get(guild_id: GuildId, name: &str) -> Option<Playlist> {
    let mut state = STATE.lock().await;
    let store = state.get_or_insert_with(load);
    find(store, guild_id, name).cloned()
}

pub async fn list(guild_id: GuildId) -> Vec<Summary> {
    let mut state = STATE.lock().await;
    let store = state.get_or_insert_with(load);
    summaries(store, guild_id)
}

pub async fn delete(guild_id: GuildId, name: &str) -> Result<bool, String> {
    let mut state = STATE.lock().await;
    let mut store = state.get_or_insert_with(load).clone();
    let removed = remove(&mut store, guild_id, name);
    if removed {
        save_store(&store).map_err(|err| crate::actions::failure("delete the playlist", err))?;
        *state = Some(store);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PLAYLISTS, MAX_SAVED_TRACKS, Playlist, SavedTrack, Store, append, display_name, find,
        key, remove, summaries, upsert,
    };
    use serenity::all::GuildId;

    fn track(id: &str) -> SavedTrack {
        SavedTrack {
            video_id: id.to_owned(),
            title: format!("Title {id}"),
            artist: Some("Artist".to_owned()),
            duration: Some(200),
        }
    }

    fn tracks(count: usize) -> Vec<SavedTrack> {
        (0..count)
            .map(|index| track(&format!("id{index}")))
            .collect()
    }

    #[test]
    fn names_are_normalised() {
        assert_eq!(key("  Chill   Vibes ").as_deref(), Some("chill vibes"));
        assert_eq!(
            display_name("  Chill   Vibes ").as_deref(),
            Some("Chill Vibes")
        );
        assert_eq!(key("   "), None);
        assert_eq!(display_name(""), None);
        let long = "a".repeat(80);
        assert_eq!(key(&long).map(|name| name.chars().count()), Some(50));
    }

    #[test]
    fn save_creates_then_replaces() {
        let guild = GuildId::new(7001);
        let mut store = Store::default();

        let created = upsert(&mut store, guild, "Chill", tracks(3)).expect("save");
        assert!(created.created);
        assert_eq!(created.tracks, 3);

        let updated = upsert(&mut store, guild, "chill", tracks(2)).expect("update");
        assert!(!updated.created, "case-insensitive name must update");
        assert_eq!(updated.tracks, 2);
        assert_eq!(updated.name, "Chill", "the stored spelling is kept");

        let found = find(&store, guild, "CHILL").expect("found");
        assert_eq!(found.tracks.len(), 2);
        assert!(find(&store, guild, "missing").is_none());
    }

    #[test]
    fn append_reports_the_room_left() {
        let guild = GuildId::new(7002);
        let mut store = Store::default();
        upsert(&mut store, guild, "Chill", tracks(MAX_SAVED_TRACKS - 2)).expect("save");

        let outcome = append(&mut store, guild, "Chill", tracks(5)).expect("append");
        assert_eq!(outcome.added, 2);
        assert_eq!(outcome.dropped, 3);
        assert_eq!(outcome.total, MAX_SAVED_TRACKS);
    }

    #[test]
    fn caps_are_enforced() {
        let guild = GuildId::new(7003);
        let mut store = Store::default();

        let outcome = upsert(&mut store, guild, "Big", tracks(MAX_SAVED_TRACKS + 4)).expect("save");
        assert_eq!(outcome.tracks, MAX_SAVED_TRACKS);
        assert_eq!(outcome.dropped, 4);

        for index in 0..MAX_PLAYLISTS - 1 {
            upsert(&mut store, guild, &format!("list {index}"), tracks(1)).expect("save");
        }
        // Replacing an existing playlist still works at the cap.
        assert!(upsert(&mut store, guild, "list 0", tracks(1)).is_ok());
        // A new one does not.
        assert!(upsert(&mut store, guild, "one too many", tracks(1)).is_err());
        assert!(append(&mut store, guild, "one too many", tracks(1)).is_err());
    }

    #[test]
    fn delete_and_list() {
        let guild = GuildId::new(7004);
        let other = GuildId::new(7005);
        let mut store = Store::default();
        upsert(&mut store, guild, "beta", tracks(2)).expect("save");
        upsert(&mut store, guild, "Alpha", tracks(1)).expect("save");
        upsert(&mut store, other, "elsewhere", tracks(1)).expect("save");

        let names: Vec<String> = summaries(&store, guild)
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(names, ["Alpha", "beta"]);
        assert_eq!(summaries(&store, other).len(), 1);

        assert!(remove(&mut store, guild, "ALPHA"));
        assert!(!remove(&mut store, guild, "ALPHA"));
        assert_eq!(summaries(&store, guild).len(), 1);
    }

    /// The tests below swap the global data path, so they must not overlap.
    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn cache_serves_reads_until_it_is_forgotten() {
        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-playlists-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        super::set_test_path(Some(dir.join("playlists.json")));
        super::forget_cache().await;

        let guild = GuildId::new(5151);
        super::save(guild, "Cache", vec![track("a")])
            .await
            .expect("the playlist must save");

        // Change the file behind the cache's back: reads must not notice.
        let mut on_disk = super::load();
        on_disk
            .guilds
            .get_mut("5151")
            .expect("guild entry")
            .get_mut("cache")
            .expect("playlist entry")
            .tracks
            .push(track("b"));
        super::save_store(&on_disk).expect("the file must rewrite");
        assert_eq!(
            super::get(guild, "Cache")
                .await
                .expect("cached")
                .tracks
                .len(),
            1
        );

        super::forget_cache().await;
        assert_eq!(
            super::get(guild, "Cache")
                .await
                .expect("reloaded")
                .tracks
                .len(),
            2
        );

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_format_round_trips() {
        let guild = GuildId::new(7006);
        let mut store = Store::default();
        upsert(&mut store, guild, "Chill", tracks(1)).expect("save");

        let json = serde_json::to_string(&store).expect("serialise");
        let back: Store = serde_json::from_str(&json).expect("parse");
        let playlist: &Playlist = find(&back, guild, "chill").expect("found");
        assert_eq!(playlist.name, "Chill");
        assert_eq!(playlist.tracks[0].video_id, "id0");
        assert_eq!(playlist.tracks[0].duration, Some(200));
    }

    #[tokio::test]
    async fn corrupt_file_is_preserved_before_falling_back_to_defaults() {
        let _guard = TEST_LOCK.lock().await;
        let dir =
            std::env::temp_dir().join(format!("tayama-playlists-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file = dir.join("playlists.json");
        std::fs::write(&file, "{ not valid json").expect("write corrupt playlists");
        super::set_test_path(Some(file.clone()));
        super::forget_cache().await;

        let loaded = super::load();
        assert!(loaded.guilds.is_empty());
        let backup = dir.join("playlists.json.corrupt");
        assert_eq!(
            std::fs::read_to_string(&backup).expect("corrupt backup must exist"),
            "{ not valid json"
        );

        super::set_test_path(None);
        super::forget_cache().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
