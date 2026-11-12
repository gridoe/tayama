//! Resolve one YouTube Music track and pull the first 64 KiB through the range
//! proxy. No Discord involved — this is the M2 plumbing on its own.
//!
//!   cargo run --example resolve_probe -- <video-id-or-url>

#[path = "../src/proxy.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod proxy;
#[path = "../src/resolve.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod resolve;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let raw = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "dQw4w9WgXcQ".to_owned());
    let video_id = raw
        .rsplit(['=', '/'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(&raw)
        .to_owned();

    println!("resolving {video_id} ...");
    let started = std::time::Instant::now();
    let resolved = resolve::resolve(&video_id).await?;
    println!(
        "  title:    {}\n  author:   {}\n  duration: {:?}\n  wide:     {:?}\n  mime:     {}\n  length:   {} bytes\n  took:     {:?}",
        resolved.title,
        resolved.author,
        resolved.duration,
        resolved.wide,
        resolved.mime,
        resolved.length,
        started.elapsed()
    );

    let proxy =
        proxy::Proxy::start(resolved.url, resolved.mime, resolved.length, Some(video_id)).await?;
    println!("proxy listening on {}", proxy.url());

    // Ask for 64 KiB through the proxy, exactly the way a player would.
    let client = reqwest::Client::new();
    let response = client
        .get(proxy.url())
        .header("Range", "bytes=0-65535")
        .send()
        .await?;
    println!("  status: {}", response.status());
    let bytes = response.bytes().await?;
    println!(
        "  served: {} bytes, starts with {:02x?}",
        bytes.len(),
        &bytes[..8.min(bytes.len())]
    );

    anyhow::ensure!(!bytes.is_empty(), "proxy returned no bytes");
    println!("OK");
    Ok(())
}
