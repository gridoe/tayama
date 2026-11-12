//! Fetch the YouTube Music radio for a video, the way autoplay does.
//!
//!   cargo run --example radio_probe -- voAu0YRWUNE

#[path = "../src/resolve.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod resolve;
#[path = "../src/ytmusic.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod ytmusic;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let seed = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "voAu0YRWUNE".to_owned());
    let started = std::time::Instant::now();
    let hits = ytmusic::related(&seed, 8).await?;
    println!(
        "seed {seed} -> {} related in {:?}",
        hits.len(),
        started.elapsed()
    );
    for (index, hit) in hits.iter().enumerate() {
        println!(
            "{}. {} — {} [{}] {}",
            index + 1,
            hit.title,
            hit.artist,
            hit.duration,
            hit.video_id
        );
    }
    Ok(())
}
