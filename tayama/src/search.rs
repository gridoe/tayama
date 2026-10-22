//! YouTube Music lookups.
//!
//! The Innertube calls live in [`crate::ytmusic`]; this module is the name the
//! rest of the bot uses, so callers stayed put when `ytmapi-rs` was replaced.

pub use crate::ytmusic::{Playlist, SongHit, match_tracks, playlist, related, search_songs};
