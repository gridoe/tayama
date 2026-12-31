//! Fetch a playlist or album audio playlist, the way a pasted link does.
//!
//!   cargo run --example playlist_probe -- "https://music.youtube.com/playlist?list=OLAK5uy_…"
//!   cargo run --example playlist_probe -- OLAK5uy_…

#[path = "../src/resolve.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod resolve;
#[path = "../src/ytmusic.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod ytmusic;

/// Accept either a bare id or a link containing `list=`.
fn playlist_id(raw: &str) -> String {
    if let Some(index) = raw.find("list=") {
        let rest = &raw[index + "list=".len()..];
        return rest.split('&').next().unwrap_or(rest).to_owned();
    }
    raw.to_owned()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let raw = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "OLAK5uy_kNhM2yaBTOVwrcZJepB1C9P3-n5_Sfy5c".to_owned());
    let limit: usize = std::env::args()
        .nth(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(500);
    let id = playlist_id(&raw);
    let started = std::time::Instant::now();
    let playlist = ytmusic::playlist(&id, limit).await?;
    println!(
        "{id}\n  title: {:?}\n  total: {:?}\n  has_more: {}\n  songs: {}\n  took: {:?}",
        playlist.title,
        playlist.total,
        playlist.has_more,
        playlist.songs.len(),
        started.elapsed()
    );
    for (index, song) in playlist.songs.iter().take(10).enumerate() {
        println!(
            "{:2}. {} — {} [{}] {}",
            index + 1,
            song.title,
            song.artist,
            song.duration,
            song.video_id
        );
    }
    Ok(())
}
