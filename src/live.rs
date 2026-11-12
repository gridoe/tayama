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
//!
//! songbird waits on that reader, so while no segment comes its controls do
//! not answer. A broadcast that has ended is therefore noticed early: after
//! `CHECK_AFTER` without a new segment the task asks YouTube whether the video
//! is still live, and stops at once if it is not.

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
/// No new segment for this long: ask whether the video is still live, and
/// again this long after each answer that it is.
const CHECK_AFTER: Duration = Duration::from_secs(10);
/// No new segment for this long means the broadcast is over, whatever
/// YouTube says.
const GIVE_UP: Duration = Duration::from_secs(30);

/// Start fetching the live stream at `url` and return it as a songbird input.
/// `video_id` is kept to ask for a fresh URL when this one expires. `ended`
/// runs if the broadcast ends while it is being played, not when the track is
/// skipped or stopped.
pub fn open(url: String, video_id: String, ended: impl FnOnce() + Send + 'static) -> Input {
    let (segments, receiver) = mpsc::channel(SEGMENTS_AHEAD);
    tokio::spawn(async move {
        if fetch(url, video_id, segments).await {
            ended();
        }
    });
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

/// Feed `segments` until the stream ends or nobody is reading. True when
/// the broadcast ended.
async fn fetch(mut url: String, video_id: String, segments: mpsc::Sender<Vec<u8>>) -> bool {
    let Ok(client) = resolve::client() else {
        return false;
    };
    // `None` asks for the newest segment, which is where a listener joins.
    let mut next: Option<u64> = None;
    let mut first = true;
    let mut fragments: u32 = 0;
    let mut last_new = Instant::now();
    let mut last_check = Instant::now();
    let mut ended = false;

    while !segments.is_closed() {
        if last_new.elapsed() > GIVE_UP {
            info!(%video_id, "live stream ended");
            ended = true;
            break;
        }
        if last_new.elapsed() > CHECK_AFTER && last_check.elapsed() > CHECK_AFTER {
            last_check = Instant::now();
            match resolve::resolve_live(&video_id).await {
                Ok(None) => {
                    info!(%video_id, "live stream is no longer live");
                    ended = true;
                    break;
                }
                // Still live, only slow: carry on, with the fresher URL.
                Ok(Some(fresh)) => url = fresh.url,
                Err(err) => debug!(%video_id, error = %err, "could not check the live stream"),
            }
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
            fragments = fragments.wrapping_add(1);
            let chunk = stitch(&body, first, fragments);
            if chunk.is_empty() {
                tokio::time::sleep(RETRY).await;
                continue;
            }
            first = false;
            if segments.send(chunk).await.is_err() {
                break;
            }
            last_new = Instant::now();
            last_check = last_new;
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
                    ended = true;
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
    ended && !segments.is_closed()
}

fn header(response: &reqwest::Response, name: &str) -> Option<u64> {
    response.headers().get(name)?.to_str().ok()?.parse().ok()
}

/// The parts of a segment that continue the stream: the first segment keeps
/// its header (`ftyp`, `moov`), every segment keeps its fragment (`moof`,
/// `mdat`), and the `emsg` notes between them are dropped.
///
/// Each segment numbers its fragment as if it were alone, so the fragment is
/// renumbered `sequence`: symphonia expects the numbers to go up, and warns on
/// every segment otherwise.
fn stitch(segment: &[u8], first: bool, sequence: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(segment.len());
    let mut at = 0;
    while let Some(header) = segment.get(at..at + 8) {
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let Some(atom) = segment
            .get(at..at.saturating_add(size))
            .filter(|_| size >= 8)
        else {
            break;
        };
        let keep = match &header[4..8] {
            b"moof" | b"mdat" => true,
            b"ftyp" | b"moov" => first,
            _ => false,
        };
        if keep {
            let start = out.len();
            out.extend_from_slice(atom);
            if &header[4..8] == b"moof" {
                renumber(&mut out[start..], sequence);
            }
        }
        at += size;
    }
    out
}

/// Set the sequence number in a `moof`'s `mfhd` child: after its 8-byte
/// header and 4 bytes of version and flags.
fn renumber(moof: &mut [u8], sequence: u32) {
    let mut at = 8;
    while let Some(header) = moof.get(at..at + 8) {
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if size < 8 {
            return;
        }
        if &header[4..8] == b"mfhd" {
            if let Some(field) = moof.get_mut(at + 12..at + 16) {
                field.copy_from_slice(&sequence.to_be_bytes());
            }
            return;
        }
        at += size;
    }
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
        assert_eq!(stitch(&segment(), true, 1), expected);
    }

    #[test]
    fn later_segments_add_only_their_fragment() {
        let expected = [atom(b"moof", b"frag"), atom(b"mdat", b"audio")].concat();
        assert_eq!(stitch(&segment(), false, 1), expected);
    }

    #[test]
    fn each_fragment_is_numbered_after_the_last() {
        // moof > mfhd (version and flags, then sequence 1) > traf.
        let mut mfhd = vec![0, 0, 0, 0];
        mfhd.extend_from_slice(&1u32.to_be_bytes());
        let moof = atom(
            b"moof",
            &[atom(b"mfhd", &mfhd), atom(b"traf", b"t")].concat(),
        );
        let segment = [moof, atom(b"mdat", b"audio")].concat();

        let stitched = stitch(&segment, false, 7);
        assert_eq!(&stitched[20..24], &7u32.to_be_bytes(), "the sequence field");
        assert_eq!(stitched.len(), segment.len(), "nothing else changes");
        assert_eq!(&stitched[24..], &segment[24..]);
    }

    #[test]
    fn a_cut_off_segment_keeps_what_is_whole() {
        let mut cut = segment();
        cut.truncate(cut.len() - 2);
        assert_eq!(stitch(&cut, false, 1), atom(b"moof", b"frag"));
        assert!(stitch(&[0, 0, 0, 4, b'b', b'a', b'd', b'!'], false, 1).is_empty());
        assert!(stitch(&[], true, 1).is_empty());
    }
}
