//! Resolve a Spotify link and match it on YouTube Music.
//!
//!   cargo run --example spotify_probe -- "https://open.spotify.com/album/…"

#[path = "../src/resolve.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod resolve;
#[path = "../src/spotify.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod spotify;
#[path = "../src/ytmusic.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod ytmusic;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT".to_owned());
    let (kind, id) =
        spotify::parse_link(&url).ok_or_else(|| anyhow::anyhow!("not a Spotify link"))?;
    let started = std::time::Instant::now();
    let collection = spotify::fetch(kind, &id, spotify::MAX_EMBED_TRACKS).await?;
    println!(
        "{:?} · {} · {} tracks (embed_cap={}) · {:?}",
        kind,
        collection.name,
        collection.tracks.len(),
        collection.hit_embed_cap,
        started.elapsed()
    );
    let pairs: Vec<(String, String)> = collection
        .tracks
        .iter()
        .map(|track| (track.title.clone(), track.artist.clone()))
        .collect();
    let matched = ytmusic::match_tracks(&pairs, 3).await;
    for (index, (pair, hit)) in pairs.iter().zip(matched.iter()).enumerate() {
        match hit {
            Some(hit) => println!(
                "{:2}. {} — {} -> {} ({})",
                index + 1,
                pair.0,
                pair.1,
                hit.title,
                hit.video_id
            ),
            None => println!("{:2}. {} — {} -> not found", index + 1, pair.0, pair.1),
        }
    }
    Ok(())
}
