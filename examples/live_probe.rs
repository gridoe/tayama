//! Play a live YouTube stream the way the bot does, without Discord: resolve
//! it, join its segments, and decode about 20 seconds of audio.
//!
//!   cargo run --example live_probe -- 4t4AQ15yj1M [seconds]
//!
//! A channel's `/live` page names the stream that is on now.

#[path = "../src/live.rs"]
mod live;
#[path = "../src/resolve.rs"]
#[allow(dead_code)] // the probe exercises one entry point of the module
mod resolve;

use std::time::Instant;

use songbird::input::{Input, LiveInput};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const LISTEN: u64 = 20;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let video_id = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("give the id of a stream that is live now"))?;
    let listen: u64 = match std::env::args().nth(2) {
        Some(seconds) => seconds.parse()?,
        None => LISTEN,
    };

    let started = Instant::now();
    let resolved = resolve::resolve(&video_id).await?;
    anyhow::ensure!(resolved.live, "{video_id} is not live");
    println!(
        "live: {} by {} ({:?})",
        resolved.title,
        resolved.author,
        started.elapsed()
    );

    let Input::Live(LiveInput::Raw(stream), _) =
        live::open(resolved.url, video_id, || println!("the broadcast ended"))
    else {
        anyhow::bail!("expected a raw live input");
    };

    // songbird reads on a blocking thread; so does this.
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let source = MediaSourceStream::new(stream.input, Default::default());
        let probed = symphonia::default::get_probe().format(
            &Hint::new(),
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?;
        let mut format = probed.format;
        let track = format
            .default_track()
            .ok_or_else(|| anyhow::anyhow!("no audio track"))?
            .clone();
        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())?;

        let decoding = Instant::now();
        let (mut packets, mut frames, mut rate) = (0u64, 0u64, 0u32);
        while frames < u64::from(rate.max(1)) * listen || rate == 0 {
            let packet = format.next_packet().map_err(|err| {
                anyhow::anyhow!(
                    "reading stopped after {:.1} s: {err}",
                    frames as f64 / f64::from(rate.max(1))
                )
            })?;
            let audio = decoder.decode(&packet)?;
            rate = audio.spec().rate;
            frames += audio.frames() as u64;
            packets += 1;
        }
        println!(
            "decoded {:.1} s of audio in {packets} packets at {rate} Hz, {:?} after the first byte",
            frames as f64 / f64::from(rate),
            decoding.elapsed()
        );
        Ok(())
    })
    .await??;
    Ok(())
}
