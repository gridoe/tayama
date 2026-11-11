//! Live YouTube streams, played as one endless fragmented MP4.
//!
//! The iOS client gives a live stream as an AAC format whose URL serves one
//! 5-second segment per request: the newest without parameters, or segment N
//! with `&sq=N`. Every segment is a small MP4 of its own (`ftyp`, `moov`,
//! `emsg`, `moof`, `mdat`). Keeping the header of the first and only the
//! `moof` and `mdat` of the rest makes them one fragmented MP4, which
//! symphonia reads fragment by fragment from an unseekable stream.
//!
//! A task fetches the segments ahead into a small channel and songbird reads
//! them through a blocking reader. When the track is dropped the reader goes
//! with it, the task's next send fails, and the task ends.

use std::io::{self, Read};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use songbird::input::{AudioStream, Input, LiveInput};
use symphonia::core::io::ReadOnlySource;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::resolve;

/// Segments fetched ahead of playback: about 20 seconds.
const SEGMENTS_AHEAD: usize = 4;
/// Half a segment: how long to wait before asking for one not out yet.
const RETRY: Duration = Duration::from_millis(2500);
/// No new segment for this long means the broadcast is over.
const GIVE_UP: Duration = Duration::from_secs(30);

/// Start fetching the live stream at `url` and return it as a songbird input.
/// `video_id` is kept to ask for a fresh URL when this one expires.
pub fn open(url: String, video_id: String) -> Input {
    let (segments, receiver) = mpsc::channel(SEGMENTS_AHEAD);
    tokio::spawn(fetch(url, video_id, segments));
    let reader = Segments {
        receiver,
        chunk: Vec::new(),
        at: 0,
    };
    Input::Live(
        LiveInput::Raw(AudioStream {
            input: Box::new(ReadOnlySource::new(reader)),
        }),
        None,
    )
}

async fn fetch(mut url: String, video_id: String, segments: mpsc::Sender<Vec<u8>>) {
    let Ok(client) = resolve::client() else {
        return;
    };
    // `None` asks for the newest segment, which is where a listener joins.
    let mut next: Option<u64> = None;
    let mut first = true;
    let mut last_new = Instant::now();

    while !segments.is_closed() {
        if last_new.elapsed() > GIVE_UP {
            info!(%video_id, "live stream ended");
            break;
        }
        let target = match next {
            Some(sequence) => format!("{url}&sq={sequence}"),
            None => url.clone(),
        };
        let response = match client
            .get(&target)
            .header("User-Agent", resolve::IOS_USER_AGENT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                debug!(%video_id, error = %err, "live segment request failed");
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        let status = response.status();
        let head = header(&response, "x-head-seqnum");

        if status.is_success() {
            let sequence = header(&response, "x-sequence-num");
            let Ok(body) = response.bytes().await else {
                tokio::time::sleep(RETRY).await;
                continue;
            };
            let chunk = stitch(&body, first);
            if chunk.is_empty() {
                tokio::time::sleep(RETRY).await;
                continue;
            }
            first = false;
            if segments.send(chunk).await.is_err() {
                break;
            }
            last_new = Instant::now();
            next = Some(sequence.or(next).map_or(0, |sequence| sequence + 1));
            continue;
        }

        if status == StatusCode::FORBIDDEN {
            // The URL has expired (they last about six hours). The segment
            // numbers carry over to the fresh one.
            match resolve::resolve_live(&video_id).await {
                Ok(Some(fresh)) => {
                    url = fresh.url;
                    continue;
                }
                Ok(None) => {
                    info!(%video_id, "live stream is no longer live");
                    break;
                }
                Err(err) => warn!(%video_id, error = %err, "could not refresh the live stream"),
            }
        } else if let (Some(wanted), Some(head)) = (next, head)
            && wanted < head
        {
            // Too far behind: the segment has left YouTube's window, which
            // happens after a long pause. Join again at the newest.
            next = None;
            continue;
        }
        tokio::time::sleep(RETRY).await;
    }
    debug!(%video_id, "live fetch stopped");
}

fn header(response: &reqwest::Response, name: &str) -> Option<u64> {
    response.headers().get(name)?.to_str().ok()?.parse().ok()
}

/// The parts of a segment that continue the stream: the first segment keeps
/// its header (`ftyp`, `moov`), every segment keeps its fragment (`moof`,
/// `mdat`), and the `emsg` notes between them are dropped.
fn stitch(segment: &[u8], first: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(segment.len());
    let mut at = 0;
    while let Some(header) = segment.get(at..at + 8) {
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let Some(atom) = segment.get(at..at.saturating_add(size)).filter(|_| size >= 8) else {
            break;
        };
        let keep = match &header[4..8] {
            b"moof" | b"mdat" => true,
            b"ftyp" | b"moov" => first,
            _ => false,
        };
        if keep {
            out.extend_from_slice(atom);
        }
        at += size;
    }
    out
}

/// The receiving end, read by songbird on its own blocking thread.
struct Segments {
    receiver: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for Segments {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at >= self.chunk.len() {
            match self.receiver.blocking_recv() {
                Some(chunk) => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                // The fetch task stopped: the end of the stream.
                None => return Ok(0),
            }
        }
        let count = buf.len().min(self.chunk.len() - self.at);
        buf[..count].copy_from_slice(&self.chunk[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::stitch;

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn segment() -> Vec<u8> {
        [
            atom(b"ftyp", b"dash"),
            atom(b"moov", b"header"),
            atom(b"emsg", b"note"),
            atom(b"moof", b"frag"),
            atom(b"mdat", b"audio"),
        ]
        .concat()
    }

    #[test]
    fn the_first_segment_keeps_its_header() {
        let expected = [
            atom(b"ftyp", b"dash"),
            atom(b"moov", b"header"),
            atom(b"moof", b"frag"),
            atom(b"mdat", b"audio"),
        ]
        .concat();
        assert_eq!(stitch(&segment(), true), expected);
    }

    #[test]
    fn later_segments_add_only_their_fragment() {
        let expected = [atom(b"moof", b"frag"), atom(b"mdat", b"audio")].concat();
        assert_eq!(stitch(&segment(), false), expected);
    }

    #[test]
    fn a_cut_off_segment_keeps_what_is_whole() {
        let mut cut = segment();
        cut.truncate(cut.len() - 2);
        assert_eq!(stitch(&cut, false), atom(b"moof", b"frag"));
        assert!(stitch(&[0, 0, 0, 4, b'b', b'a', b'd', b'!'], false).is_empty());
        assert!(stitch(&[], true).is_empty());
    }
}
