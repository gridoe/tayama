//! A local HTTP server that re-serves a YouTube stream in 1 MiB ranges.
//!
//! YouTube throttles a stream fetched as one long GET, which is what a plain
//! player does. Reading upstream in ranges and writing them straight to the
//! client keeps the pipe full while staying under the throttle.
//!
//! The first upstream range is fetched, and its first bytes read, before a
//! status line is written: a stream that cannot be read is answered `502` (or
//! `503` once it is given up on), not with a `206` that ends in nothing.
//!
//! A `Proxy` owns its listener: dropping it closes the socket and stops the
//! accept loop, so a finished track leaves nothing behind.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot};
use tracing::{debug, info, warn};

use crate::resolve::{self, Resolved};

const CHUNK: u64 = 1 << 20;
const MAX_HEAD: usize = 16 * 1024;
/// Upstream reads in a row that bring no byte before the request is dropped.
const MAX_IDLE_FAILURES: u32 = 3;

/// Shared by every proxy: cloning a `Client` keeps its connection pool, so
/// consecutive tracks reuse upstream connections instead of re-handshaking.
///
/// There is no overall timeout: a listener that reads slowly holds a range
/// open for as long as the track plays. A body that stops arriving fails after
/// `read_timeout` instead, so a stalled stream cannot wedge the track.
static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(20))
        .build()
        .expect("cannot build the proxy client")
});

/// Looks a video up again when its stream URL has lapsed.
type Resolver =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Resolved>> + Send>> + Send + Sync>;

/// What the proxy serves: the stream a resolve returned.
pub struct Upstream {
    pub url: String,
    pub mime: String,
    pub length: u64,
    /// The `User-Agent` of the client that asked for the URL.
    pub user_agent: &'static str,
    pub itag: Option<u64>,
    pub is_visionos: bool,
}

impl From<&Resolved> for Upstream {
    fn from(resolved: &Resolved) -> Self {
        Self {
            url: resolved.url.clone(),
            mime: resolved.mime.clone(),
            length: resolved.length,
            user_agent: resolved.user_agent,
            itag: resolved.itag,
            is_visionos: resolved.is_visionos,
        }
    }
}

pub struct Proxy {
    port: u16,
    state: Arc<State>,
    shutdown: Option<oneshot::Sender<()>>,
}

/// The part of the stream that changes when its URL is replaced.
#[derive(Clone)]
struct Stream {
    url: String,
    user_agent: &'static str,
    is_visionos: bool,
}

struct State {
    stream: Mutex<Stream>,
    /// Held while the URL is being replaced, so concurrent requests that hit
    /// the same lapsed URL share one lookup.
    refresh: Mutex<()>,
    mime: String,
    length: u64,
    itag: Option<u64>,
    video_id: Option<String>,
    /// The stream cannot be served any more: YouTube keeps refusing it, or
    /// answers with a different file. Every request is answered `503`.
    abandoned: AtomicBool,
    resolver: Resolver,
}

impl State {
    fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }
}

/// The stream was given up on; see [`State::abandoned`].
#[derive(Debug)]
struct Abandoned;

impl std::fmt::Display for Abandoned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the stream was given up on")
    }
}

impl std::error::Error for Abandoned {}

impl Proxy {
    pub async fn start(upstream: Upstream, video_id: Option<String>) -> Result<Self> {
        let resolver: Resolver =
            Arc::new(|video_id| Box::pin(async move { resolve::resolve_again(&video_id).await }));
        Self::start_with(upstream, video_id, resolver).await
    }

    async fn start_with(
        upstream: Upstream,
        video_id: Option<String>,
        resolver: Resolver,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("cannot bind the stream proxy")?;
        let port = listener.local_addr()?.port();
        let state = Arc::new(State {
            stream: Mutex::new(Stream {
                url: upstream.url,
                user_agent: upstream.user_agent,
                is_visionos: upstream.is_visionos,
            }),
            refresh: Mutex::new(()),
            mime: upstream.mime,
            length: upstream.length,
            itag: upstream.itag,
            video_id,
            abandoned: AtomicBool::new(false),
            resolver,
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

    /// Whether the stream was given up on; the proxy then answers `503`.
    #[cfg(test)]
    fn is_abandoned(&self) -> bool {
        self.state.is_abandoned()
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
    if state.is_abandoned() {
        reply_status(&mut socket, 503).await?;
        bail!("the stream was given up on");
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
    if head_only {
        socket.write_all(header.as_bytes()).await?;
        return Ok(());
    }

    // Nothing is promised to the client until upstream has produced its first
    // bytes: after the status line, a failure can only be a cut-off body.
    let first_end = (start + CHUNK - 1).min(end);
    let mut opened = match open_range(&client, &state, start, first_end).await {
        Ok(opened) => Some(opened),
        Err(err) => {
            let code = if state.is_abandoned() { 503 } else { 502 };
            let _ = reply_status(&mut socket, code).await;
            return Err(err);
        }
    };
    socket.write_all(header.as_bytes()).await?;

    let mut offset = start;
    let mut idle_failures = 0_u32;
    while offset <= end {
        let chunk_end = (offset + CHUNK - 1).min(end);
        let (response, first) = match opened.take() {
            Some(opened) => opened,
            None => open_range(&client, &state, offset, chunk_end).await?,
        };
        let expected = chunk_end - offset + 1;
        let (forwarded, failure) = forward(&mut socket, response, first, expected).await?;
        offset += forwarded;
        if forwarded == expected {
            idle_failures = 0;
            continue;
        }

        // The range broke off: carry on from the byte after the last one the
        // client has, on another node when one answers.
        idle_failures = if forwarded > 0 { 0 } else { idle_failures + 1 };
        let reason =
            failure.map_or_else(|| "upstream ended early".to_owned(), |e| format!("{e:#}"));
        if idle_failures >= MAX_IDLE_FAILURES {
            bail!("upstream stopped answering at byte {offset}: {reason}");
        }
        debug!(offset, %reason, "upstream broke off mid-range; continuing from there");
    }

    Ok(())
}

/// Answer without a body.
async fn reply_status(socket: &mut TcpStream, code: u16) -> std::io::Result<()> {
    let reason = match code {
        502 => "Bad Gateway",
        _ => "Service Unavailable",
    };
    let reply =
        format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    socket.write_all(reply.as_bytes()).await
}

/// Write up to `expected` bytes of `response` to the client, starting with the
/// `first` bytes already read from it.
///
/// Returns how many bytes went out and what stopped the range early, if it
/// did. An error is a failed write: the client is gone, so there is nothing to
/// retry. Bytes past `expected` are never forwarded, whatever the host sends.
async fn forward(
    socket: &mut TcpStream,
    mut response: Response,
    first: Vec<u8>,
    expected: u64,
) -> std::io::Result<(u64, Option<anyhow::Error>)> {
    let mut sent = 0_u64;
    let mut pending = first;
    loop {
        let room = usize::try_from(expected - sent).unwrap_or(usize::MAX);
        let piece = &pending[..pending.len().min(room)];
        // Forward each piece as it arrives: waiting for the whole range would
        // delay the first audio byte and hold a megabyte in memory per track.
        socket.write_all(piece).await?;
        sent += piece.len() as u64;
        if sent >= expected {
            return Ok((sent, None));
        }
        match response.chunk().await {
            Ok(Some(chunk)) if !chunk.is_empty() => pending = chunk.to_vec(),
            Ok(_) => return Ok((sent, None)),
            Err(err) => {
                let err = anyhow::Error::new(err).context("upstream stopped mid-range");
                return Ok((sent, Some(err)));
            }
        }
    }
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

/// One upstream range, with its first bytes already read, so the caller knows
/// the stream is flowing before it commits to an answer.
async fn open_range(
    client: &Client,
    state: &State,
    start: u64,
    end: u64,
) -> Result<(Response, Vec<u8>)> {
    let mut prefer_mirror = false;
    let mut last = None;
    for _ in 0..2 {
        let response = fetch_range(client, state, start, end, prefer_mirror).await?;
        check_ranged(response.status(), start, end)?;
        let mut response = response;
        match response.chunk().await {
            Ok(Some(chunk)) if !chunk.is_empty() => return Ok((response, chunk.to_vec())),
            Ok(_) => {
                last = Some(anyhow::anyhow!(
                    "upstream sent nothing for bytes {start}-{end}"
                ))
            }
            Err(err) => {
                last =
                    Some(anyhow::Error::new(err).context("upstream stalled before the first byte"));
            }
        }
        // That node accepted the request and then said nothing: try another.
        prefer_mirror = true;
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("upstream did not answer")))
}

/// One upstream range. A URL that has lapsed (403/410) is re-resolved and the
/// same range retried, so a long track survives its stream URL expiring; a
/// stream that is refused again is given up on instead of being refreshed in a
/// loop.
async fn fetch_range(
    client: &Client,
    state: &State,
    start: u64,
    end: u64,
    prefer_mirror: bool,
) -> Result<Response> {
    let mut refreshes = 0_u32;
    loop {
        if state.is_abandoned() {
            return Err(Abandoned.into());
        }
        let (response, used) = get_with_failover(client, state, start, end, prefer_mirror).await?;
        if !matches!(response.status().as_u16(), 403 | 410) {
            return Ok(response);
        }
        let Some(video_id) = &state.video_id else {
            return Ok(response);
        };

        // VISIONOS gets one more try after a cutoff, now resolved as the
        // fallback client; anything else is refused for good the second time.
        let is_visionos = state.stream.lock().await.is_visionos;
        if (refreshes >= 1 && !is_visionos) || refreshes >= 2 {
            warn!(%video_id, status = %response.status(), "stream refused again after a new URL; giving up");
            abandon(state).await;
            return Err(Abandoned.into());
        }
        if refreshes >= 1 {
            resolve::note_visionos_cutoff();
        }
        refreshes += 1;
        info!(%video_id, status = %response.status(), "stream URL lapsed; resolving again");
        refresh(state, &used).await?;
    }
}

/// Replace the stream's URL with a fresh one, unless another request already
/// did since `attempted` was refused.
async fn refresh(state: &State, attempted: &str) -> Result<()> {
    let _turn = state.refresh.lock().await;
    if state.is_abandoned() {
        return Err(Abandoned.into());
    }
    if state.stream.lock().await.url != attempted {
        return Ok(());
    }
    let video_id = state
        .video_id
        .clone()
        .context("a stream without a video cannot be resolved again")?;
    let fresh = (state.resolver)(video_id.clone())
        .await
        .context("the stream URL lapsed and could not be resolved again")?;

    // Positions and lengths only mean something against the same file: a
    // different format or length would splice a different track into the
    // middle of this one.
    let same = !fresh.live
        && fresh.length == state.length
        && fresh.mime == state.mime
        && match (state.itag, fresh.itag) {
            (Some(old), Some(new)) => old == new,
            _ => true,
        };
    if !same {
        warn!(
            %video_id,
            length = fresh.length,
            expected = state.length,
            mime = %fresh.mime,
            itag = ?fresh.itag,
            "a new URL is a different stream; giving up"
        );
        abandon(state).await;
        return Err(Abandoned.into());
    }
    *state.stream.lock().await = Stream {
        url: fresh.url,
        user_agent: fresh.user_agent,
        is_visionos: fresh.is_visionos,
    };
    Ok(())
}

/// Stop serving this stream. A VISIONOS one was probably cut off, so the next
/// resolves are told to leave VISIONOS alone for a while.
async fn abandon(state: &State) {
    state.abandoned.store(true, Ordering::Release);
    if state.stream.lock().await.is_visionos {
        resolve::note_visionos_cutoff();
    }
}

/// The range from the stream's URL, or from another node listed in its `mn=`
/// parameter when that one does not answer in time or fails. The node that
/// answers becomes the stream's URL. Returns the response with the URL it came
/// from.
async fn get_with_failover(
    client: &Client,
    state: &State,
    start: u64,
    end: u64,
    prefer_mirror: bool,
) -> Result<(Response, String)> {
    let stream = state.stream.lock().await.clone();

    let primary = if prefer_mirror {
        None
    } else {
        Some(get_range(client, &stream.url, stream.user_agent, start, end).await)
    };
    if let Some(Ok(response)) = &primary
        && !response.status().is_server_error()
    {
        return primary.expect("checked above").map(|r| (r, stream.url));
    }
    if let Some(Err(err)) = &primary {
        debug!(error = %err, "the stream's node did not answer");
    }

    let candidates = resolve::mirror_candidates(&stream.url);
    let mirror = resolve::first_answering(candidates, |candidate| {
        let stream = &stream;
        async move {
            let response = get_range(client, &candidate, stream.user_agent, start, end)
                .await
                .ok()?;
            (response.status() == reqwest::StatusCode::PARTIAL_CONTENT).then_some(response)
        }
    })
    .await;
    if let Some((url, response)) = mirror {
        info!(%url, "switched to another node for the stream");
        let mut current = state.stream.lock().await;
        if current.url == stream.url {
            current.url = url.clone();
        }
        return Ok((response, url));
    }

    match primary {
        Some(result) => result.map(|response| (response, stream.url)),
        None => get_range(client, &stream.url, stream.user_agent, start, end)
            .await
            .map(|response| (response, stream.url)),
    }
}

/// One ranged GET, with [`resolve::STREAM_DEADLINE`] for the host to start
/// answering.
async fn get_range(
    client: &Client,
    url: &str,
    user_agent: &str,
    start: u64,
    end: u64,
) -> Result<Response> {
    let request = client
        .get(url)
        .header("Range", format!("bytes={start}-{end}"))
        .header("User-Agent", user_agent)
        .header("Accept-Encoding", "identity")
        .send();
    tokio::time::timeout(resolve::STREAM_DEADLINE, request)
        .await
        .context("the stream host did not answer in time")?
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
    use std::sync::atomic::AtomicUsize;

    use super::*;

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

    // A stand-in for the stream host and a client to ask the proxy with.

    #[derive(Clone, Copy)]
    enum Reply {
        /// A normal `206` for the range asked.
        Serve,
        Status(u16),
        /// A `200` with the whole file, as a host that ignores `Range` does.
        Ignore,
        /// The right headers, then only this many bytes before the socket closes.
        Cut(usize),
        /// The range asked plus this many bytes more.
        Extra(usize),
    }

    struct Request {
        number: usize,
        path: String,
    }

    struct Host {
        port: u16,
        hits: Arc<AtomicUsize>,
        agents: Arc<std::sync::Mutex<Vec<String>>>,
    }

    fn data(len: usize) -> Arc<Vec<u8>> {
        Arc::new((0..len).map(|i| (i % 251) as u8).collect())
    }

    async fn host(
        data: Arc<Vec<u8>>,
        behave: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    ) -> Host {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let agents = Arc::new(std::sync::Mutex::new(Vec::new()));
        let behave = Arc::new(behave);
        let (counter, seen) = (Arc::clone(&hits), Arc::clone(&agents));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (data, behave) = (Arc::clone(&data), Arc::clone(&behave));
                let (counter, seen) = (Arc::clone(&counter), Arc::clone(&seen));
                tokio::spawn(async move {
                    let head = String::from_utf8_lossy(&read_head(&mut socket).await.unwrap())
                        .into_owned();
                    let mut path = String::new();
                    let (mut start, mut end) = (0, data.len() as u64 - 1);
                    for (index, line) in head.split("\r\n").enumerate() {
                        if index == 0 {
                            path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        }
                        let Some((name, value)) = line.split_once(':') else {
                            continue;
                        };
                        if name.eq_ignore_ascii_case("user-agent") {
                            seen.lock().unwrap().push(value.trim().to_owned());
                        }
                        if name.eq_ignore_ascii_case("range") {
                            (start, end) = parse_range(Some(value.trim()), data.len() as u64);
                        }
                    }
                    let request = Request {
                        number: counter.fetch_add(1, Ordering::SeqCst),
                        path,
                    };
                    let (s, e) = (start as usize, end as usize);
                    let (status, content_range, body, declared) = match behave(&request) {
                        Reply::Serve => ("206 Partial Content", true, &data[s..=e], e - s + 1),
                        Reply::Extra(more) => {
                            let to = (e + more).min(data.len() - 1);
                            ("206 Partial Content", true, &data[s..=to], to - s + 1)
                        }
                        Reply::Cut(sent) => {
                            let sent = sent.min(e - s + 1);
                            ("206 Partial Content", true, &data[s..s + sent], e - s + 1)
                        }
                        Reply::Ignore => ("200 OK", false, &data[..], data.len()),
                        Reply::Status(code) => {
                            let reply = format!(
                                "HTTP/1.1 {code} Nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(reply.as_bytes()).await;
                            return;
                        }
                    };
                    let range = if content_range {
                        format!("Content-Range: bytes {s}-{e}/{}\r\n", data.len())
                    } else {
                        String::new()
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\n{range}Content-Length: {declared}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Host { port, hits, agents }
    }

    fn resolved(url: String, length: usize) -> Resolved {
        Resolved {
            url,
            mime: "audio/webm".to_owned(),
            length: length as u64,
            title: String::new(),
            author: String::new(),
            duration: None,
            wide: None,
            live: false,
            user_agent: resolve::IOS_PRODUCER_USER_AGENT,
            itag: Some(251),
            is_visionos: false,
        }
    }

    fn upstream(host: &Host, path: &str, length: usize) -> Upstream {
        Upstream::from(&resolved(
            format!("http://127.0.0.1:{}{path}", host.port),
            length,
        ))
    }

    type Change = fn(&mut Resolved);

    type Fresh = Arc<dyn Fn() -> Resolved + Send + Sync>;

    /// A resolver that counts its calls and answers with `fresh`.
    fn resolver(fresh: Fresh) -> (Resolver, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let resolver: Resolver = Arc::new(move |_| {
            let (counted, fresh) = (Arc::clone(&counted), Arc::clone(&fresh));
            Box::pin(async move {
                counted.fetch_add(1, Ordering::SeqCst);
                // Long enough for concurrent requests to pile up behind it.
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(fresh())
            })
        });
        (resolver, calls)
    }

    async fn proxy(upstream: Upstream, resolver: Resolver) -> Proxy {
        Proxy::start_with(upstream, Some("vid".to_owned()), resolver)
            .await
            .unwrap()
    }

    /// One request to the proxy: its status, its headers' text and its body.
    async fn ask(proxy: &Proxy, method: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
        let mut socket = TcpStream::connect(
            proxy
                .url()
                .trim_start_matches("http://")
                .trim_end_matches("/stream"),
        )
        .await
        .unwrap();
        let range = range.map_or_else(String::new, |range| format!("Range: {range}\r\n"));
        let request =
            format!("{method} /stream HTTP/1.1\r\nHost: x\r\n{range}Connection: close\r\n\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        let _ = socket.read_to_end(&mut reply).await;
        let split = reply
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a complete head");
        let head = String::from_utf8_lossy(&reply[..split]).into_owned();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, head, reply[split + 4..].to_vec())
    }

    fn same_stream() -> Fresh {
        Arc::new(|| resolved("http://127.0.0.1:1/never".to_owned(), 0))
    }

    #[tokio::test]
    async fn a_range_is_served_with_the_streams_own_user_agent() {
        let file = data(300_000);
        let host = host(Arc::clone(&file), |_| Reply::Serve).await;
        let (resolver, _) = resolver(same_stream());
        let proxy = proxy(upstream(&host, "/a", file.len()), resolver).await;

        let (status, head, body) = ask(&proxy, "GET", Some("bytes=100-199")).await;
        assert_eq!(status, 206);
        assert!(head.contains("Content-Range: bytes 100-199/300000"));
        assert_eq!(body, file[100..200]);
        assert_eq!(
            *host.agents.lock().unwrap(),
            [resolve::IOS_PRODUCER_USER_AGENT]
        );
    }

    #[tokio::test]
    async fn a_whole_file_is_read_upstream_in_ranges() {
        let file = data(2 * (1 << 20) + 12_345);
        let host = host(Arc::clone(&file), |_| Reply::Serve).await;
        let (resolver, _) = resolver(same_stream());
        let proxy = proxy(upstream(&host, "/a", file.len()), resolver).await;

        let (status, _, body) = ask(&proxy, "GET", None).await;
        assert_eq!(status, 200);
        assert!(body == *file);
        assert_eq!(host.hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn requests_that_hit_a_lapsed_url_share_one_new_lookup() {
        let file = data(300_000);
        let host = host(Arc::clone(&file), |request| {
            if request.path == "/old" {
                Reply::Status(403)
            } else {
                Reply::Serve
            }
        })
        .await;
        let port = host.port;
        let (resolver, calls) = resolver(Arc::new(move || {
            resolved(format!("http://127.0.0.1:{port}/new"), 300_000)
        }));
        let proxy = proxy(upstream(&host, "/old", file.len()), resolver).await;

        let (first, second) = tokio::join!(
            ask(&proxy, "GET", Some("bytes=0-99")),
            ask(&proxy, "GET", Some("bytes=1000-1099")),
        );
        assert_eq!((first.0, second.0), (206, 206));
        assert_eq!(first.2, file[0..100]);
        assert_eq!(second.2, file[1000..1100]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!proxy.is_abandoned());
    }

    #[tokio::test]
    async fn a_stream_that_stays_forbidden_is_given_up_on() {
        let file = data(300_000);
        let host = host(Arc::clone(&file), |_| Reply::Status(403)).await;
        let port = host.port;
        let (resolver, calls) = resolver(Arc::new(move || {
            resolved(format!("http://127.0.0.1:{port}/fresh"), 300_000)
        }));
        let proxy = proxy(upstream(&host, "/old", file.len()), resolver).await;

        let (status, _, body) = ask(&proxy, "GET", Some("bytes=0-99")).await;
        assert_eq!(status, 503);
        assert!(body.is_empty());
        assert!(proxy.is_abandoned());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // From now on it answers at once, without asking YouTube or the host.
        let hits = host.hits.load(Ordering::SeqCst);
        assert_eq!(ask(&proxy, "GET", Some("bytes=0-99")).await.0, 503);
        assert_eq!(ask(&proxy, "GET", None).await.0, 503);
        assert_eq!(ask(&proxy, "HEAD", None).await.0, 503);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(host.hits.load(Ordering::SeqCst), hits);
    }

    #[tokio::test]
    async fn a_cut_off_visionos_stream_gets_one_more_try_before_it_is_given_up() {
        let file = data(300_000);
        let host = host(Arc::clone(&file), |_| Reply::Status(403)).await;
        let port = host.port;
        let (resolver, calls) = resolver(Arc::new(move || {
            let mut fresh = resolved(format!("http://127.0.0.1:{port}/fresh"), 300_000);
            fresh.is_visionos = true;
            fresh
        }));
        let mut visionos = upstream(&host, "/old", file.len());
        visionos.is_visionos = true;
        let proxy = proxy(visionos, resolver).await;

        assert_eq!(ask(&proxy, "GET", Some("bytes=0-99")).await.0, 503);
        assert!(proxy.is_abandoned());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_new_url_for_a_different_stream_is_given_up_on() {
        let different: [(&str, Change); 4] = [
            ("length", |fresh| fresh.length += 1),
            ("mime", |fresh| fresh.mime = "audio/mp4".to_owned()),
            ("itag", |fresh| fresh.itag = Some(140)),
            ("live", |fresh| fresh.live = true),
        ];
        for (what, change) in different {
            let file = data(300_000);
            let host = host(Arc::clone(&file), |request| {
                if request.path == "/old" {
                    Reply::Status(403)
                } else {
                    Reply::Serve
                }
            })
            .await;
            let port = host.port;
            let (resolver, calls) = resolver(Arc::new(move || {
                let mut fresh = resolved(format!("http://127.0.0.1:{port}/new"), 300_000);
                change(&mut fresh);
                fresh
            }));
            let proxy = proxy(upstream(&host, "/old", file.len()), resolver).await;

            assert_eq!(
                ask(&proxy, "GET", Some("bytes=0-99")).await.0,
                503,
                "{what}"
            );
            assert!(proxy.is_abandoned(), "{what}");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{what}");
        }
    }

    #[tokio::test]
    async fn a_failing_first_range_is_a_bad_gateway_not_a_half_answer() {
        let file = data(300_000);
        let cases: [(&str, Reply); 4] = [
            ("server error", Reply::Status(500)),
            ("range ignored", Reply::Ignore),
            ("closed before a byte", Reply::Cut(0)),
            ("not found", Reply::Status(404)),
        ];
        for (what, reply) in cases {
            let host = host(Arc::clone(&file), move |_| reply).await;
            let (resolver, _) = resolver(same_stream());
            let proxy = proxy(upstream(&host, "/a", file.len()), resolver).await;

            let (status, head, body) = ask(&proxy, "GET", Some("bytes=0-99")).await;
            assert_eq!(status, 502, "{what}");
            assert!(!head.contains("Content-Range"), "{what}");
            assert!(body.is_empty(), "{what}");
            assert!(!proxy.is_abandoned(), "{what}");
        }
    }

    #[tokio::test]
    async fn a_range_that_breaks_off_continues_from_the_last_byte_sent() {
        let file = data(700_000);
        let host = host(Arc::clone(&file), |request| {
            if request.number == 0 {
                Reply::Cut(300_000)
            } else {
                Reply::Serve
            }
        })
        .await;
        let (resolver, _) = resolver(same_stream());
        let proxy = proxy(upstream(&host, "/a", file.len()), resolver).await;

        let (status, _, body) = ask(&proxy, "GET", None).await;
        assert_eq!(status, 200);
        assert!(body == *file, "the body must be the file, in order, once");
        assert_eq!(host.hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_host_that_sends_too_much_is_cut_at_the_range() {
        let file = data(300_000);
        let host = host(Arc::clone(&file), |_| Reply::Extra(10_000)).await;
        let (resolver, _) = resolver(same_stream());
        let proxy = proxy(upstream(&host, "/a", file.len()), resolver).await;

        let (status, _, body) = ask(&proxy, "GET", Some("bytes=0-999")).await;
        assert_eq!(status, 206);
        assert_eq!(body.len(), 1000);
        assert_eq!(body, file[0..1000]);

        let (_, _, whole) = ask(&proxy, "GET", None).await;
        assert!(whole == *file);
    }

    #[test]
    fn the_stream_converts_from_what_was_resolved() {
        let upstream = Upstream::from(&resolved("u".to_owned(), 7));
        assert_eq!(upstream.length, 7);
        assert_eq!(upstream.user_agent, resolve::IOS_PRODUCER_USER_AGENT);
        assert_eq!(upstream.itag, Some(251));
        assert!(!upstream.is_visionos);
    }
}
