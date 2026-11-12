//! The panel's button icons, kept as the bot's own application emojis.
//!
//! The PNGs are compiled in (`scripts/icons.sh` draws them). Each emoji's name
//! ends in a fingerprint of its image, `tayama_play_1a2b3c`. On start, any icon
//! the application does not have under that name is uploaded, and older
//! `tayama_` emojis are deleted, so a redrawn icon replaces the old one by
//! itself. Application emojis belong to the bot, so they work in every server
//! without taking one of its emoji slots.

use std::collections::HashMap;
use std::sync::OnceLock;

use serenity::all::{Context, CreateAttachment, EmojiId, ReactionType};
use tracing::{info, warn};

const PREFIX: &str = "tayama_";

const ICONS: [(&str, &[u8]); 7] = [
    ("previous", include_bytes!("../assets/icons/previous.png")),
    ("play", include_bytes!("../assets/icons/play.png")),
    ("pause", include_bytes!("../assets/icons/pause.png")),
    ("next", include_bytes!("../assets/icons/next.png")),
    ("repeat", include_bytes!("../assets/icons/repeat.png")),
    ("autoplay", include_bytes!("../assets/icons/autoplay.png")),
    ("stop", include_bytes!("../assets/icons/stop.png")),
];

/// Each icon's emoji id and full name.
static IDS: OnceLock<HashMap<&'static str, (EmojiId, String)>> = OnceLock::new();

/// The emoji name for an icon: its name and six hex digits of an FNV-1a hash
/// of the image, well inside Discord's 32 characters.
fn emoji_name(name: &str, png: &[u8]) -> String {
    let hash = png.iter().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    });
    format!("{PREFIX}{name}_{:06x}", hash & 0x00ff_ffff)
}

/// Find the uploaded icons, uploading any that are missing. Without them the
/// panel labels its buttons with words instead.
pub async fn sync(ctx: &Context) {
    let existing = match ctx.get_application_emojis().await {
        Ok(emojis) => emojis,
        Err(err) => {
            warn!(error = %err, "could not list the application emojis; buttons use labels");
            return;
        }
    };

    let wanted: Vec<String> = ICONS
        .iter()
        .map(|(name, png)| emoji_name(name, png))
        .collect();

    let mut ids = HashMap::new();
    let mut uploaded = 0;
    for ((name, png), full) in ICONS.into_iter().zip(wanted.iter().cloned()) {
        if let Some(emoji) = existing.iter().find(|emoji| emoji.name == full) {
            ids.insert(name, (emoji.id, full));
            continue;
        }
        let image = CreateAttachment::bytes(png, format!("{name}.png")).to_base64();
        match ctx.create_application_emoji(&full, &image).await {
            Ok(emoji) => {
                ids.insert(name, (emoji.id, full));
                uploaded += 1;
            }
            Err(err) => warn!(icon = name, error = %err, "could not upload an icon"),
        }
    }

    // Earlier drawings, and icons the panel no longer uses: deleted after the
    // new ones are up, so a button never points at a missing emoji.
    let mut removed = 0;
    for emoji in &existing {
        if emoji.name.starts_with(PREFIX) && !wanted.contains(&emoji.name) {
            match ctx.delete_application_emoji(emoji.id).await {
                Ok(()) => removed += 1,
                Err(err) => {
                    warn!(emoji = %emoji.name, error = %err, "could not delete an old icon")
                }
            }
        }
    }
    info!(
        found = ids.len() - uploaded,
        uploaded, removed, "panel icons ready"
    );
    let _ = IDS.set(ids);
}

/// The icon for a button, if it was uploaded.
pub fn icon(name: &str) -> Option<ReactionType> {
    let (id, full) = IDS.get()?.get(name)?;
    Some(ReactionType::Custom {
        animated: false,
        id: *id,
        name: Some(full.clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::{ICONS, emoji_name};

    #[test]
    fn emoji_names_are_valid_and_follow_the_image() {
        for (name, png) in ICONS {
            let full = emoji_name(name, png);
            assert!(full.len() <= 32, "{full}");
            assert!(
                full.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{full}"
            );
            assert!(full.starts_with(&format!("tayama_{name}_")), "{full}");
        }
        assert_eq!(emoji_name("play", b"a"), emoji_name("play", b"a"));
        assert_ne!(emoji_name("play", b"a"), emoji_name("play", b"b"));
    }
}
