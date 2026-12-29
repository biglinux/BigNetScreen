//! A queue a DLNA renderer plays itself: each file is handed over as it is
//! through AVTransport, and pause, seek, volume and the position belong to
//! the renderer. Only music and films a television plays as they are take
//! this path; [`super::MediaSession::start_upnp`] decides.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use nd_core::media::{MediaCommand, MediaSource, PlaybackStart, PlaybackState, seek_target};
use nd_core::{NdError, Result};
use nd_dlna::avtransport::{self, FileItem, TransportState};
use nd_dlna::renderer::Renderer;

use super::{MediaItem, Queue, Shared, next_command};
use crate::cast::Held;
use crate::file_server::{FileServer, MediaFile, MediaKind};

/// How long a television gets to start playing an item it was handed.
const UPNP_START_TIMEOUT: Duration = Duration::from_secs(30);
/// Polls between reads of the television's own volume.
const VOLUME_POLLS: u32 = 3;
/// How long a television that was playing may leave its state unanswered: a
/// drop in the network lasts seconds, and its own buffer plays on.
const UNANSWERED_LIMIT: Duration = Duration::from_secs(60);
/// Idle polls after playing that end the item.
const IDLE_POLLS: u32 = 2;
/// How close to the end an idle renderer counts as finished rather than
/// stopped from its own remote.
const END_SLACK_SECONDS: f64 = 5.0;

/// How an item handed to the renderer stopped.
enum ItemEnd {
    Next,
    /// It cannot be played, for this reason.
    Failed(String),
    Stop,
    /// The television plays another control point's item.
    Replaced,
}

pub(super) async fn play_upnp_queue(
    tv: &Renderer,
    server: &FileServer,
    shared: &Shared,
    files: Vec<MediaItem>,
    mut commands: mpsc::Receiver<MediaCommand>,
    mut start: Option<PlaybackStart>,
) -> Result<Held> {
    let mut queue = Queue::new(files);
    while let Some((index, item)) = queue.pending.front().cloned() {
        if shared.stopping.load(Ordering::SeqCst) {
            return Ok(Held::Ours);
        }
        queue.publish(shared, true);
        let MediaItem::File(file) = &item else {
            queue.advance();
            continue;
        };
        let mut handed = hand_over(tv, server, index, file, start).await;
        // One answer lost to the network is no reason to end the queue.
        if matches!(handed, Err(NdError::Network(_))) {
            handed = hand_over(tv, server, index, file, start).await;
        }
        let mut item = match handed {
            Ok(item) => item,
            // Its answer is about this item; silence is about the television.
            Err(NdError::Protocol(reason)) => {
                queue.fail(reason);
                shared.start_after_failure(&mut start);
                continue;
            }
            Err(err) => return Err(err),
        };
        let title = file.title();
        match item
            .play(tv, &title, &mut queue, &mut commands, shared)
            .await?
        {
            ItemEnd::Next => shared.next_start(&mut start),
            ItemEnd::Failed(reason) => {
                queue.fail(reason);
                shared.start_after_failure(&mut start);
            }
            ItemEnd::Stop => return Ok(Held::Ours),
            ItemEnd::Replaced => return Ok(Held::Another),
        }
    }
    queue.outcome().map(|()| Held::Ours)
}

/// Hands one file to the renderer and starts it.
async fn hand_over(
    tv: &Renderer,
    server: &FileServer,
    index: usize,
    file: &MediaFile,
    start: Option<PlaybackStart>,
) -> Result<UpnpItem> {
    let control = &tv.av_transport;
    let duration = {
        let source = MediaSource::File(file.path.clone());
        tokio::task::spawn_blocking(move || nd_core::media::duration(&source))
            .await
            .ok()
            .flatten()
    };
    let url = server.url(index);
    // Reported and left as it is: the player's level is that of its own sound
    // and could send a television to full volume. Read before the hand-over,
    // which a slow answer would hold up.
    let volume = tv.volume().await;
    // A renderer holding something else may refuse a new URI.
    let _ = avtransport::stop(control).await;
    let item = FileItem {
        url: &url,
        title: &file.title(),
        class: upnp_class(file.kind),
        content_type: file.content_type,
        size: file.size,
        duration,
    };
    avtransport::set_file(control, &item)
        .await
        .map_err(|err| refused(err, file))?;

    let playback = PlaybackState {
        can_pause: true,
        can_seek: true,
        duration,
        volume: volume.map(|(level, _)| level),
        muted: volume.map(|(_, muted)| muted),
        ..Default::default()
    };
    avtransport::play(control)
        .await
        .map_err(|err| refused(err, file))?;
    Ok(UpnpItem::new(url, playback, start))
}

/// Names the file in the television's refusal; an unreachable television has
/// refused nothing.
fn refused(err: NdError, file: &MediaFile) -> NdError {
    match err {
        NdError::Protocol(reason) => {
            NdError::Protocol(format!("the TV refused {}: {reason}", file.title()))
        }
        other => other,
    }
}

/// The UPnP class a renderer is told the item is.
fn upnp_class(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Music => "object.item.audioItem.musicTrack",
        MediaKind::Video => "object.item.videoItem",
        MediaKind::Photo => "object.item.imageItem.photo",
    }
}

/// What is known about the item the renderer is playing.
struct UpnpItem {
    url: String,
    /// The renderer has named `url` as its item, so another address from it
    /// is another item, not its own spelling of ours.
    url_reported: bool,
    playback: PlaybackState,
    /// Since when, and from where, playback has been running unreported.
    clock: Option<(Instant, f64)>,
    polls: u32,
    /// Where to start and whether to hold, once the renderer is playing:
    /// before that it has nothing to seek in.
    pending_seek: Option<f64>,
    pending_pause: bool,
    handed_over: Instant,
    ever_played: bool,
    idle_polls: u32,
    /// Since when the state reads fail.
    unanswered: Option<Instant>,
}

impl UpnpItem {
    fn new(url: String, playback: PlaybackState, start: Option<PlaybackStart>) -> Self {
        Self {
            url,
            url_reported: false,
            playback,
            clock: None,
            polls: 0,
            pending_seek: start.map(|s| s.seconds).filter(|s| *s > 0.0),
            pending_pause: start.is_some_and(|s| s.paused),
            handed_over: Instant::now(),
            ever_played: false,
            idle_polls: 0,
            unanswered: None,
        }
    }

    /// Follows the renderer and carries out commands until the item is over.
    async fn play(
        &mut self,
        tv: &Renderer,
        title: &str,
        queue: &mut Queue,
        commands: &mut mpsc::Receiver<MediaCommand>,
        shared: &Shared,
    ) -> Result<ItemEnd> {
        let mut poll = tokio::time::interval(Duration::from_secs(1));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                command = next_command(commands, shared) => {
                    let Some(command) = command else { return Ok(ItemEnd::Stop) };
                    if queue.edit(&command, shared) {
                        return Ok(ItemEnd::Next);
                    }
                    if matches!(command, MediaCommand::Remove(_)) {
                        continue;
                    }
                    let result = upnp_command(tv, &command, &mut self.playback).await;
                    // A pause or a seek moves the point the clock counts from.
                    if !matches!(command, MediaCommand::SetVolume(_) | MediaCommand::SetMute(_)) {
                        self.clock = None;
                    }
                    shared.update(|status| {
                        status.control_error = result.err().map(|err| err.to_string());
                        status.playback = self.playback.clone();
                    });
                }
                _ = poll.tick() => {
                    if let Some(end) = self.poll(tv, title, queue).await? {
                        return Ok(end);
                    }
                    shared.update(|status| status.playback = self.playback.clone());
                }
            }
        }
    }

    /// Reads the renderer's state. `Some` when the item is over: played to
    /// the end, or stopped on the TV, which ends the session.
    async fn poll(
        &mut self,
        tv: &Renderer,
        title: &str,
        queue: &mut Queue,
    ) -> Result<Option<ItemEnd>> {
        let control = &tv.av_transport;
        self.polls += 1;
        if self.polls.is_multiple_of(VOLUME_POLLS)
            && let Some((volume, muted)) = tv.volume().await
        {
            self.playback.volume = Some(volume);
            self.playback.muted = Some(muted);
        }
        let state = match avtransport::transport_state(control).await {
            Ok(state) => state,
            Err(err) => {
                tracing::debug!(%err, "the TV did not say what it is doing");
                let since = *self.unanswered.get_or_insert_with(Instant::now);
                if since.elapsed() >= UNANSWERED_LIMIT {
                    return Err(NdError::Network("the TV stopped answering".into()));
                }
                if self.ever_played {
                    self.count_position();
                }
                return Ok(None);
            }
        };
        self.unanswered = None;
        match state {
            TransportState::Playing | TransportState::Paused => {
                self.ever_played = true;
                self.idle_polls = 0;
                self.playback.paused = state == TransportState::Paused;
                self.apply_pending_start(tv).await;
                if self.read_position(tv).await {
                    return Ok(Some(ItemEnd::Replaced));
                }
            }
            _ if !self.ever_played && self.handed_over.elapsed() > UPNP_START_TIMEOUT => {
                return Ok(Some(ItemEnd::Failed(format!(
                    "the TV did not start playing {title}"
                ))));
            }
            TransportState::Transitioning => self.idle_polls = 0,
            TransportState::Idle if self.ever_played => return Ok(self.idle_end(queue)),
            TransportState::Idle => {}
        }
        Ok(None)
    }

    /// The end of an item that played, once the renderer stays idle: played
    /// out, or stopped on the TV short of its end.
    fn idle_end(&mut self, queue: &mut Queue) -> Option<ItemEnd> {
        self.idle_polls += 1;
        if self.idle_polls < IDLE_POLLS {
            return None;
        }
        let at_end = self
            .playback
            .duration
            .is_some_and(|duration| self.playback.seconds >= duration - END_SLACK_SECONDS);
        if !at_end {
            return Some(ItemEnd::Stop);
        }
        queue.advance();
        Some(ItemEnd::Next)
    }

    async fn apply_pending_start(&mut self, tv: &Renderer) {
        let control = &tv.av_transport;
        if let Some(seconds) = self.pending_seek.take()
            && avtransport::seek(control, seconds).await.is_ok()
        {
            self.playback.seconds = seconds;
            self.clock = None;
        }
        if std::mem::take(&mut self.pending_pause) && avtransport::pause(control).await.is_ok() {
            self.playback.paused = true;
        }
    }

    /// Publishes where the renderer is. True when it says it plays another
    /// item than the one it was handed.
    async fn read_position(&mut self, tv: &Renderer) -> bool {
        let reported = avtransport::position(&tv.av_transport).await.ok();
        if let Some(uri) = reported.as_ref().and_then(|reported| reported.uri.as_ref()) {
            if *uri == self.url {
                self.url_reported = true;
            } else if self.url_reported {
                return true;
            }
        }
        if let Some(duration) = reported.as_ref().and_then(|reported| reported.duration) {
            self.playback.duration = Some(duration);
        }
        match reported.map(|reported| reported.seconds) {
            Some(seconds) if seconds > 0.0 => {
                self.playback.seconds = seconds;
                self.clock = None;
            }
            // Some renderers play without ever saying where (a Panasonic
            // answers 0:00:00 throughout).
            _ => self.count_position(),
        }
        false
    }

    /// Counts the position on while the renderer does not report it.
    fn count_position(&mut self) {
        if self.playback.paused {
            self.clock = None;
            return;
        }
        let (since, from) = *self
            .clock
            .get_or_insert((Instant::now(), self.playback.seconds));
        let seconds = from + since.elapsed().as_secs_f64();
        self.playback.seconds = self
            .playback
            .duration
            .map_or(seconds, |duration| seconds.min(duration));
    }
}

/// One player command, carried out by the renderer.
async fn upnp_command(
    tv: &Renderer,
    command: &MediaCommand,
    playback: &mut PlaybackState,
) -> Result<()> {
    let control = &tv.av_transport;
    match *command {
        MediaCommand::TogglePause | MediaCommand::SetPaused(_) => {
            let pause = match *command {
                MediaCommand::SetPaused(pause) => pause,
                _ => !playback.paused,
            };
            if pause {
                avtransport::pause(control).await?;
            } else {
                avtransport::play(control).await?;
            }
            playback.paused = pause;
        }
        MediaCommand::SeekTo(_) | MediaCommand::SeekRelative(_) => {
            let target = match *command {
                MediaCommand::SeekTo(seconds) => seek_target(0.0, seconds, playback.duration),
                MediaCommand::SeekRelative(offset) => {
                    seek_target(playback.seconds, offset, playback.duration)
                }
                _ => None,
            }
            .ok_or_else(|| NdError::Unsupported("invalid seek position".into()))?;
            avtransport::seek(control, target).await?;
            playback.seconds = target;
        }
        MediaCommand::SetVolume(level) if level.is_finite() && (0.0..=1.0).contains(&level) => {
            tv.set_volume(level).await?;
            playback.volume = Some(level);
        }
        MediaCommand::SetMute(muted) => {
            tv.set_mute(muted).await?;
            playback.muted = Some(muted);
        }
        _ => {
            return Err(NdError::Unsupported(
                "playback control is not available for this item".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::MediaSession;
    use super::super::recording_sink::{RecordingSink, read_request};
    use super::super::television::{Answer, Television};
    use super::super::tests::{finished, published};
    use super::*;
    use nd_core::sink::{UpnpRenderer, UpnpService};

    /// A service of the fake television at `base`, announced in `version`.
    fn service(base: &str, path: &str, name: &str, version: u32) -> UpnpService {
        UpnpService {
            control_url: format!("{base}/{path}"),
            service_type: format!("urn:schemas-upnp-org:service:{name}:{version}"),
            description_url: None,
        }
    }

    /// Songs a television that lists `audio/wav` fetches itself, in a folder
    /// of the test's own.
    fn songs(test: &str, names: &[&str]) -> (std::path::PathBuf, Vec<MediaItem>) {
        let folder = crate::identity::test_store(test);
        std::fs::create_dir_all(&folder).unwrap();
        let items = names
            .iter()
            .map(|name| {
                let song = folder.join(name).with_extension("wav");
                std::fs::write(&song, vec![0u8; 4096]).unwrap();
                MediaItem::File(MediaFile::inspect(&song).unwrap())
            })
            .collect();
        (folder, items)
    }

    fn started(tv: &Television, items: Vec<MediaItem>) -> MediaSession {
        MediaSession::start_upnp(RecordingSink::new(), tv.renderer.clone(), items, 0, None).unwrap()
    }

    /// What a television playing three minutes of `uri` answers.
    fn playing(action: &str, uri: &str, at: &str) -> Answer {
        Answer::Of(match action {
            "GetProtocolInfo" => "<Sink>http-get:*:audio/wav:*</Sink>".into(),
            "GetTransportInfo" => "<CurrentTransportState>PLAYING</CurrentTransportState>".into(),
            "GetPositionInfo" => format!(
                "<TrackDuration>0:03:00</TrackDuration><TrackURI>{uri}</TrackURI><RelTime>{at}</RelTime>"
            ),
            _ => String::new(),
        })
    }

    #[tokio::test]
    async fn lost_state_answers_keep_the_film() {
        let (folder, items) = songs("tv-lost-answers", &["song"]);
        let mut states = 0;
        let tv = Television::start(move |action, _| {
            states += i32::from(action == "GetTransportInfo");
            if action == "GetTransportInfo" && (2..=3).contains(&states) {
                return Answer::Silence;
            }
            playing(action, "", "0:00:09")
        })
        .await;
        let session = started(&tv, items);
        tokio::time::timeout(Duration::from_secs(15), async {
            while tv.asked("GetTransportInfo").len() < 5 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the television is asked again");
        assert!(!session.is_finished());
        // The one before the hand-over.
        assert_eq!(tv.asked("Stop").len(), 1);
        session.stop();
        finished(&session).await;
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn long_silence_is_an_error() {
        let tv = Television::start(|_, _| Answer::Silence).await;
        let renderer = Renderer::new(&tv.renderer).unwrap();
        let mut item = UpnpItem::new(String::new(), PlaybackState::default(), None);
        item.ever_played = true;
        let mut queue = Queue::new(Vec::new());
        assert!(
            item.poll(&renderer, "song", &mut queue)
                .await
                .unwrap()
                .is_none()
        );
        item.unanswered = Instant::now().checked_sub(UNANSWERED_LIMIT);
        let Err(error) = item.poll(&renderer, "song", &mut queue).await else {
            panic!("a television gone for a minute must end the session");
        };
        assert!(error.to_string().contains("stopped answering"), "{error}");
    }

    #[tokio::test]
    async fn endless_loading_fails_the_item() {
        let tv = Television::start(|_, _| {
            Answer::Of("<CurrentTransportState>TRANSITIONING</CurrentTransportState>".into())
        })
        .await;
        let renderer = Renderer::new(&tv.renderer).unwrap();
        let mut item = UpnpItem::new(String::new(), PlaybackState::default(), None);
        let mut queue = Queue::new(Vec::new());
        let end = item.poll(&renderer, "song", &mut queue).await.unwrap();
        assert!(end.is_none(), "it may still be loading");
        item.handed_over = Instant::now()
            .checked_sub(UPNP_START_TIMEOUT + Duration::from_secs(1))
            .unwrap();
        let end = item.poll(&renderer, "song", &mut queue).await.unwrap();
        assert!(matches!(end, Some(ItemEnd::Failed(_))));
        // A slow stretch later in the film is no failure.
        item.ever_played = true;
        let end = item.poll(&renderer, "song", &mut queue).await.unwrap();
        assert!(end.is_none());
    }

    #[tokio::test]
    async fn refused_file_is_skipped() {
        let (folder, items) = songs("tv-refused-file", &["torn", "good"]);
        let mut offered = 0;
        let mut states = 0;
        let tv = Television::start(move |action, _| match action {
            "SetAVTransportURI" => {
                offered += 1;
                if offered == 1 {
                    Answer::Refusal
                } else {
                    Answer::Of(String::new())
                }
            }
            "GetTransportInfo" => {
                states += 1;
                if states == 1 {
                    playing(action, "", "")
                } else {
                    Answer::Of(STOPPED.into())
                }
            }
            _ => playing(action, "", "0:02:58"),
        })
        .await;
        let session = started(&tv, items);
        let status = finished(&session).await;
        assert_eq!(status.error, None);
        assert_eq!(status.title, "good");
        assert!(status.control_error.unwrap().contains("torn"));

        let tv = Television::start(|action, _| match action {
            "SetAVTransportURI" => Answer::Refusal,
            _ => playing(action, "", ""),
        })
        .await;
        let (_, items) = songs("tv-refused-file", &["torn", "good"]);
        let error = finished(&started(&tv, items)).await.error.unwrap();
        assert!(error.contains("good"), "the last one's reason: {error}");
        std::fs::remove_dir_all(folder).unwrap();
    }

    const STOPPED: &str = "<CurrentTransportState>STOPPED</CurrentTransportState>";

    /// Stop on the television's remote: the next song must not take it back.
    #[tokio::test]
    async fn stop_on_the_remote_ends_the_queue() {
        let (folder, items) = songs("tv-remote-stop", &["song", "next"]);
        let mut states = 0;
        let tv = Television::start(move |action, _| {
            states += i32::from(action == "GetTransportInfo");
            if action == "GetTransportInfo" && states > 1 {
                return Answer::Of(STOPPED.into());
            }
            playing(action, "", "0:00:09")
        })
        .await;
        let ended = finished(&started(&tv, items)).await;
        assert_eq!((ended.error, ended.title.as_str()), (None, "song"));
        assert_eq!(tv.asked("SetAVTransportURI").len(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// The time it played is all that tells its end from a stop.
    #[tokio::test]
    async fn television_without_a_position_plays_on() {
        let (folder, items) = songs("tv-no-position", &["song", "next"]);
        let mut played = 0;
        let tv = Television::start(move |action, _| match action {
            "SetAVTransportURI" => {
                played = 0;
                Answer::Of(String::new())
            }
            "GetTransportInfo" if played == 4 => Answer::Of(STOPPED.into()),
            "GetPositionInfo" => {
                played += 1;
                Answer::Of(
                    "<TrackDuration>0:00:07</TrackDuration><RelTime>0:00:00</RelTime>".into(),
                )
            }
            _ => playing(action, "", ""),
        })
        .await;
        let ended = finished(&started(&tv, items)).await;
        assert_eq!((ended.error, ended.title.as_str()), (None, "next"));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn television_starts_and_obeys_as_the_player_does() {
        let (folder, items) = songs("tv-commands", &["song"]);
        let mut paused = false;
        let tv = Television::start(move |action, _| {
            match action {
                "Pause" => paused = true,
                "Play" => paused = false,
                "GetTransportInfo" if paused => {
                    let state = "<CurrentTransportState>PAUSED_PLAYBACK</CurrentTransportState>";
                    return Answer::Of(state.into());
                }
                _ => {}
            }
            playing(action, "", "0:00:30")
        })
        .await;
        let start = PlaybackStart {
            seconds: 30.0,
            paused: true,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        let renderer = tv.renderer.clone();
        let session =
            MediaSession::start_upnp(RecordingSink::new(), renderer, items, 0, Some(start));
        let session = session.unwrap();
        published(&session, |status| status.playback.paused).await;
        for (command, action, argument) in [
            (MediaCommand::SetPaused(false), "Play", "<Speed>1<"),
            (MediaCommand::SeekTo(75.0), "Seek", "<Target>0:01:15<"),
            (
                MediaCommand::SetVolume(0.25),
                "SetVolume",
                "<DesiredVolume>25<",
            ),
            (MediaCommand::SetMute(true), "SetMute", "<DesiredMute>1<"),
        ] {
            let before = tv.asked(action).len();
            session.command(command).unwrap();
            published(&session, |_| tv.asked(action).len() > before).await;
            let asked = tv.asked(action).pop().unwrap();
            assert!(asked.contains(argument), "{action}: {asked}");
        }
        session.stop();
        assert_eq!(finished(&session).await.error, None);
        let mut order = tv.actions();
        order.retain(|action| ["SetAVTransportURI", "Play", "Seek", "Pause"].contains(&&**action));
        assert_eq!(
            order,
            ["SetAVTransportURI", "Play", "Seek", "Pause", "Play", "Seek"]
        );
        assert!(tv.asked("Seek")[0].contains("<Target>0:00:30<"));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn lost_hand_over_answer_is_repeated() {
        for lost in ["SetAVTransportURI", "Play"] {
            let (folder, items) = songs("tv-lost-hand-over", &["song"]);
            let mut asked = 0;
            let tv = Television::start(move |action, _| {
                asked += i32::from(action == lost);
                if action == lost && asked == 1 {
                    return Answer::Silence;
                }
                playing(action, "", "0:00:09")
            })
            .await;
            let session = started(&tv, items);
            published(&session, |status| status.playback.seconds > 0.0).await;
            assert_eq!(tv.asked("SetAVTransportURI").len(), 2, "{lost}");
            session.stop();
            assert_eq!(finished(&session).await.error, None);
            std::fs::remove_dir_all(folder).unwrap();
        }

        let (folder, items) = songs("tv-gone", &["song", "next"]);
        let tv = Television::start(|action, _| match action {
            "SetAVTransportURI" => Answer::Silence,
            _ => playing(action, "", ""),
        })
        .await;
        let ended = finished(&started(&tv, items)).await;
        assert!(ended.error.is_some());
        assert_eq!(ended.title, "song", "the television is what fails");
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn another_item_is_left_playing() {
        let (folder, items) = songs("tv-another", &["song", "next"]);
        let mut ours = String::new();
        let mut positions = 0;
        let tv = Television::start(move |action, body| {
            if action == "SetAVTransportURI" {
                ours = nd_dlna::upnp::tag_text(body, "CurrentURI")
                    .unwrap()
                    .into_owned();
            }
            positions += i32::from(action == "GetPositionInfo");
            // The address of what it held before, then ours, then another's.
            let uri = if positions == 2 {
                &ours
            } else {
                "http://192.0.2.1/film"
            };
            playing(action, uri, "0:00:09")
        })
        .await;
        let session = started(&tv, items);
        assert_eq!(finished(&session).await.error, None);
        assert_eq!(tv.asked("GetPositionInfo").len(), 3);
        assert_eq!(tv.asked("SetAVTransportURI").len(), 1);
        assert_eq!(tv.asked("Stop").len(), 1, "only before the hand-over");
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// Fetches the item it was handed in `request`, as a television would.
    async fn fetched(request: &str) -> String {
        use tokio::io::AsyncWriteExt;
        let url = nd_dlna::upnp::tag_text(request, "CurrentURI").unwrap();
        let endpoint = nd_dlna::upnp::Endpoint::parse(&url).unwrap();
        let mut client = tokio::net::TcpStream::connect(endpoint.addr).await.unwrap();
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\ngetcontentFeatures.dlna.org: 1\r\n\r\n",
            endpoint.path, endpoint.authority
        );
        client.write_all(request.as_bytes()).await.unwrap();
        read_request(&mut client).await.0
    }

    /// The TV was handed a WAV song, and is served one.
    async fn check_handed_song(handed: &str) {
        let metadata = nd_dlna::upnp::tag_text(handed, "CurrentURIMetaData").unwrap();
        for described in [
            "object.item.audioItem.musicTrack",
            "http-get:*:audio/wav:DLNA.ORG_OP=01",
        ] {
            assert!(metadata.contains(described), "{metadata}");
        }
        let served = fetched(handed).await;
        assert!(served.starts_with("HTTP/1.1 200"), "{served}");
        for header in [
            "Content-Type: audio/wav",
            "contentFeatures.dlna.org: DLNA.ORG_OP=01",
        ] {
            assert!(served.contains(header), "{served}");
        }
    }

    #[tokio::test]
    async fn dlna_tv_gets_music_as_audio() {
        let (folder, items) = songs("tv-music", &["song"]);
        let mut level = 40;
        let tv = Television::start(move |action, _| match action {
            "GetVolume" => Answer::Of(format!("<CurrentVolume>{level}</CurrentVolume>")),
            "GetMute" => Answer::Of("<CurrentMute>0</CurrentMute>".into()),
            "Play" => {
                level = 70;
                playing(action, "", "")
            }
            _ => playing(action, "", "0:00:01"),
        })
        .await;
        // Would be used by the decoding fallback, which must not happen here.
        let sink = RecordingSink::new();
        // What a player sends: its own level, full. The TV must not follow it.
        let start = PlaybackStart {
            seconds: 0.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        let renderer = tv.renderer.clone();
        let session = MediaSession::start_upnp(sink.clone(), renderer, items, 0, Some(start));
        let session = session.unwrap();
        let status = published(&session, |status| status.playback.seconds > 0.0).await;
        assert_eq!(status.playback.seconds, 1.0);
        assert_eq!(status.playback.duration, Some(180.0));
        assert_eq!(status.playback.volume, Some(0.4), "read before Play");
        assert!(session.receiver_fetches(), "no stream of ours to wait for");

        check_handed_song(&tv.asked("SetAVTransportURI")[0]).await;

        session.stop();
        assert_eq!(finished(&session).await.error, None);
        assert_eq!(tv.asked("Stop").len(), 2, "before the hand-over and after");
        assert!(
            sink.started.lock().unwrap().is_empty(),
            "no decoding for a format the TV plays"
        );
        // The TV's volume is its own: starting never sets it.
        for action in ["SetVolume", "SetMute"] {
            assert!(tv.asked(action).is_empty(), "{action}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[tokio::test]
    async fn unlisted_music_is_decoded() {
        use tokio::io::AsyncWriteExt;
        let dir = std::env::temp_dir().join(format!("nd-upnp-ogg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let song = dir.join("song.ogg");
        std::fs::write(&song, vec![0u8; 16]).unwrap();
        let file = MediaFile::inspect(&song).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let renderer = UpnpRenderer {
            address: "127.0.0.1".parse().unwrap(),
            av_transport: service(&base, "avt", "AVTransport", 1),
            rendering_control: None,
            connection_manager: Some(service(&base, "cm", "ConnectionManager", 3)),
        };
        let sink = RecordingSink::new();
        let session =
            MediaSession::start_upnp(sink.clone(), renderer, vec![MediaItem::File(file)], 0, None)
                .unwrap();
        // It asks what the TV plays, and the answer has no Ogg in it.
        let (mut socket, _) = listener.accept().await.unwrap();
        let (head, _) = read_request(&mut socket).await;
        assert!(
            head.contains("\"urn:schemas-upnp-org:service:ConnectionManager:3#GetProtocolInfo\""),
            "{head}"
        );
        let body = "<s:Envelope><s:Body><Sink>http-get:*:audio/mpeg:*</Sink></s:Body></s:Envelope>";
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), sink.ready.notified())
            .await
            .expect("decoded instead");
        assert_eq!(*sink.started.lock().unwrap(), [song]);
        session.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
