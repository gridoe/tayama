//! The panel's button icons, kept as the bot's own application emojis.
//!
//! The PNGs are compiled in (`scripts/icons.sh` draws them). On start, any that
//! the application does not have yet are uploaded once; after that the ids are
//! only looked up. Application emojis belong to the bot, so they work in every
//! server without taking one of its emoji slots.

use std::collections::HashMap;
use std::sync::OnceLock;

use serenity::all::{Context, CreateAttachment, EmojiId, ReactionType};
use tracing::{info, warn};

const PREFIX: &str = "tayama_";

const ICONS: [(&str, &[u8]); 8] = [
    ("shuffle", include_bytes!("../assets/icons/shuffle.png")),
    ("previous", include_bytes!("../assets/icons/previous.png")),
    ("play", include_bytes!("../assets/icons/play.png")),
    ("pause", include_bytes!("../assets/icons/pause.png")),
    ("next", include_bytes!("../assets/icons/next.png")),
    ("repeat", include_bytes!("../assets/icons/repeat.png")),
    ("autoplay", include_bytes!("../assets/icons/autoplay.png")),
    ("stop", include_bytes!("../assets/icons/stop.png")),
];

static IDS: OnceLock<HashMap<&'static str, EmojiId>> = OnceLock::new();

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

    let mut ids = HashMap::new();
    let mut uploaded = 0;
    for (name, png) in ICONS {
        let full = format!("{PREFIX}{name}");
        if let Some(emoji) = existing.iter().find(|emoji| emoji.name == full) {
            ids.insert(name, emoji.id);
            continue;
        }
        let image = CreateAttachment::bytes(png, format!("{name}.png")).to_base64();
        match ctx.create_application_emoji(&full, &image).await {
            Ok(emoji) => {
                ids.insert(name, emoji.id);
                uploaded += 1;
            }
            Err(err) => warn!(icon = name, error = %err, "could not upload an icon"),
        }
    }
    info!(found = ids.len() - uploaded, uploaded, "panel icons ready");
    let _ = IDS.set(ids);
}

/// The icon for a button, if it was uploaded.
pub fn icon(name: &str) -> Option<ReactionType> {
    let id = *IDS.get()?.get(name)?;
    Some(ReactionType::Custom {
        animated: false,
        id,
        name: Some(format!("{PREFIX}{name}")),
    })
}
