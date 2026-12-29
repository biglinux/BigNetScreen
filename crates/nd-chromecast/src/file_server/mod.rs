//! Serves files from disk to a Cast receiver or DLNA renderer, which is given a
//! URL and fetches the file itself ([`crate::media`] hands it over). Unlike the
//! live stream of `nd_core::stream_server`, a file has a length, answers
//! `Range`, since receivers seek by it, and is served for the whole session: an
//! idle connection may be a pause, and is closed only to make room for another.
//!
//! The files are the person's own: the path carries a random token, only the
//! receiver's address is answered, and the URL names an index into the
//! session's list, never a path.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

mod media_file;
mod request;

pub use media_file::MediaFile;
pub use nd_core::media::MediaKind;

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use nd_core::remux::SoundPass;
use nd_core::{NdError, Result};

use nd_core::stream_server::{
    after_accept_error, local_ip_towards, read_request, request_line, write_bounded,
};
use nd_dlna::avtransport::FILE_FEATURES;
use request::{
    SUBTITLES_PATH, SegmentPart, is_subtitles, parse_range, parse_segment_target, parse_target,
};

/// Copy buffer. Large enough that a film is not sent in tiny writes, small
/// enough not to hold a megabyte per connection.
const CHUNK: usize = 64 * 1024;

/// Connections answered at once.
const MAX_CLIENTS: usize = 16;
/// How long a receiver takes nothing before its connection may be closed to
/// make room for another.
const STALL: Duration = Duration::from_secs(5);

/// An HTTP server for a fixed list of files, running until it is dropped.
pub struct FileServer {
    token: String,
    address: SocketAddr,
    /// The first file's subtitles in WebVTT, once they are read; see
    /// [`Self::publish_subtitles`].
    subtitles: Subtitles,
    files: Arc<Vec<MediaFile>>,
    task: tokio::task::JoinHandle<()>,
}

type Subtitles = Arc<std::sync::Mutex<Option<Arc<str>>>>;

impl Drop for FileServer {
    fn drop(&mut self) {
        // The receiver keeps the connection open between items; without this
        // the listener would outlive the session that owns it.
        self.task.abort();
    }
}

impl FileServer {
    /// Binds on the interface that reaches `receiver` and starts serving. A
    /// `port` of `0` lets the system choose; a fixed one is for people who open
    /// a port by hand on their firewall.
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] when no route leads to `receiver`, the port cannot
    /// be bound or no token can be made.
    pub async fn start(receiver: IpAddr, port: u16, files: Vec<MediaFile>) -> Result<Self> {
        let local = local_ip_towards(receiver)?;
        let listener = TcpListener::bind(SocketAddr::new(local, port))
            .await
            .map_err(|e| NdError::Network(format!("could not bind {local}:{port}: {e}")))?;
        let address = listener
            .local_addr()
            .map_err(|e| NdError::Network(e.to_string()))?;
        let token = nd_core::secret::random_token()?;
        tracing::info!(%address, count = files.len(), "serving media files");
        let files = Arc::new(files);
        let subtitles = Subtitles::default();

        let task = tokio::spawn(serve_clients(
            listener,
            receiver,
            token.clone(),
            files.clone(),
            subtitles.clone(),
        ));

        Ok(Self {
            token,
            address,
            subtitles,
            files,
            task,
        })
    }

    /// The URL of the file at `index`, for the receiver to fetch: the file,
    /// or the playlist of a film sent as segments.
    pub fn url(&self, index: usize) -> String {
        let remuxed = self
            .files
            .get(index)
            .is_some_and(|file| file.remux.is_some());
        let playlist = if remuxed { "/index.m3u8" } else { "" };
        format!("http://{}/{}/{index}{playlist}", self.address, self.token)
    }

    /// The URL of the first file's subtitles, answered once they are
    /// published.
    pub fn subtitles_url(&self) -> String {
        format!("http://{}/{}/{SUBTITLES_PATH}", self.address, self.token)
    }

    /// Serves `webvtt` as the first file's subtitles from now on.
    pub fn publish_subtitles(&self, webvtt: Arc<str>) {
        *self
            .subtitles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(webvtt);
    }
}

/// Answers `receiver`, [`MAX_CLIENTS`] requests at a time, until the task is
/// aborted.
async fn serve_clients(
    listener: TcpListener,
    receiver: IpAddr,
    token: String,
    files: Arc<Vec<MediaFile>>,
    subtitles: Subtitles,
) {
    let mut clients = tokio::task::JoinSet::new();
    let stalled = Arc::new(Notify::new());
    let sound_pass = Arc::new(SoundPass::default());
    let mut refused_any = false;
    loop {
        let accepted = tokio::select! {
            result = listener.accept() => result,
            _ = clients.join_next(), if !clients.is_empty() => continue,
        };
        let (stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                after_accept_error(&err).await;
                continue;
            }
        };
        // Only the receiver this session serves. Logged once at warning level,
        // so a LAN peer cannot flood the journal.
        if peer.ip() != receiver {
            if std::mem::replace(&mut refused_any, true) {
                tracing::debug!(%peer, "a request from outside the session was refused");
            } else {
                tracing::warn!(%peer, "a request from outside the session was refused");
            }
            continue;
        }
        while clients.try_join_next().is_some() {}
        if clients.len() >= MAX_CLIENTS {
            // Wakes the connection that stalled first, or the next one to
            // stall when none has.
            stalled.notify_one();
            clients.join_next().await;
            // Withdrawn when one ended by itself instead.
            let _ = futures::FutureExt::now_or_never(stalled.notified());
        }
        let files = files.clone();
        let token = token.clone();
        let subtitles = subtitles.clone();
        let stalled = stalled.clone();
        let sound_pass = sound_pass.clone();
        clients.spawn(async move {
            let served = serve_one(stream, &files, &token, &subtitles, &sound_pass, &stalled);
            if let Err(err) = served.await {
                tracing::debug!(%err, "a file request failed");
            }
        });
    }
}

/// Ends when the peer closes the connection, reading and dropping what it
/// sends meanwhile: the answer goes out with `Connection: close`.
async fn peer_gone(stream: &mut TcpStream) {
    let mut scratch = [0u8; 512];
    while let Ok(1..) = stream.read(&mut scratch).await {}
}

/// Sets its flag when dropped, as when the request holding it goes away.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// How many segments may be cut at once: each decodes and encodes, and a
/// receiver needs the one it plays and the next.
static SEGMENT_CUTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const METHOD_NOT_ALLOWED: &[u8] =
    b"HTTP/1.1 405 Method Not Allowed\r\nAllow: GET, HEAD\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Writes media to a receiver, which stops reading while it is paused: a
/// write that stalls ends only when the connection does, or when another
/// connection is told `stalled` to take its place.
async fn write_media(stream: &mut TcpStream, bytes: &[u8], stalled: &Notify) -> Result<()> {
    let write = stream.write_all(bytes);
    tokio::pin!(write);
    if let Ok(written) = tokio::time::timeout(STALL, &mut write).await {
        return written.map_err(NdError::network);
    }
    tokio::select! {
        written = &mut write => written.map_err(NdError::network),
        () = stalled.notified() => Err(NdError::Network(
            "a stalled connection gave its place to a new one".into(),
        )),
    }
}

/// Reads one request and answers it.
async fn serve_one(
    mut stream: TcpStream,
    files: &[MediaFile],
    token: &str,
    subtitles: &Subtitles,
    sound_pass: &Arc<SoundPass>,
    stalled: &Notify,
) -> Result<()> {
    let request = read_request(&mut stream).await?;
    let (method, target) =
        request_line(&request).ok_or_else(|| NdError::Protocol("malformed HTTP request".into()))?;
    if is_subtitles(target, token) {
        let webvtt = subtitles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        return serve_subtitles(&mut stream, method, webvtt.as_deref()).await;
    }

    if let Some((index, part)) = parse_segment_target(target, token)
        && let Some(file) = files.get(index)
        && let Some(plan) = &file.remux
    {
        return serve_remuxed(&mut stream, method, file, plan, part, sound_pass, stalled).await;
    }

    // A wrong token and an unknown index both get 404, so a protected file
    // cannot be told from a missing one.
    let Some(file) = parse_target(target, token).and_then(|index| files.get(index)) else {
        let _ = write_bounded(&mut stream, NOT_FOUND).await;
        return Ok(());
    };
    if method != "GET" && method != "HEAD" {
        return write_bounded(&mut stream, METHOD_NOT_ALLOWED).await;
    }
    let range = request
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("range").then_some(value.trim())
        })
        .filter(|_| method == "GET");
    serve_file(&mut stream, method, file, range, stalled).await
}

/// Answers a GET or HEAD of `file` as it is, whole or the `Range` asked for.
async fn serve_file(
    stream: &mut TcpStream,
    method: &str,
    file: &MediaFile,
    range: Option<&str>,
    stalled: &Notify,
) -> Result<()> {
    // Non-blocking, so a file swapped for a FIFO since it was chosen opens at
    // once and is refused below instead of holding a blocking thread forever.
    let mut handle = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&file.path)
        .await
        .map_err(|e| NdError::Network(format!("could not open file: {e}")))?;
    let metadata = handle
        .metadata()
        .await
        .map_err(|e| NdError::Network(e.to_string()))?;
    if !metadata.is_file() {
        return Err(NdError::Network("not a regular file".into()));
    }
    let total = metadata.len();
    let Ok(range) = range.map_or(Ok(None), |value| parse_range(value, total)) else {
        let header = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return write_bounded(stream, header.as_bytes()).await;
    };
    let length = range.map_or(total, |(start, end)| {
        end.saturating_sub(start).saturating_add(1)
    });
    write_bounded(stream, response_head(file, range, length, total).as_bytes()).await?;
    // A HEAD asks what the file is, not for the file. Some firmware sends one
    // before deciding whether it can play the item.
    if method == "HEAD" {
        return Ok(());
    }
    let start = range.map_or(0, |(start, _)| start);
    send_bytes(&mut handle, stream, start, length, stalled).await
}

/// The status line and headers for the `length` bytes of the whole file, or of
/// one range of it.
fn response_head(file: &MediaFile, range: Option<(u64, u64)>, length: u64, total: u64) -> String {
    let (status, content_range) = match range {
        Some((start, end)) => (
            "206 Partial Content",
            format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
        ),
        None => ("200 OK", String::new()),
    };
    format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {}\r\n\
         Content-Length: {length}\r\n\
         {content_range}\
         Accept-Ranges: bytes\r\n\
         transferMode.dlna.org: Streaming\r\n\
         contentFeatures.dlna.org: {FILE_FEATURES}\r\n\
         Connection: close\r\n\r\n",
        file.content_type
    )
}

/// Copies `length` bytes from `start`. A receiver that stops watching closes
/// the socket; that ends the transfer and is not a fault.
async fn send_bytes(
    handle: &mut tokio::fs::File,
    stream: &mut TcpStream,
    start: u64,
    length: u64,
    stalled: &Notify,
) -> Result<()> {
    handle
        .seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| NdError::Network(e.to_string()))?;
    let mut content = handle.take(length);
    let mut buffer = Vec::with_capacity(CHUNK);
    while content.limit() > 0 {
        buffer.clear();
        let read = content
            .read_buf(&mut buffer)
            .await
            .map_err(|e| NdError::Network(e.to_string()))?;
        if read == 0 {
            return Err(NdError::Network(
                "file truncated during HTTP transfer".into(),
            ));
        }
        if let Err(err) = write_media(stream, &buffer, stalled).await {
            tracing::debug!(%err, "the receiver stopped the transfer");
            break;
        }
    }
    Ok(())
}

/// Answers a request for the subtitles. The receiver's player fetches them
/// from its own web origin, so the answer allows any.
async fn serve_subtitles(stream: &mut TcpStream, method: &str, webvtt: Option<&str>) -> Result<()> {
    let head = |status: &str, length: usize| {
        format!(
            "HTTP/1.1 {status}\r\n\
             Content-Type: text/vtt; charset=utf-8\r\n\
             Content-Length: {length}\r\n\
             Access-Control-Allow-Origin: *\r\n\
             Connection: close\r\n\r\n"
        )
    };
    let Some(webvtt) = webvtt.filter(|_| method == "GET" || method == "HEAD") else {
        return write_bounded(stream, head("404 Not Found", 0).as_bytes()).await;
    };
    write_bounded(stream, head("200 OK", webvtt.len()).as_bytes()).await?;
    if method == "GET" {
        write_bounded(stream, webvtt.as_bytes()).await?;
    }
    Ok(())
}

/// Cuts segment `index` of the film at `path`. `None` once the receiver gives
/// up the request, as when it seeks: the cut stops with it.
async fn cut_segment(
    stream: &mut TcpStream,
    path: &Path,
    plan: &Arc<nd_core::remux::RemuxPlan>,
    index: usize,
    sound_pass: &Arc<SoundPass>,
) -> Option<Result<Vec<u8>>> {
    let (plan, path) = (plan.clone(), path.to_path_buf());
    let sound_pass = sound_pass.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(cancel.clone());
    let cutting = async {
        let permit = SEGMENT_CUTS
            .acquire()
            .await
            .map_err(|err| NdError::Protocol(err.to_string()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            plan.segment(&path, index, &sound_pass, &cancel)
        })
        .await
        .map_err(|err| NdError::Protocol(err.to_string()))?
    };
    tokio::select! {
        cut = cutting => Some(cut),
        () = peer_gone(stream) => None,
    }
}

/// Answers for a film sent as HLS segments: its playlist, or a segment cut
/// from the file on request. The receiver's player fetches both from its
/// own web origin, so the answer allows any.
async fn serve_remuxed(
    stream: &mut TcpStream,
    method: &str,
    file: &MediaFile,
    plan: &Arc<nd_core::remux::RemuxPlan>,
    part: SegmentPart,
    sound_pass: &Arc<SoundPass>,
    stalled: &Notify,
) -> Result<()> {
    if method != "GET" && method != "HEAD" {
        return write_bounded(stream, METHOD_NOT_ALLOWED).await;
    }
    let (content_type, body) = match part {
        SegmentPart::Playlist => ("application/x-mpegURL", Ok(plan.playlist().into_bytes())),
        SegmentPart::Segment(index) => {
            let Some(cut) = cut_segment(stream, &file.path, plan, index, sound_pass).await else {
                return Ok(());
            };
            ("video/mp2t", cut)
        }
    };
    let body = match body {
        Ok(body) => body,
        Err(err) => {
            tracing::warn!(%err, "a segment could not be cut");
            return write_bounded(stream, NOT_FOUND).await;
        }
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    write_bounded(stream, head.as_bytes()).await?;
    if method == "GET" {
        // By chunks, as files are: whether a receiver stalled is told per
        // write, and a segment of several megabytes takes long on a slow link.
        for chunk in body.chunks(CHUNK) {
            write_media(stream, chunk, stalled).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The host and port of `url`, and the rest after the slash.
    fn split_url(url: &str) -> (String, String) {
        let (authority, target) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        (authority.into(), target.into())
    }

    /// The answer to a GET of `url`: its head and body.
    pub(crate) async fn get(url: &str) -> Vec<u8> {
        let (authority, target) = split_url(url);
        let request = format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        answer(&authority, &request).await
    }

    async fn answer(authority: &str, request: &str) -> Vec<u8> {
        let mut client = TcpStream::connect(authority).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        // Of a segment too, which is cut first.
        tokio::time::timeout(Duration::from_secs(20), client.read_to_end(&mut answer))
            .await
            .expect("the connection closes")
            .unwrap();
        answer
    }

    async fn fetch(authority: &str, request: &str) -> String {
        String::from_utf8(answer(authority, request).await).unwrap()
    }

    async fn fixture(bytes: &[u8], label: &str) -> (FileServer, String, String, PathBuf) {
        let path = std::env::temp_dir().join(format!("nd-http-{}-{label}.mp4", std::process::id()));
        std::fs::write(&path, bytes)
            .unwrap_or_else(|err| panic!("could not write fixture {}: {err}", path.display()));
        let server = FileServer::start(
            "127.0.0.1".parse().unwrap(),
            0,
            vec![MediaFile::inspect(&path).unwrap()],
        )
        .await
        .unwrap();
        let (authority, target) = split_url(&server.url(0));
        (server, authority, target, path)
    }

    /// The subtitles answer only once published, with the token, and to any
    /// web origin: the receiver's player fetches them from its own.
    #[tokio::test]
    async fn subtitles_served_once_published() {
        let (server, authority, target, path) = fixture(b"film", "subtitles").await;
        let token = target.split('/').next().unwrap();
        let request = format!("GET /{token}/subtitles.vtt HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let early = fetch(&authority, &request).await;
        assert!(early.starts_with("HTTP/1.1 404"), "{early}");
        server.publish_subtitles("WEBVTT\n".into());
        let served = fetch(&authority, &request).await;
        assert!(served.starts_with("HTTP/1.1 200 OK\r\n"), "{served}");
        assert!(
            served.contains("Content-Type: text/vtt; charset=utf-8\r\n"),
            "{served}"
        );
        assert!(
            served.contains("Access-Control-Allow-Origin: *\r\n"),
            "{served}"
        );
        assert!(served.ends_with("\r\n\r\nWEBVTT\n"), "{served}");
        let wrong = fetch(
            &authority,
            "GET /wrong-token/subtitles.vtt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(wrong.starts_with("HTTP/1.1 404"), "{wrong}");
        assert_eq!(
            server.subtitles_url(),
            format!("http://{authority}/{token}/subtitles.vtt")
        );
        std::fs::remove_file(path).unwrap();
    }

    /// A media file replaced by a FIFO after it was chosen is refused at once.
    #[tokio::test]
    async fn swapped_fifo_is_refused() {
        let (_server, authority, target, path) = fixture(b"x", "fifo").await;
        std::fs::remove_file(&path).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        let response = fetch(
            &authority,
            &format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert!(response.is_empty(), "{response}");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn empty_file_has_zero_content_length() {
        let (_server, authority, target, path) = fixture(b"", "empty").await;
        let request = format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let response = fetch(&authority, &request).await;
        assert!(response.contains("Content-Length: 0\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn range_and_head_requests_answered() {
        let (_server, authority, target, path) = fixture(b"0123456789", "range").await;
        let range = fetch(
            &authority,
            &format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=2-5\r\n\r\n"),
        )
        .await;
        assert!(
            range.starts_with("HTTP/1.1 206 Partial Content\r\n"),
            "{range}"
        );
        assert!(range.contains("Content-Length: 4\r\n"), "{range}");
        assert!(range.contains("Content-Range: bytes 2-5/10\r\n"), "{range}");
        assert!(range.ends_with("\r\n\r\n2345"), "{range}");

        let head = fetch(
            &authority,
            &format!("HEAD /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("Content-Length: 10\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n"), "{head}");

        let beyond = fetch(
            &authority,
            &format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=20-\r\n\r\n"),
        )
        .await;
        assert!(beyond.starts_with("HTTP/1.1 416 "), "{beyond}");
        assert!(beyond.contains("Content-Range: bytes */10\r\n"), "{beyond}");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn other_methods_are_refused() {
        let (_server, authority, target, path) = fixture(b"film", "method").await;
        let answer = fetch(
            &authority,
            &format!("POST /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 405 "), "{answer}");
        std::fs::remove_file(path).unwrap();
    }

    /// Opens the film and reads nothing, as a television that pauses does.
    async fn stalled_client(authority: &str, target: &str) -> TcpStream {
        let mut client = TcpStream::connect(authority).await.unwrap();
        client
            .write_all(format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        client
    }

    /// How many bytes of head and body arrive until the connection ends.
    async fn received(client: &mut TcpStream) -> u64 {
        tokio::time::timeout(
            // A busy host takes its time over so many bytes.
            Duration::from_secs(90),
            tokio::io::copy(client, &mut tokio::io::sink()),
        )
        .await
        .expect("the transfer must end")
        .unwrap()
    }

    /// Far more than the kernel holds for a connection nobody reads.
    const LONG_FILM: u64 = 256 * 1024 * 1024;

    #[tokio::test]
    async fn paused_readers_keep_their_connections() {
        let (_server, authority, target, path) = fixture(b"", "paused").await;
        let film = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        film.set_len(LONG_FILM).unwrap();
        let mut first = stalled_client(&authority, &target).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut others = Vec::new();
        for _ in 1..MAX_CLIENTS {
            others.push(stalled_client(&authority, &target).await);
        }
        tokio::time::sleep(STALL + Duration::from_secs(2)).await;
        // Every place is taken: the oldest paused reader makes room.
        let range = "Range: bytes=0-3\r\n";
        let answer = fetch(
            &authority,
            &format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n{range}\r\n"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 206 "), "{answer}");
        assert!(received(&mut first).await < LONG_FILM);
        assert!(received(&mut others[0]).await > LONG_FILM);
        // A file cut short is not passed off as whole.
        film.set_len(1024).unwrap();
        assert!(received(&mut others[1]).await < LONG_FILM);
        std::fs::remove_file(path).unwrap();
    }

    /// A connection asked to give its place keeps it while it still moves.
    #[tokio::test]
    async fn short_pause_keeps_its_place() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut reader = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let stalled = Notify::new();
        stalled.notify_one();
        let bytes = vec![0; 32 * 1024 * 1024];
        let watching = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut taken = vec![0; bytes.len()];
            reader.read_exact(&mut taken).await.unwrap();
        };
        let (written, ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(write_media(&mut stream, &bytes, &stalled), watching)
        })
        .await
        .expect("the reader gets every byte");
        written.unwrap();
    }

    /// A place that came free by itself costs no paused reader its own.
    #[tokio::test]
    async fn closed_connection_makes_the_room() {
        let (_server, authority, target, path) = fixture(b"", "room").await;
        let film = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        film.set_len(LONG_FILM).unwrap();
        let mut paused = Vec::new();
        for _ in 0..MAX_CLIENTS {
            paused.push(stalled_client(&authority, &target).await);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let request =
            format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\n\r\n");
        let leaving = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(paused.pop());
        };
        let (answer, ()) = tokio::join!(fetch(&authority, &request), leaving);
        assert!(answer.starts_with("HTTP/1.1 206 "), "{answer}");
        tokio::time::sleep(STALL + Duration::from_secs(1)).await;
        for taken in futures::future::join_all(paused.iter_mut().map(received)).await {
            assert!(taken > LONG_FILM);
        }
        std::fs::remove_file(path).unwrap();
    }

    /// The receiver's player fetches both from its own web origin.
    #[tokio::test]
    async fn film_goes_as_a_playlist_and_its_segments() {
        let folder = crate::identity::test_store("segments");
        std::fs::create_dir_all(&folder).unwrap();
        let film = folder.join("film.mkv");
        nd_core::test_support::write(&format!(
            "videotestsrc num-buffers=150 \
             ! video/x-raw,width=160,height=120,framerate=25/1,format=I420 \
             ! x264enc key-int-max=50 ! h264parse ! matroskamux ! filesink location=\"{}\"",
            film.display()
        ));
        let film = MediaFile::inspect(&film).unwrap().check_streams();
        let server = FileServer::start("127.0.0.1".parse().unwrap(), 0, vec![film])
            .await
            .unwrap();
        let playlist = server.url(0);
        let segment = playlist.replace("index.m3u8", "0.ts");
        for (part, content_type, start) in [
            (&playlist, "application/x-mpegURL", &b"#EXTM3U\n"[..]),
            (&segment, "video/mp2t", b"\x47"),
        ] {
            let served = get(part).await;
            let head_end = served
                .windows(4)
                .position(|end| end == b"\r\n\r\n")
                .unwrap()
                + 4;
            let (head, body) = served.split_at(head_end);
            let head = String::from_utf8_lossy(head);
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{part}: {head}");
            for header in [
                format!("Content-Type: {content_type}\r\n"),
                format!("Content-Length: {}\r\n", body.len()),
                "Access-Control-Allow-Origin: *\r\n".into(),
            ] {
                assert!(head.contains(&header), "{part}: {head}");
            }
            assert!(body.starts_with(start), "{part}");

            let (authority, target) = split_url(part);
            let request = format!("POST /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let refused = fetch(&authority, &request).await;
            assert!(refused.starts_with("HTTP/1.1 405 "), "{part}: {refused}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn other_hosts_get_nothing() {
        // The file is for the receiver of the session only: a request from
        // any other address is dropped unanswered, token or not.
        let path = std::env::temp_dir().join(format!("nd-http-{}-foreign.mp4", std::process::id()));
        std::fs::write(&path, b"PRIVATE").unwrap();
        let server = FileServer::start(
            "127.0.0.2".parse().unwrap(),
            0,
            vec![MediaFile::inspect(&path).unwrap()],
        )
        .await
        .unwrap();
        let (authority, target) = split_url(&server.url(0));
        let mut client = TcpStream::connect(authority).await.unwrap();
        let _ = client
            .write_all(format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await;
        let mut response = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response))
            .await
            .expect("connection closes");
        assert_eq!(response, "");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn accepted_connections_close_with_server() {
        let (server, authority, target, path) = fixture(b"PRIVATE", "drop").await;
        let mut client = TcpStream::connect(authority).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(server);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = client
            .write_all(format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await;
        let mut response = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response))
            .await
            .expect("connection closes");
        assert!(!response.contains("PRIVATE"));
        std::fs::remove_file(path).unwrap();
    }
}
