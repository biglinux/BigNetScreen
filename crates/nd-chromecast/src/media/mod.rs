//! File queues and playback controls for media a player hands over: local
//! files and HTTP(S) URLs, played on a Cast receiver, a DLNA renderer, or
//! decoded here and streamed through any sink.
//!
//! [`MediaSession`] owns the queue and the commands; which device plays the
//! items, and how, is `cast_queue`, `upnp_queue` or `decoded_queue`.

mod cast_queue;
mod decoded_queue;
mod playing_item;
mod upnp_queue;

#[cfg(test)]
mod recording_sink;
#[cfg(test)]
mod television;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch};

use nd_core::media::{MediaCommand, MediaSource, PlaybackStart, PlaybackState};
use nd_core::sink::{Sink, UpnpRenderer};
use nd_core::{NdError, Result};
use nd_dlna::avtransport;
use nd_dlna::renderer::{Accepted, Renderer, accepts, accepts_film};

use crate::cast::{CastChannel, CastReceiver, DEFAULT_MEDIA_RECEIVER, Held};
use crate::file_server::{FileServer, MediaFile, MediaKind};
use cast_queue::CastQueue;
use decoded_queue::DecodedQueue;

/// How long a photo stays on screen before the queue moves on.
const PHOTO_SECONDS: u64 = 8;

/// One entry of a queue: a local file, or an HTTP(S) URL a player handed over.
#[derive(Clone)]
pub enum MediaItem {
    File(MediaFile),
    Url {
        uri: String,
        content_type: String,
        title: String,
        kind: MediaKind,
    },
}

impl std::fmt::Debug for MediaItem {
    // A URL can carry an access token: only its kind is printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(file) => f.debug_tuple("File").field(file).finish(),
            Self::Url { kind, .. } => f
                .debug_struct("Url")
                .field("kind", kind)
                .finish_non_exhaustive(),
        }
    }
}

impl MediaItem {
    /// A URL from another process, checked before it reaches a receiver or a
    /// decoder: HTTP(S) with a host, bounded, no control characters, and a
    /// plain `type/subtype` content type.
    ///
    /// # Errors
    ///
    /// [`NdError::Unsupported`] when the address, the title or the content type
    /// breaks one of those rules.
    pub fn url(uri: String, content_type: String, title: String, audio: bool) -> Result<Self> {
        use gstreamer::glib::{Uri, UriFlags};
        if uri.len() > 8192 || uri.chars().any(char::is_control) {
            return Err(NdError::Unsupported("invalid stream URL".into()));
        }
        let parsed = Uri::parse(&uri, UriFlags::ENCODED)
            .map_err(|_| NdError::Unsupported("invalid stream URL".into()))?;
        if !matches!(parsed.scheme().as_str(), "http" | "https")
            || parsed.host().is_none_or(|host| host.is_empty())
        {
            return Err(NdError::Unsupported(
                "only HTTP and HTTPS streams are supported".into(),
            ));
        }
        if content_type.len() > 128
            || !content_type.is_ascii()
            || !content_type
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/.-+".contains(&c))
            || !content_type.contains('/')
            || title.len() > 1024
            || title.chars().any(char::is_control)
        {
            return Err(NdError::Unsupported("invalid stream metadata".into()));
        }
        Ok(Self::Url {
            uri,
            content_type,
            title,
            kind: if audio {
                MediaKind::Music
            } else {
                MediaKind::Video
            },
        })
    }

    fn file(&self) -> Option<&MediaFile> {
        match self {
            Self::File(file) => Some(file),
            Self::Url { .. } => None,
        }
    }

    pub(crate) fn kind(&self) -> MediaKind {
        match self {
            Self::File(file) => file.kind,
            Self::Url { kind, .. } => *kind,
        }
    }

    pub(crate) fn content_type(&self) -> &str {
        match self {
            Self::File(file) => file.cast_content_type(),
            Self::Url { content_type, .. } => content_type,
        }
    }

    pub(crate) fn title(&self) -> String {
        match self {
            Self::File(file) => file.title(),
            Self::Url { title, .. } => title.clone(),
        }
    }

    fn source(&self) -> MediaSource {
        match self {
            Self::File(file) => MediaSource::File(file.path.clone()),
            Self::Url { uri, .. } => MediaSource::Url(uri.clone()),
        }
    }

    fn tracks(&self) -> nd_core::media::TrackChoice {
        match self {
            Self::File(file) => file.tracks.clone(),
            Self::Url { .. } => nd_core::media::TrackChoice::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaStatus {
    pub position: usize,
    pub total: usize,
    pub title: String,
    pub queue: Vec<PathBuf>,
    pub playback: PlaybackState,
    pub finished: bool,
    pub error: Option<String>,
    pub control_error: Option<String>,
}

#[derive(Default)]
struct Shared {
    status: Mutex<MediaStatus>,
    stopping: AtomicBool,
    /// See [`MediaSession::receiver_fetches`].
    receiver_fetches: AtomicBool,
    latest: Mutex<Latest>,
}

/// The seek and the volume waiting for the session. A slider sends them far
/// faster than a TV follows (a seek restarts the item there), so the last
/// one asked waits here and the queue holds one place for it, not hundreds.
#[derive(Default)]
struct Latest {
    seek: Option<MediaCommand>,
    volume: Option<MediaCommand>,
}

impl Latest {
    fn slot(&mut self, command: &MediaCommand) -> Option<&mut Option<MediaCommand>> {
        match command {
            MediaCommand::SeekTo(_) | MediaCommand::SeekRelative(_) => Some(&mut self.seek),
            MediaCommand::SetVolume(_) => Some(&mut self.volume),
            _ => None,
        }
    }
}

/// `later` asked while `earlier` still waited: relative steps add up.
fn merge(earlier: Option<MediaCommand>, later: MediaCommand) -> MediaCommand {
    match (earlier, later) {
        (Some(MediaCommand::SeekTo(at)), MediaCommand::SeekRelative(by)) => {
            MediaCommand::SeekTo(at + by)
        }
        (Some(MediaCommand::SeekRelative(a)), MediaCommand::SeekRelative(b)) => {
            MediaCommand::SeekRelative(a + b)
        }
        (_, later) => later,
    }
}

/// The next command, a seek or a volume standing for the latest one asked.
async fn next_command(
    commands: &mut mpsc::Receiver<MediaCommand>,
    shared: &Shared,
) -> Option<MediaCommand> {
    let command = commands.recv().await?;
    let mut latest = shared.latest.lock().unwrap_or_else(|e| e.into_inner());
    Some(
        latest
            .slot(&command)
            .and_then(Option::take)
            .unwrap_or(command),
    )
}

impl Shared {
    fn next_start(&self, start: &mut Option<PlaybackStart>) {
        if let Some(start) = start {
            let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            start.seconds = 0.0;
            start.paused = status.playback.paused;
            start.volume = status.playback.volume.unwrap_or(start.volume);
            start.muted = status.playback.muted.unwrap_or(start.muted);
        }
    }

    /// The start of the item after one that failed. It keeps the pause that
    /// item was to have: a receiver that fails says nothing of one.
    fn start_after_failure(&self, start: &mut Option<PlaybackStart>) {
        let paused = start.map(|start| start.paused);
        self.next_start(start);
        if let (Some(start), Some(paused)) = (start, paused) {
            start.paused = paused;
        }
    }

    fn update(&self, update: impl FnOnce(&mut MediaStatus)) {
        update(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn finish(&self, outcome: Result<()>) {
        self.update(|status| {
            status.finished = true;
            // User cancellation is already represented by Ok in orchestration.
            // A failed STOP is still an error and must not be hidden by Stop.
            status.error = outcome.err().map(|err| err.to_string());
        });
    }
}

/// The items left to play, each with its index on the file server. Indexes
/// are fixed when the session starts, so removing an item does not move the
/// URL of another.
struct Queue {
    pending: VecDeque<(usize, MediaItem)>,
    completed: usize,
    /// Why the item before the current one was skipped, until it is published.
    failure: Option<String>,
}

impl Queue {
    fn new(files: Vec<MediaItem>) -> Self {
        let mut file_index = 0;
        Self {
            pending: files
                .into_iter()
                .map(|item| {
                    let index = file_index;
                    file_index += usize::from(item.file().is_some());
                    (index, item)
                })
                .collect(),
            completed: 0,
            failure: None,
        }
    }

    fn publish(&mut self, shared: &Shared, new_item: bool) {
        let failure = self.failure.take_if(|_| new_item);
        shared.update(|status| {
            status.queue = self
                .pending
                .iter()
                .filter_map(|(_, item)| item.file().map(|file| file.path.clone()))
                .collect();
            status.total = self.completed + self.pending.len();
            if new_item {
                status.position = self.completed + usize::from(!self.pending.is_empty());
                status.title = self
                    .pending
                    .front()
                    .map(|(_, file)| file.title())
                    .unwrap_or_default();
                status.playback = PlaybackState::default();
                status.control_error = failure;
            }
        });
    }

    fn advance(&mut self) {
        if self.pending.pop_front().is_some() {
            self.completed += 1;
        }
    }

    /// Skips the current item, which cannot be played for `reason`.
    fn fail(&mut self, reason: String) {
        tracing::warn!("an item cannot be played; skipping it");
        if self.pending.pop_front().is_some() {
            self.completed += 1;
        }
        self.failure = Some(reason);
    }

    /// The end of a queue that ran out: an error when its last item was
    /// skipped, since only the item after one tells why.
    fn outcome(self) -> Result<()> {
        match self.failure {
            Some(reason) => Err(NdError::Protocol(reason)),
            None => Ok(()),
        }
    }

    /// Applies `Next` or `Remove`. True when the current item must stop.
    fn edit(&mut self, command: &MediaCommand, shared: &Shared) -> bool {
        let advance = match command {
            MediaCommand::Next => {
                self.advance();
                true
            }
            MediaCommand::Remove(path) => {
                let current = self
                    .pending
                    .front()
                    .is_some_and(|(_, item)| item.file().is_some_and(|file| &file.path == path));
                self.pending
                    .retain(|(_, item)| item.file().is_none_or(|file| &file.path != path));
                current
            }
            _ => false,
        };
        self.publish(shared, false);
        advance
    }
}

/// Dropping a session stops playback and closes its file server.
pub struct MediaSession {
    shared: Arc<Shared>,
    cancel: watch::Sender<bool>,
    commands: mpsc::Sender<MediaCommand>,
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        self.stop();
    }
}

impl MediaSession {
    /// Plays the files on a Cast receiver, which fetches each from this
    /// computer's [`FileServer`] or from the web.
    ///
    /// # Errors
    ///
    /// `files` is empty or over [`nd_core::media::MAX_FILES`], or `start` is out
    /// of range. A failure while playing arrives on the session's state.
    pub fn start(
        receiver: SocketAddr,
        // The discovery identity its device key is remembered under.
        identity: String,
        files: Vec<MediaItem>,
        port: u16,
        sender_name: String,
        start: Option<PlaybackStart>,
    ) -> Result<Self> {
        let start = start.map(PlaybackStart::validate).transpose()?;
        let session = Self::spawn(
            files,
            move |files, shared, mut cancelled, commands| async move {
                // The receiver fetches over the air a Wi-Fi Direct scan leaves.
                let _radio = nd_core::radio::quiet();
                let outcome = async {
                    let subtitles = files
                        .first()
                        .and_then(MediaItem::file)
                        .and_then(read_subtitles);
                    let server = serve_files(receiver, port, &files).await?;
                    let receiver = CastReceiver {
                        address: receiver,
                        identity: &identity,
                    };
                    let opened =
                        CastChannel::open_app(receiver, DEFAULT_MEDIA_RECEIVER, &mut cancelled);
                    let Some(connected) = opened.await? else {
                        return Ok(());
                    };
                    let outcome = if shared.stopping.load(Ordering::SeqCst) {
                        Ok(Held::Ours)
                    } else {
                        let queue = CastQueue {
                            connected: &connected,
                            server: server.as_ref(),
                            shared: &shared,
                            sender_name: &sender_name,
                            commands,
                            start,
                            subtitles,
                        };
                        tokio::select! {
                            result = queue.play(files) => result,
                            _ = cancelled.changed() => Ok(Held::Ours),
                        }
                    };
                    drop(server);
                    connected.channel.finish_app(&connected.app, outcome).await
                }
                .await;
                shared.finish(outcome);
            },
        )?;
        let fetches = &session.shared.receiver_fetches;
        fetches.store(true, Ordering::Relaxed);
        Ok(session)
    }

    /// Decodes the files here and streams them through `sink`, for a
    /// receiver that cannot fetch them.
    ///
    /// # Errors
    ///
    /// `files` is empty or over [`nd_core::media::MAX_FILES`], or `start` is out
    /// of range. A failure while playing arrives on the session's state.
    pub fn start_mirroring(
        sink: Arc<dyn Sink>,
        files: Vec<MediaItem>,
        start: Option<PlaybackStart>,
    ) -> Result<Self> {
        let start = start.map(PlaybackStart::validate).transpose()?;
        Self::spawn(
            files,
            move |files, shared, cancelled, commands| async move {
                let outcome = DecodedQueue::new(sink, None, &shared, cancelled, commands, start)
                    .play(files)
                    .await;
                shared.finish(outcome);
            },
        )
    }

    /// A DLNA television plays the files itself when it lists their format
    /// and decodes their streams (`tv_plays_as_is`), so music goes as music
    /// and a film is not encoded again, and gets them decoded otherwise, as
    /// [`Self::start_mirroring`] does.
    ///
    /// # Errors
    ///
    /// `files` is empty or over [`nd_core::media::MAX_FILES`], or `start` is out
    /// of range. A failure while playing arrives on the session's state.
    pub fn start_upnp(
        sink: Arc<dyn Sink>,
        renderer: UpnpRenderer,
        files: Vec<MediaItem>,
        port: u16,
        start: Option<PlaybackStart>,
    ) -> Result<Self> {
        let start = start.map(PlaybackStart::validate).transpose()?;
        Self::spawn(
            files,
            move |files, shared, mut cancelled, commands| async move {
                let outcome = async {
                    let tv = Renderer::new(&renderer)?;
                    let native = tokio::select! {
                        native = files_tv_plays(&tv, &files) => native,
                        _ = cancelled.changed() => return Ok(()),
                    };
                    let Some(native) = native else {
                        return DecodedQueue::new(sink, Some(&tv), &shared, cancelled, commands, start)
                            .play(files)
                            .await;
                    };
                    let _radio = nd_core::radio::quiet();
                    let server = FileServer::start(renderer.address, port, native).await?;
                    shared.receiver_fetches.store(true, Ordering::Relaxed);
                    let result = tokio::select! {
                        result = upnp_queue::play_upnp_queue(&tv, &server, &shared, files, commands, start) => result,
                        _ = cancelled.changed() => Ok(Held::Ours),
                    };
                    // Told even on the way out of an error, as the stream is.
                    if !matches!(result, Ok(Held::Another)) {
                        let _ = avtransport::stop(&tv.av_transport).await;
                    }
                    result.map(|_| ())
                }
                .await;
                shared.finish(outcome);
            },
        )
    }

    fn spawn<F, Fut>(files: Vec<MediaItem>, run: F) -> Result<Self>
    where
        F: FnOnce(
            Vec<MediaItem>,
            Arc<Shared>,
            watch::Receiver<bool>,
            mpsc::Receiver<MediaCommand>,
        ) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        if files.is_empty() {
            return Err(NdError::Protocol("no files to send".into()));
        }
        if files.len() > nd_core::media::MAX_FILES {
            return Err(NdError::Protocol("select up to 1000 files".into()));
        }
        let shared = Arc::new(Shared {
            status: Mutex::new(MediaStatus {
                total: files.len(),
                queue: files
                    .iter()
                    .filter_map(|item| item.file().map(|file| file.path.clone()))
                    .collect(),
                ..Default::default()
            }),
            ..Shared::default()
        });
        let (cancel, cancelled) = watch::channel(false);
        let (commands, incoming) = mpsc::channel(32);
        let playing = tokio::spawn(run(files, shared.clone(), cancelled, incoming));
        let session = shared.clone();
        tokio::spawn(async move {
            // Unreported, a panic would leave this session running for good.
            if let Err(err) = playing.await {
                session.finish(Err(NdError::Protocol(err.to_string())));
            }
        });
        Ok(Self {
            shared,
            cancel,
            commands,
        })
    }

    pub fn stop(&self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.cancel.send_replace(true);
    }

    /// # Errors
    ///
    /// [`NdError::Protocol`] when playback has ended or too many commands wait.
    pub fn command(&self, command: MediaCommand) -> Result<()> {
        let busy = || NdError::Protocol("media control is busy or playback has ended".into());
        let mut latest = self.shared.latest.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = latest.slot(&command) else {
            drop(latest);
            return self.commands.try_send(command).map_err(|_| busy());
        };
        let waiting = slot.is_some();
        *slot = Some(merge(slot.take(), command.clone()));
        if waiting && !self.commands.is_closed() {
            return Ok(());
        }
        self.commands.try_send(command).map_err(|_| {
            *slot = None;
            busy()
        })
    }

    /// Whether the receiver fetches the files itself, so no stream of this
    /// computer carries them.
    pub fn receiver_fetches(&self) -> bool {
        self.shared.receiver_fetches.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> MediaStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_finished(&self) -> bool {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished
    }
}

/// The server the receiver fetches the files of this computer from, when
/// `items` has any.
async fn serve_files(
    receiver: SocketAddr,
    port: u16,
    items: &[MediaItem],
) -> Result<Option<FileServer>> {
    let local_files: Vec<_> = items
        .iter()
        .filter_map(|item| item.file().cloned())
        .collect();
    if local_files.is_empty() {
        return Ok(None);
    }
    FileServer::start(receiver.ip(), port, local_files)
        .await
        .map(Some)
}

/// Starts reading the subtitle the player chose for `file` in WebVTT, for a
/// Chromecast to draw: a subtitle file beside it, or a text track of its own.
fn read_subtitles(file: &MediaFile) -> Option<cast_queue::PendingSubtitles> {
    let subtitle = file.tracks.subtitle.clone()?;
    let path = file.path.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = cancel.clone();
    let reading = tokio::task::spawn_blocking(move || match subtitle {
        nd_core::media::Subtitle::File(lines) => nd_core::subtitles::webvtt(&lines),
        nd_core::media::Subtitle::Track(place) => {
            nd_core::subtitles::embedded_webvtt(&path, place, &cancelled)
        }
    });
    Some(cast_queue::PendingSubtitles {
        style: file.tracks.subtitle_style.clone(),
        reading,
        cancel,
    })
}

/// Every file of the queue, when the television plays each as it is. `None`
/// sends them all decoded.
async fn files_tv_plays(tv: &Renderer, items: &[MediaItem]) -> Option<Vec<MediaFile>> {
    let accepted = tv.accepted_formats().await.unwrap_or_default();
    let mut native = Vec::with_capacity(items.len());
    for item in items {
        let file = item.file()?;
        if !tv_plays_as_is(file, &accepted).await {
            return None;
        }
        native.push(file.clone());
    }
    Some(native)
}

/// Whether a DLNA television that lists `accepted` plays `file` as it is,
/// with the tracks the player chose: music whose format it lists, and a film
/// it lists in that container and DLNA profile ([`accepts_film`]).
async fn tv_plays_as_is(file: &MediaFile, accepted: &[Accepted]) -> bool {
    if !file.plays_natively() {
        return false;
    }
    match file.kind {
        MediaKind::Music => accepts(accepted, file.content_type),
        MediaKind::Video => {
            let source = MediaSource::File(file.path.clone());
            tokio::task::spawn_blocking(move || nd_core::media::avc_film(&source))
                .await
                .ok()
                .flatten()
                .is_some_and(|film| accepts_film(accepted, file.content_type, &film))
        }
        MediaKind::Photo => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nd_core::media::FilePlaybackControl;
    use std::time::Duration;

    #[tokio::test]
    async fn dragged_slider_seeks_once() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen) = tokio::sync::oneshot::channel();
        let file = MediaItem::Url {
            uri: "http://example.invalid/a.mp4".into(),
            content_type: "video/mp4".into(),
            title: "a".into(),
            kind: MediaKind::Video,
        };
        let session =
            MediaSession::spawn(vec![file], move |_, shared, _, mut commands| async move {
                // Busy restarting the item while the slider moves.
                let _ = released.await;
                let mut seen = Vec::new();
                while let Ok(Some(command)) = tokio::time::timeout(
                    Duration::from_millis(50),
                    next_command(&mut commands, &shared),
                )
                .await
                {
                    seen.push(command);
                }
                let _ = seen_tx.send(seen);
            })
            .unwrap();
        for step in 0..200 {
            session
                .command(MediaCommand::SeekTo(f64::from(step)))
                .unwrap();
            session
                .command(MediaCommand::SetVolume(f64::from(step) / 200.0))
                .unwrap();
        }
        session.command(MediaCommand::SeekRelative(-9.0)).unwrap();
        session.command(MediaCommand::TogglePause).unwrap();
        release.send(()).unwrap();
        assert_eq!(
            seen.await.unwrap(),
            [
                MediaCommand::SeekTo(190.0),
                MediaCommand::SetVolume(199.0 / 200.0),
                MediaCommand::TogglePause,
            ]
        );
    }

    /// Waits until the session is over, and returns how it ended.
    pub(super) async fn finished(session: &MediaSession) -> MediaStatus {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !session.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the session must end");
        session.status()
    }

    /// Waits until the published status satisfies `wanted`.
    pub(super) async fn published(
        session: &MediaSession,
        wanted: impl Fn(&MediaStatus) -> bool,
    ) -> MediaStatus {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !wanted(&session.status()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never published: {:?}", session.status()));
        session.status()
    }

    pub(super) fn fixture(name: &str) -> MediaItem {
        MediaItem::File(MediaFile {
            path: name.into(),
            kind: MediaKind::Video,
            content_type: "video/mp4",
            native: true,
            size: 1,
            tracks: nd_core::media::TrackChoice::default(),
            text_subtitle: false,
            remux: None,
        })
    }

    #[tokio::test]
    async fn panic_finishes_the_session() {
        let run = |_, _, _, _| async { panic!("a decoder went away") };
        let session = MediaSession::spawn(vec![fixture("a.mp4")], run).unwrap();
        let error = finished(&session).await.error.unwrap();
        assert!(error.contains("a decoder went away"), "{error}");
    }

    #[test]
    fn cancelled_stop_failure_is_reported() {
        let shared = Shared {
            stopping: AtomicBool::new(true),
            ..Shared::default()
        };
        shared.finish(Err(NdError::Protocol("STOP unconfirmed".into())));
        let status = shared.status.lock().unwrap();
        assert!(status.finished);
        assert!(status.error.as_ref().unwrap().contains("STOP unconfirmed"));
    }

    #[test]
    fn handed_over_urls_are_checked() {
        let item = |uri: &str, content_type: &str, title: &str| {
            MediaItem::url(uri.into(), content_type.into(), title.into(), false)
        };
        let good = "https://example.invalid/film";
        for uri in [good, "http://192.0.2.1:8080/a?b=c"] {
            assert!(item(uri, "video/mp4", "Film").is_ok(), "{uri}");
        }
        let long = |length| "a".repeat(length);
        for (uri, content_type, title) in [
            ("file:///etc/passwd", "video/mp4", "Film"),
            ("rtsp://example.invalid/film", "video/mp4", "Film"),
            ("https:///film", "video/mp4", "Film"),
            ("film.mp4", "video/mp4", "Film"),
            ("https://example.invalid/a\nb", "video/mp4", "Film"),
            (&format!("{good}{}", long(8192)), "video/mp4", "Film"),
            (good, "video", "Film"),
            (good, "video/mp4\"", "Film"),
            (good, "video/mp\u{e9}", "Film"),
            (good, &format!("video/{}", long(128)), "Film"),
            (good, "video/mp4", "Fi\nlm"),
            (good, "video/mp4", &long(1025)),
        ] {
            let refused = item(uri, content_type, title);
            assert!(refused.is_err(), "{uri:.60} {content_type:.60} {title:.60}");
        }
    }

    #[tokio::test]
    async fn queue_size_is_bounded() {
        let start = |count| {
            MediaSession::spawn(vec![fixture("a.mp4"); count], |_, _, _, _| async {}).is_ok()
        };
        assert!(!start(0));
        assert!(start(nd_core::media::MAX_FILES));
        assert!(!start(nd_core::media::MAX_FILES + 1));
    }

    #[test]
    fn remote_items_hide_url_credentials() {
        let remote = MediaItem::url(
            "https://example.invalid/radio?token=private".into(),
            "audio/mpeg".into(),
            "Radio".into(),
            true,
        )
        .unwrap();
        assert!(!format!("{remote:?}").contains("private"));
        assert!(!format!("{:?}", remote.source()).contains("private"));
        let mut queue = Queue::new(vec![fixture("a.mp4"), remote, fixture("b.mp4")]);
        let shared = Shared::default();
        assert_eq!(queue.pending.back().unwrap().0, 1);
        queue.advance();
        queue.publish(&shared, true);
        let status = shared.status.lock().unwrap();
        assert_eq!(status.title, "Radio");
        assert_eq!(status.queue, [PathBuf::from("b.mp4")]);
        assert_eq!(status.total, 3);
    }

    /// Writes five seconds of a tone to `path`.
    fn write_tone(path: &std::path::Path) {
        use gstreamer::{self as gst, prelude::*};
        use nd_core::pipeline::{self, PipelineGuard};
        pipeline::init().unwrap();
        let fixture = gst::parse::launch(
            "audiotestsrc num-buffers=240 ! audio/x-raw,rate=48000 ! wavenc ! filesink name=output",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _guard = PipelineGuard::new(fixture.clone());
        fixture
            .by_name("output")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
        fixture.set_state(gst::State::Playing).unwrap();
        let message = fixture
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(message.type_(), gst::MessageType::Eos, "{message:?}");
    }

    /// The sound of `item` decoded into the appsink `samples`, its picture dropped.
    fn decoded_audio(item: &MediaItem) -> gstreamer::Pipeline {
        use nd_core::pipeline::{self, AudioSource, VideoSource};
        let video = VideoSource::Media {
            source: item.source(),
            kind: item.kind(),
            title: item.title(),
            subtitle: None,
        };
        let description = format!(
            "{} ! fakesink sync=false {} ! audioconvert \
             ! audio/x-raw,format=F32LE,channels=1,rate=48000 \
             ! appsink name=samples sync=false max-buffers=1 drop=true",
            video.description(),
            AudioSource::MediaFile { track: Some(0) }.description()
        );
        pipeline::build_pipeline(&description, 0).unwrap().0
    }

    /// How loud the next samples `sink` gets are.
    fn rms_of_next(sink: &gstreamer::Element) -> f64 {
        use gstreamer::{self as gst, prelude::*};
        let sample = sink
            .emit_by_name::<Option<gst::Sample>>(
                "try-pull-sample",
                &[&gst::ClockTime::from_seconds(2)],
            )
            .expect("decoded HTTP audio");
        let bytes = sample.buffer().unwrap().map_readable().unwrap();
        let samples = bytes.as_slice().as_chunks::<4>().0;
        (samples
            .iter()
            .map(|b| f64::from(f32::from_le_bytes(*b)).powi(2))
            .sum::<f64>()
            / samples.len() as f64)
            .sqrt()
    }

    /// Plays `item`, muted at first, through each control of its sound and
    /// position.
    fn check_audio_controls(item: &MediaItem) {
        use gstreamer::{self as gst, prelude::*};
        use nd_core::pipeline::PipelineGuard;
        let pipeline = decoded_audio(item);
        let _guard = PipelineGuard::new(pipeline.clone());
        let control = FilePlaybackControl::default();
        control.attach(&pipeline);
        control
            .prepare(nd_core::media::PlaybackStart {
                seconds: 1.0,
                paused: false,
                volume: 0.25,
                muted: true,
                height: 0,
            })
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let sink = pipeline.by_name("samples").unwrap();
        let rms = || rms_of_next(&sink);
        for _ in 0..8 {
            assert!(
                rms() < 0.000_001,
                "initial mute must precede decoded samples"
            );
        }
        assert_eq!(control.state().muted, Some(true));
        assert!((control.state().volume.unwrap() - 0.25).abs() < 0.000_001);
        assert!(control.state().seconds >= 0.9);
        control.command(&MediaCommand::SetMute(false)).unwrap();
        control.command(&MediaCommand::SetVolume(1.0)).unwrap();
        let audible = || (0..80).any(|_| rms() > 0.1);
        assert!(audible(), "URL decoder must supply the audio branch");
        control.command(&MediaCommand::SetMute(true)).unwrap();
        for _ in 0..8 {
            rms();
        }
        assert!(rms() < 0.000_001);
        control.command(&MediaCommand::SetMute(false)).unwrap();
        assert!(audible(), "unmute must restore decoded HTTP audio");
        assert!(control.state().can_seek);
        control.command(&MediaCommand::SetPaused(true)).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        assert!(control.state().paused);
        control.command(&MediaCommand::SeekTo(1.0)).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        control.command(&MediaCommand::SetPaused(false)).unwrap();
        assert!(audible(), "seek and resume must preserve HTTP audio");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_audio_obeys_playback_controls() {
        let path = std::env::temp_dir().join(format!("bns-url-audio-{}.wav", std::process::id()));
        write_tone(&path);
        let server = FileServer::start(
            "127.0.0.1".parse().unwrap(),
            0,
            vec![MediaFile::inspect(&path).unwrap()],
        )
        .await
        .unwrap();
        let item =
            MediaItem::url(server.url(0), "audio/wav".into(), "Test audio".into(), true).unwrap();
        tokio::task::spawn_blocking(move || check_audio_controls(&item))
            .await
            .unwrap();
        drop(server);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn removal_keeps_http_indexes_consistent() {
        let shared = Shared::default();
        let mut queue = Queue::new(vec![fixture("a.mp4"), fixture("b.mp4"), fixture("c.mp4")]);
        assert!(!queue.edit(&MediaCommand::Remove("b.mp4".into()), &shared));
        assert_eq!(
            queue
                .pending
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert!(queue.edit(&MediaCommand::Remove("a.mp4".into()), &shared));
        assert_eq!(queue.pending.front().unwrap().0, 2);
        assert!(queue.edit(&MediaCommand::Next, &shared));
        assert!(queue.pending.is_empty());
    }
}
