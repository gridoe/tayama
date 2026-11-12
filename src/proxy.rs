//! A local HTTP server that re-serves a YouTube stream in 1 MiB ranges.
//!
//! YouTube throttles a stream fetched as one long GET, which is what a plain
//! player does. Reading upstream in ranges and writing them straight to the
//! client keeps the pipe full while staying under the throttle.
//!
//! A `Proxy` owns its listener: dropping it closes the socket and stops the
//! accept loop, so a finished track leaves nothing behind.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::Client;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot};
use tracing::{debug, info, warn};

use crate::resolve::{self, USER_AGENT};

const CHUNK: u64 = 1 << 20;
const MAX_HEAD: usize = 16 * 1024;

/// Shared by every proxy: cloning a `Client` keeps its connection pool, so
/// consecutive tracks reuse upstream connections instead of re-handshaking.
static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("cannot build the proxy client")
});

pub struct Proxy {
    port: u16,
    state: Arc<State>,
    shutdown: Option<oneshot::Sender<()>>,
}

struct State {
    url: Mutex<String>,
    mime: String,
    length: u64,
    video_id: Option<String>,
}

impl Proxy {
    pub async fn start(
        url: String,
        mime: String,
        length: u64,
        video_id: Option<String>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("cannot bind the stream proxy")?;
        let port = listener.local_addr()?.port();
        let state = Arc::new(State {
            url: Mutex::new(url),
            mime,
            length,
            video_id,
        });

        let client = CLIENT.clone();

        let (shutdown, mut stop) = oneshot::channel();
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop => break,
                    accepted = listener.accept() => match accepted {
                        Ok((socket, _)) => {
                            let state = Arc::clone(&shared);
                            let client = client.clone();
                            tokio::spawn(async move {
                                if let Err(err) = serve(socket, state, client).await {
                                    debug!(error = %err, "stream proxy connection ended");
                                }
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "stream proxy stopped accepting");
                            break;
                        }
                    },
                }
            }
        });

        Ok(Self {
            port,
            state,
            shutdown: Some(shutdown),
        })
    }

    /// The URL to hand to songbird.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/stream", self.port)
    }

    /// Total stream length, useful for logging and range sanity checks.
    pub fn length(&self) -> u64 {
        self.state.length
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

async fn serve(mut socket: TcpStream, state: Arc<State>, client: Client) -> Result<()> {
    let head = read_head(&mut socket).await?;
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let _path = parts.next().unwrap_or("/");

    let mut range = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("range")
        {
            range = Some(value.trim().to_owned());
        }
    }

    let total = state.length;
    if total == 0 {
        bail!("refusing to serve an empty stream");
    }
    let (start, end) = parse_range(range.as_deref(), total);
    let length = end.saturating_sub(start) + 1;
    let head_only = method.eq_ignore_ascii_case("HEAD");

    let (status, content_range) = match range {
        Some(_) => (
            "206 Partial Content",
            format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
        ),
        None => ("200 OK", String::new()),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {}\r\n\
         Accept-Ranges: bytes\r\n\
         {content_range}\
         Content-Length: {length}\r\n\
         Connection: close\r\n\r\n",
        state.mime
    );
    socket.write_all(header.as_bytes()).await?;
    if head_only {
        return Ok(());
    }

    let mut offset = start;
    while offset <= end {
        let chunk_end = (offset + CHUNK - 1).min(end);
        let mut response = fetch_chunk(&client, &state, offset, chunk_end).await?;
        check_ranged(response.status(), offset, chunk_end)?;
        // Forward each piece as it arrives: waiting for the whole range would
        // delay the first audio byte and hold a megabyte in memory per track.
        let mut received = 0_u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("upstream stopped mid-range")?
        {
            if chunk.is_empty() {
                break;
            }
            socket.write_all(&chunk).await?;
            received += chunk.len() as u64;
        }
        if received == 0 {
            break;
        }
        offset += received;
    }

    Ok(())
}

/// A ranged read must come back as `206`, not merely as a success: a `200`
/// means the host ignored `Range` and started sending the file from byte zero,
/// which would splice the whole track into the middle of the stream.
fn check_ranged(status: reqwest::StatusCode, start: u64, end: u64) -> Result<()> {
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(());
    }
    bail!("the stream host answered {status} for bytes {start}-{end}; expected 206")
}

/// One upstream range. A URL that has lapsed (403/410) is re-resolved once and
/// the same range retried, so a long track survives its stream URL expiring.
async fn fetch_chunk(
    client: &Client,
    state: &State,
    start: u64,
    end: u64,
) -> Result<reqwest::Response> {
    let url = state.url.lock().await.clone();
    let response = get_range(client, &url, start, end).await?;
    if matches!(response.status().as_u16(), 403 | 410) {
        let Some(video_id) = &state.video_id else {
            return Ok(response);
        };
        info!(%video_id, status = %response.status(), "stream URL lapsed; resolving again");
        let fresh = resolve::resolve(video_id)
            .await
            .context("the stream URL lapsed and could not be resolved again")?;
        *state.url.lock().await = fresh.url.clone();
        return get_range(client, &fresh.url, start, end).await;
    }
    Ok(response)
}

async fn get_range(client: &Client, url: &str, start: u64, end: u64) -> Result<reqwest::Response> {
    client
        .get(url)
        .header("Range", format!("bytes={start}-{end}"))
        .header("User-Agent", USER_AGENT)
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .context("cannot reach the stream host")
}

async fn read_head(socket: &mut TcpStream) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut buffer = [0u8; 2048];
    loop {
        let read = socket.read(&mut buffer).await?;
        if read == 0 {
            bail!("client closed before sending a request");
        }
        head.extend_from_slice(&buffer[..read]);
        if head.windows(4).any(|window| window == b"\r\n\r\n") {
            return Ok(head);
        }
        if head.len() > MAX_HEAD {
            bail!("request head too large");
        }
    }
}

/// Parse a `Range: bytes=start-end` header, clamped to the file.
fn parse_range(raw: Option<&str>, total: u64) -> (u64, u64) {
    let last = total.saturating_sub(1);
    let Some(raw) = raw else {
        return (0, last);
    };
    let raw = raw.trim();
    let raw = raw.strip_prefix("bytes=").unwrap_or(raw);
    let (start, end) = raw.split_once('-').unwrap_or((raw, ""));
    let start = start.trim();
    let end = end.trim();

    // `bytes=-500` asks for the last 500 bytes, not bytes 0-500.
    if start.is_empty() {
        let wanted = end.parse::<u64>().unwrap_or(total);
        return (total.saturating_sub(wanted), last);
    }

    let start = start.parse::<u64>().unwrap_or(0).min(last);
    let end = end.parse::<u64>().unwrap_or(last).min(last).max(start);
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::{check_ranged, parse_range};

    #[test]
    fn only_a_partial_response_is_accepted_for_a_range() {
        assert!(check_ranged(reqwest::StatusCode::PARTIAL_CONTENT, 0, 1023).is_ok());
        assert!(check_ranged(reqwest::StatusCode::OK, 0, 1023).is_err());
        assert!(check_ranged(reqwest::StatusCode::FORBIDDEN, 0, 1023).is_err());
    }

    #[test]
    fn open_ended_range_takes_the_rest() {
        assert_eq!(parse_range(Some("bytes=0-"), 1000), (0, 999));
    }

    #[test]
    fn explicit_range_is_respected() {
        assert_eq!(parse_range(Some("bytes=100-199"), 1000), (100, 199));
    }

    #[test]
    fn no_header_means_whole_file() {
        assert_eq!(parse_range(None, 500), (0, 499));
    }

    #[test]
    fn out_of_bounds_is_clamped() {
        assert_eq!(parse_range(Some("bytes=900-99999"), 1000), (900, 999));
    }

    #[test]
    fn start_past_the_end_collapses_to_the_last_byte() {
        assert_eq!(parse_range(Some("bytes=5000-6000"), 1000), (999, 999));
    }

    #[test]
    fn suffix_range_asks_for_the_last_bytes() {
        assert_eq!(parse_range(Some("bytes=-500"), 1000), (500, 999));
    }
}
