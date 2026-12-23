//! Serves files from disk to a receiver over HTTP.
//!
//! A Cast receiver or DLNA renderer is given a URL and fetches the file
//! itself ([`crate::media`] hands it over). Unlike the live stream of
//! `nd_core::stream_server`, a file:
//!
//! - must support `Range`: receivers seek by byte range, and some firmware
//!   opens the file with a range request before playing at all;
//! - is finite: the response carries a `Content-Length` and ends;
//! - is served more than once: the receiver reconnects when it seeks, so the
//!   server stays up for the whole session.
//!
//! A receiver may stop reading a file for as long as a pause lasts, so an
//! idle file connection is only closed to make room for another.
//!
//! Anything reachable here is the person's own files. The path carries a
//! random token, only the receiver's IP is answered, and the URL names an
//! index into the list the session was started with, never a path: there is
//! no filename to normalise, so directory traversal cannot be expressed.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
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

/// Copy buffer. Large enough that a film is not sent in tiny writes, small
/// enough not to hold a megabyte per connection.
const CHUNK: usize = 64 * 1024;

/// Connections answered at once.
const MAX_CLIENTS: usize = 16;
/// How long a receiver takes nothing before its connection may be closed to
/// make room for another.
const STALL: Duration = Duration::from_secs(5);

pub use nd_core::media::MediaKind;

/// A file that can be sent, with everything the receiver needs to know.
#[derive(Clone, Debug)]
pub struct MediaFile {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub content_type: &'static str,
    /// Size in bytes when the file was chosen.
    pub size: u64,
    /// Whether a Chromecast can fetch this file as it is; otherwise it is
    /// decoded here and streamed. See [`Self::check_streams`].
    pub native: bool,
    /// The tracks to send, as chosen in the player that sent the file.
    pub tracks: nd_core::media::TrackChoice,
    /// Whether a chosen subtitle track is text, which a Chromecast draws
    /// itself; see [`Self::cast_fetches`].
    pub text_subtitle: bool,
    /// How a Matroska film a Chromecast decodes but cannot open goes as HLS
    /// segments ([`Self::plan_remux`]).
    pub remux: Option<Arc<nd_core::remux::RemuxPlan>>,
}

impl MediaFile {
    /// Describes a file a receiver plays, or explains why none can.
    ///
    /// The extension decides only whether the file is media at all: formats
    /// the Default Media Receiver fetches are marked native, and the rest
    /// (`.mkv`, `.avi`…) go through the decoding path DLNA and screen
    /// mirroring use. [`Self::check_streams`] reads the codecs.
    ///
    /// # Errors
    ///
    /// The message for the person when the extension is of no format this
    /// computer plays.
    pub fn inspect(path: &Path) -> std::result::Result<Self, String> {
        let extension = extension(path);
        let (format, native) = match native_format(&extension) {
            Some(format) => (format, true),
            None => (
                decodable_format(&extension).ok_or_else(|| unplayable(&extension))?,
                false,
            ),
        };
        Self::describe(path, format, native)
    }

    /// Whether the name says a photo, video or music [`Self::inspect`] takes.
    pub fn names_media(path: &Path) -> bool {
        let extension = extension(path);
        native_format(&extension).is_some() || decodable_format(&extension).is_some()
    }

    /// Marks the file for decoding when a stream inside is one a Chromecast
    /// does not play, such as AV1 in a `.webm`. Blocking: it reads the
    /// file's headers, for up to five seconds.
    pub fn check_streams(mut self) -> Self {
        if self.native
            && self.kind != MediaKind::Photo
            && nd_core::media::cast_plays_streams(&nd_core::media::MediaSource::File(
                self.path.clone(),
            )) == Some(false)
        {
            self.native = false;
        }
        self.plan_remux();
        self
    }

    /// Plans sending a Matroska film as HLS segments with the chosen sound,
    /// the picture copied: a Chromecast decodes its H.264 but cannot open
    /// the container. Blocking: it reads the file's index.
    pub fn plan_remux(&mut self) {
        self.remux = (!self.native
            && self.kind == MediaKind::Video
            && matches!(extension(&self.path).as_str(), "mkv" | "mk3d"))
        .then(|| nd_core::remux::RemuxPlan::new(&self.path, self.tracks.audio))
        .flatten()
        .map(Arc::new);
    }

    fn describe(
        path: &Path,
        (kind, content_type): (MediaKind, &'static str),
        native: bool,
    ) -> std::result::Result<Self, String> {
        let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("not a regular file".into());
        }
        Ok(Self {
            path: path.to_path_buf(),
            kind,
            content_type,
            size: metadata.len(),
            native,
            tracks: nd_core::media::TrackChoice::default(),
            text_subtitle: false,
            remux: None,
        })
    }

    /// Whether a receiver can fetch this file as it is: it plays a file's
    /// first audio track and no subtitle, so any other choice is decoded here.
    pub fn plays_natively(&self) -> bool {
        self.native && self.tracks.is_default()
    }

    /// Whether a Chromecast can fetch this file as it is: the first audio
    /// track, and a subtitle only as text, which it is sent beside the file
    /// and draws itself.
    pub fn cast_fetches(&self) -> bool {
        let subtitle_as_text = match &self.tracks.subtitle {
            None | Some(nd_core::media::Subtitle::File(_)) => true,
            Some(nd_core::media::Subtitle::Track(_)) => self.text_subtitle,
        };
        let as_it_is = self.native && self.tracks.audio == Some(0);
        subtitle_as_text && (as_it_is || self.remux.is_some())
    }

    /// The content type a Chromecast is told: the file's, or HLS for a film
    /// sent as segments.
    pub fn cast_content_type(&self) -> &'static str {
        if self.remux.is_some() {
            "application/x-mpegURL"
        } else {
            self.content_type
        }
    }

    /// The name to show on the receiver.
    pub fn title(&self) -> String {
        self.path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("File")
            .to_string()
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The Default Media Receiver's supported formats. Anything outside them
/// fails on the device, so it is decoded here instead.
fn native_format(extension: &str) -> Option<(MediaKind, &'static str)> {
    Some(match extension {
        "jpg" | "jpeg" => (MediaKind::Photo, "image/jpeg"),
        "png" => (MediaKind::Photo, "image/png"),
        "gif" => (MediaKind::Photo, "image/gif"),
        "webp" => (MediaKind::Photo, "image/webp"),
        "bmp" => (MediaKind::Photo, "image/bmp"),
        "mp4" | "m4v" => (MediaKind::Video, "video/mp4"),
        "webm" => (MediaKind::Video, "video/webm"),
        "mp3" => (MediaKind::Music, "audio/mpeg"),
        "m4a" => (MediaKind::Music, "audio/mp4"),
        "aac" => (MediaKind::Music, "audio/aac"),
        "wav" => (MediaKind::Music, "audio/wav"),
        "ogg" | "opus" => (MediaKind::Music, "audio/ogg"),
        "flac" => (MediaKind::Music, "audio/flac"),
        _ => return None,
    })
}

/// Containers only the decoding path plays.
fn decodable_format(extension: &str) -> Option<(MediaKind, &'static str)> {
    Some(match extension {
        "mkv" | "avi" | "mov" | "ts" | "m2ts" | "mts" | "wmv" | "flv" | "mpg" | "mpeg" | "3gp"
        | "ogv" | "vob" => (MediaKind::Video, "video/x-matroska"),
        "mka" | "wma" | "ape" | "aiff" | "aif" | "wv" | "ac3" | "dts" | "mp2" | "m4b" => {
            (MediaKind::Music, "audio/x-matroska")
        }
        _ => return None,
    })
}

fn unplayable(extension: &str) -> String {
    if extension.is_empty() {
        "a file with no extension".to_string()
    } else {
        format!(".{extension} is not a format this receiver plays")
    }
}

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

/// The path, after the token, of the first file's subtitles.
const SUBTITLES_PATH: &str = "subtitles.vtt";

impl Drop for FileServer {
    fn drop(&mut self) {
        // The receiver keeps the connection open between items; without this
        // the listener would outlive the session that owns it.
        self.task.abort();
    }
}

impl FileServer {
    /// Binds on the interface that reaches `receiver` and starts serving.
    ///
    /// `port` of `0` lets the system choose. A fixed port exists for people who
    /// open one by hand on a firewall the application cannot manage.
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

        let task = tokio::spawn({
            let token = token.clone();
            let subtitles = subtitles.clone();
            let files = files.clone();
            async move {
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
                    // Only the receiver this session serves. Logged once at
                    // warning level, so a LAN peer cannot flood the journal.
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
                        // Wakes the connection that stalled first, or the
                        // next one to stall when none has.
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
                        let served =
                            serve_one(stream, &files, &token, &subtitles, &sound_pass, &stalled);
                        if let Err(err) = served.await {
                            tracing::debug!(%err, "a file request failed");
                        }
                    });
                }
            }
        });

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
        write_bounded(&mut stream, METHOD_NOT_ALLOWED).await?;
        return Ok(());
    }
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
    let requested = request
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("range").then_some(value.trim())
        })
        .filter(|_| method == "GET");
    let Ok(range) = requested.map_or(Ok(None), |value| parse_range(value, total)) else {
        let header = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        write_bounded(&mut stream, header.as_bytes()).await?;
        return Ok(());
    };
    write_bounded(&mut stream, response_head(file, range, total).as_bytes()).await?;
    // A HEAD asks what the file is, not for the file. Some firmware sends one
    // before deciding whether it can play the item.
    if method == "HEAD" {
        return Ok(());
    }
    let start = range.map_or(0, |(start, _)| start);
    let length = range.map_or(total, |(start, end)| end - start + 1);
    send_bytes(&mut handle, &mut stream, start, length, stalled).await
}

/// The status line and headers for the whole file or one range of it.
fn response_head(file: &MediaFile, range: Option<(u64, u64)>, total: u64) -> String {
    let (status, length, content_range) = match range {
        Some((start, end)) => (
            "206 Partial Content",
            end - start + 1,
            format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
        ),
        None => ("200 OK", total, String::new()),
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
    let mut remaining = length;
    let mut buffer = vec![0u8; CHUNK];
    while remaining > 0 {
        let want = remaining.min(CHUNK as u64) as usize;
        let read = handle
            .read(&mut buffer[..want])
            .await
            .map_err(|e| NdError::Network(e.to_string()))?;
        if read == 0 {
            return Err(NdError::Network(
                "file truncated during HTTP transfer".into(),
            ));
        }
        if let Err(err) = write_media(stream, &buffer[..read], stalled).await {
            tracing::debug!(%err, "the receiver stopped the transfer");
            break;
        }
        remaining -= read as u64;
    }
    Ok(())
}

/// Whether `target` asks for the subtitles, with the session's token.
fn is_subtitles(target: &str, token: &str) -> bool {
    let path = target.split('?').next().unwrap_or(target);
    path.strip_prefix('/')
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(given, name)| {
            name == SUBTITLES_PATH && nd_core::secret::same_secret(given, token)
        })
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

/// A part of a film sent as HLS segments.
enum SegmentPart {
    Playlist,
    Segment(usize),
}

/// `/{token}/{index}/index.m3u8` or `/{token}/{index}/{n}.ts`.
fn parse_segment_target(target: &str, token: &str) -> Option<(usize, SegmentPart)> {
    let path = target.split('?').next().unwrap_or(target);
    let mut parts = path.strip_prefix('/')?.split('/');
    let (given, index, name) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !nd_core::secret::same_secret(given, token) {
        return None;
    }
    let part = match name {
        "index.m3u8" => SegmentPart::Playlist,
        name => SegmentPart::Segment(name.strip_suffix(".ts")?.parse().ok()?),
    };
    Some((index.parse().ok()?, part))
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
            let (plan, path) = (plan.clone(), file.path.clone());
            let sound_pass = sound_pass.clone();
            // A receiver that seeks gives up the segment it asked for: the cut
            // stops when this request does.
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
            let cut = tokio::select! {
                cut = cutting => cut,
                () = peer_gone(stream) => return Ok(()),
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

/// Extracts the file's index from `/<token>/<index>`.
///
/// Returns `None` for anything else, including a correct token with junk after
/// it. There is no filename in this path by design: the index is looked up in a
/// list fixed when the session started.
fn parse_target(target: &str, token: &str) -> Option<usize> {
    let path = target.split('?').next().unwrap_or(target);
    let rest = path.strip_prefix('/')?;
    let (given, index) = rest.split_once('/')?;
    if !nd_core::secret::same_secret(given, token) {
        return None;
    }
    index.parse().ok()
}

/// A valid byte range with nothing of the file in it.
#[derive(Debug, PartialEq)]
struct Unsatisfiable;

/// The first and last byte a `Range` header asks for. `None` for one this
/// server answers with the whole file, as RFC 9110 (14.2) has it for another
/// unit, a malformed range and, by choice, several ranges at once.
fn parse_range(value: &str, size: u64) -> std::result::Result<Option<(u64, u64)>, Unsatisfiable> {
    let Some((unit, range)) = value.split_once('=') else {
        return Ok(None);
    };
    let Some((start, end)) = range.split_once('-') else {
        return Ok(None);
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Ok(None);
    }
    let (start, end) = (start.trim(), end.trim());
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(start) || !digits(end) || (start.is_empty() && end.is_empty()) {
        return Ok(None);
    }
    // Digits past `u64` are past the end of any file.
    let number = |text: &str| text.parse::<u64>().unwrap_or(u64::MAX);
    if start.is_empty() {
        return match number(end) {
            0 => Err(Unsatisfiable),
            _ if size == 0 => Ok(None),
            suffix => Ok(Some((size.saturating_sub(suffix), size - 1))),
        };
    }
    let start = number(start);
    let end = if end.is_empty() {
        u64::MAX
    } else {
        number(end)
    };
    if start > end {
        return Ok(None);
    }
    if start >= size {
        return Err(Unsatisfiable);
    }
    Ok(Some((start, end.min(size - 1))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect_fixture(path: &Path) -> std::result::Result<MediaFile, String> {
        static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let name = path.file_name().unwrap();
        // One folder per call: the tests run in parallel in one process, and
        // two of them may inspect the same name.
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nd-file-test-{}-{call}-{}",
            std::process::id(),
            name.to_string_lossy()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, []).unwrap();
        let result = MediaFile::inspect(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        result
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
        let url = server.url(0);
        let (authority, target) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        (server, authority.into(), target.into(), path)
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
        let mut client = TcpStream::connect(authority).await.unwrap();
        client
            .write_all(format!("GET /{target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.contains("Content-Length: 0\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\n"));
        std::fs::remove_file(path).unwrap();
    }

    async fn fetch(authority: &str, request: &str) -> String {
        let mut client = TcpStream::connect(authority).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        response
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
            Duration::from_secs(20),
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

    #[tokio::test]
    async fn segments_refuse_other_methods() {
        use gstreamer::prelude::*;
        nd_core::pipeline::init().unwrap();
        let folder = crate::identity::test_store("segments");
        std::fs::create_dir_all(&folder).unwrap();
        let film = folder.join("film.mkv");
        let writer = gstreamer::parse::launch(&format!(
            "videotestsrc num-buffers=150 \
             ! video/x-raw,width=160,height=120,framerate=25/1,format=I420 \
             ! x264enc key-int-max=50 ! h264parse ! matroskamux ! filesink location=\"{}\"",
            film.display()
        ))
        .unwrap();
        writer.set_state(gstreamer::State::Playing).unwrap();
        writer
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gstreamer::ClockTime::from_seconds(20),
                &[gstreamer::MessageType::Eos],
            )
            .expect("the film is written");
        writer.set_state(gstreamer::State::Null).unwrap();
        let film = MediaFile::inspect(&film).unwrap().check_streams();
        assert!(film.remux.is_some(), "the film goes as segments");
        let server = FileServer::start("127.0.0.1".parse().unwrap(), 0, vec![film])
            .await
            .unwrap();
        let url = server.url(0);
        let (authority, playlist) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        for part in [playlist, &playlist.replace("index.m3u8", "0.ts")] {
            let request = format!("POST /{part} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let answer = fetch(authority, &request).await;
            assert!(answer.starts_with("HTTP/1.1 405 "), "{part}: {answer}");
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
        let url = server.url(0);
        let (authority, target) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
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

    #[test]
    fn wrong_token_gets_no_file() {
        assert_eq!(parse_target("/abc123/2", "abc123"), Some(2));
        assert_eq!(parse_target("/wrong/2", "abc123"), None);
        assert_eq!(parse_target("/abc123", "abc123"), None);
        assert_eq!(parse_target("/", "abc123"), None);
        // The parts of a film sent as segments.
        assert!(parse_segment_target("/abc123/2/0.ts", "abc123").is_some());
        for refused in [
            "/wrong/2/0.ts",
            "/wrong/2/index.m3u8",
            "/abc123/2/0.ts/x",
            "/abc123/2/0.mp4",
        ] {
            assert!(
                parse_segment_target(refused, "abc123").is_none(),
                "{refused}"
            );
        }
    }

    #[test]
    fn only_indexes_are_served() {
        // The point of indexing: there is no filename to escape from. Each of
        // these is simply not a number, so it addresses nothing.
        for attack in [
            "/abc123/../../etc/passwd",
            "/abc123/%2e%2e%2fetc%2fpasswd",
            "/abc123//etc/passwd",
            "/abc123/~/.ssh/id_rsa",
        ] {
            assert_eq!(
                parse_target(attack, "abc123"),
                None,
                "{attack} must not address anything"
            );
        }
    }

    #[test]
    fn query_string_keeps_the_index() {
        // Receivers append cache-busting parameters.
        assert_eq!(parse_target("/abc123/0?t=1699", "abc123"), Some(0));
    }

    #[test]
    fn seek_requests_the_file_rest() {
        let range = |start, end| Ok(Some((start, end)));
        assert_eq!(parse_range("bytes=0-99", 1000), range(0, 99));
        assert_eq!(parse_range("Bytes=500-", 1000), range(500, 999));
        assert_eq!(parse_range("bytes=-100", 1000), range(900, 999));
        assert_eq!(parse_range("bytes=-2000", 1000), range(0, 999));
        // Clamped to the file rather than refused: a receiver asking for more
        // than there is should get what there is.
        assert_eq!(parse_range("bytes=0-9999", 1000), range(0, 999));
        // RFC 9110, 14.1.2: nothing of the file is in these.
        for beyond in [
            "bytes=2000-3000",
            "bytes=1000-",
            "bytes=-0",
            "bytes=99999999999999999999-",
        ] {
            assert_eq!(parse_range(beyond, 1000), Err(Unsatisfiable), "{beyond}");
        }
        assert_eq!(parse_range("bytes=0-10", 0), Err(Unsatisfiable));
        // 14.2: ignored, the whole file is sent.
        for ignored in [
            "items=0-10",
            "bytes=900-100",
            "bytes=0-1,5-9",
            "bytes=x-",
            "bytes=-",
            "bytes",
        ] {
            assert_eq!(parse_range(ignored, 1000), Ok(None), "{ignored}");
        }
    }

    #[test]
    fn files_classified_by_receiver_support() {
        assert_eq!(
            inspect_fixture(Path::new("/tmp/holiday.JPG")).unwrap().kind,
            MediaKind::Photo,
            "the extension's case must not matter"
        );
        assert_eq!(
            inspect_fixture(Path::new("/tmp/film.mp4")).unwrap().kind,
            MediaKind::Video
        );
        assert_eq!(
            inspect_fixture(Path::new("/tmp/song.flac")).unwrap().kind,
            MediaKind::Music
        );
        assert!(
            inspect_fixture(Path::new("/tmp/film.mp4"))
                .unwrap()
                .plays_natively()
        );
        // Only the decoding path plays it.
        let decoded = inspect_fixture(Path::new("/tmp/film.mkv")).unwrap();
        assert_eq!(decoded.kind, MediaKind::Video);
        assert!(!decoded.plays_natively());
        let raw_aac = inspect_fixture(Path::new("/tmp/song.aac")).unwrap();
        assert_eq!(raw_aac.content_type, "audio/aac");
        assert!(inspect_fixture(Path::new("/tmp/notes.txt")).is_err());
        assert!(inspect_fixture(Path::new("/tmp/notes")).is_err());
    }

    #[test]
    fn folder_with_media_name_refused() {
        let folder = crate::identity::test_store("folder").join("film.mp4");
        std::fs::create_dir_all(&folder).unwrap();
        let inspected = MediaFile::inspect(&folder);
        std::fs::remove_dir_all(folder.parent().unwrap()).unwrap();
        assert!(inspected.is_err(), "{inspected:?}");
    }

    /// A Chromecast plays a file's first audio track and no subtitle.
    #[test]
    fn chosen_tracks_are_decoded_here() {
        let mut film = inspect_fixture(Path::new("/tmp/film.mp4")).unwrap();
        film.tracks.audio = Some(1);
        assert!(!film.plays_natively());
        film.tracks = nd_core::media::TrackChoice {
            subtitle: Some(nd_core::media::Subtitle::Track(0)),
            ..Default::default()
        };
        assert!(!film.plays_natively());
        film.tracks = nd_core::media::TrackChoice::default();
        assert!(film.plays_natively());
    }

    /// A Chromecast draws a subtitle sent as text, never one of pictures,
    /// and plays only a file's first sound.
    #[test]
    fn cast_fetches_text_subtitles() {
        use nd_core::media::{Subtitle, TrackChoice};
        let mut film = inspect_fixture(Path::new("/tmp/film.mp4")).unwrap();
        film.tracks = TrackChoice {
            subtitle: Some(Subtitle::File("/tmp/film.srt".into())),
            ..TrackChoice::default()
        };
        assert!(film.cast_fetches());
        assert!(
            !film.plays_natively(),
            "a DLNA television draws no text track"
        );
        film.tracks.subtitle = Some(Subtitle::Track(0));
        assert!(!film.cast_fetches(), "a subtitle of pictures is drawn here");
        film.text_subtitle = true;
        assert!(film.cast_fetches());
        film.tracks.audio = Some(1);
        assert!(!film.cast_fetches());
        let decoded = inspect_fixture(Path::new("/tmp/film.mkv")).unwrap();
        assert!(!decoded.cast_fetches());
    }

    #[test]
    fn title_drops_the_extension() {
        let file = inspect_fixture(Path::new("/tmp/Sunset at the lake.jpg")).unwrap();
        assert_eq!(file.title(), "Sunset at the lake");
    }
}
