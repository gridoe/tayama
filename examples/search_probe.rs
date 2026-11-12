//! Try the anonymous YouTube Music search without Discord.
//!
//!   cargo run --example search_probe -- "hana ni natte"

#[path = "../src/resolve.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod resolve;
#[path = "../src/ytmusic.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod ytmusic;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let query = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "hana ni natte".to_owned());
    let started = std::time::Instant::now();
    let hits = ytmusic::search_songs(&query, 5).await?;
    println!(
        "{query:?} -> {} hits in {:?}",
        hits.len(),
        started.elapsed()
    );
    for (index, hit) in hits.iter().enumerate() {
        println!(
            "{}. {} — {} [{}] https://www.youtube.com/watch?v={}",
            index + 1,
            hit.title,
            hit.artist,
            hit.duration,
            hit.video_id
        );
    }
    Ok(())
}
