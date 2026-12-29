//! A queue the Cast receiver plays itself: each item is LOADed by URL into
//! the Default Media Receiver, which fetches it from the [`FileServer`] or
//! from the web, and reports position and state in `MEDIA_STATUS`.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use nd_core::media::{MediaCommand, PlaybackStart, PlaybackState};
use nd_core::{NdError, Result};

use super::playing_item::{PlayingItem, update_playback};
use super::{MediaItem, PHOTO_SECONDS, Queue, Shared, next_command};
use crate::cast::{ConnectedApp, Held, MediaEntry, NS_MEDIA, TextTrack};
use crate::file_server::{FileServer, MediaKind};

/// How long the receiver may go without reporting on an item it plays. A
/// paused one has nothing to report.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(60);
/// Ticks of a second, each moving the position on, between two questions
/// about it: the receiver reports every other change on its own.
const POSITION_POLLS: u32 = 10;
/// How soon after a reload the receiver refused it may drop the film too.
const REFUSED_RELOAD_LIMIT: Duration = Duration::from_secs(10);

/// How an item handed to the receiver stopped.
enum ItemEnd {
    /// Played out, skipped or removed: on to the next item.
    Next,
    /// It cannot be played, for this reason: on to the next item.
    Failed(String),
    /// The whole queue is over.
    Over(Held),
}

/// The queue's state across items.
pub(super) struct CastQueue<'a> {
    pub(super) connected: &'a ConnectedApp,
    /// Serves the local files, when there are any.
    pub(super) server: Option<&'a FileServer>,
    pub(super) shared: &'a Shared,
    pub(super) sender_name: &'a str,
    pub(super) commands: mpsc::Receiver<MediaCommand>,
    pub(super) start: Option<PlaybackStart>,
    /// The first file's, until they are sent.
    pub(super) subtitles: Option<PendingSubtitles>,
}

impl<'a> CastQueue<'a> {
    pub(super) async fn play(mut self, files: Vec<MediaItem>) -> Result<Held> {
        let mut queue = Queue::new(files);
        while let Some((index, file)) = queue.pending.front().cloned() {
            if self.shared.stopping.load(Ordering::SeqCst) {
                return Ok(Held::Ours);
            }
            queue.publish(self.shared, true);
            let url = match &file {
                MediaItem::Url { uri, .. } => uri.clone(),
                MediaItem::File(_) => self
                    .server
                    .ok_or_else(|| NdError::Protocol("file server unavailable".into()))?
                    .url(index),
            };
            self.subtitles = self.subtitles.take().filter(|_| index == 0);
            match self.play_item(&url, &file, &mut queue).await? {
                ItemEnd::Next => self.shared.next_start(&mut self.start),
                ItemEnd::Failed(reason) => {
                    queue.fail(reason);
                    self.shared.start_after_failure(&mut self.start);
                }
                ItemEnd::Over(held) => return Ok(held),
            }
        }
        queue.outcome().map(|()| Held::Ours)
    }

    async fn play_item(
        &mut self,
        url: &str,
        file: &MediaItem,
        queue: &mut Queue,
    ) -> Result<ItemEnd> {
        let mut playing = match self.load_first(url, file).await {
            Ok(Some((item, loaded))) => ItemPlayback::new(item, &loaded, self.shared),
            Ok(None) => return Ok(ItemEnd::Over(Held::Another)),
            // Its answer is about this item; silence is about the receiver.
            Err(NdError::Unsupported(reason)) => return Ok(ItemEnd::Failed(reason)),
            Err(err) => return Err(err),
        };
        loop {
            let payload = match self.next_payload(&mut playing, file, queue).await? {
                ControlFlow::Break(end) => return Ok(end),
                ControlFlow::Continue(None) => continue,
                ControlFlow::Continue(Some(payload)) => payload,
            };
            let Some(entry) = playing.report(&payload, self.shared) else {
                continue;
            };
            playing.last_status = Instant::now();
            match entry.idle_reason() {
                // A photo has its own time to end.
                Some("FINISHED" | "CANCELLED") if playing.item.photo => {}
                Some("FINISHED") => {
                    queue.advance();
                    return Ok(ItemEnd::Next);
                }
                // Stopped on the receiver.
                Some("CANCELLED") => return Ok(ItemEnd::Over(Held::Ours)),
                Some("INTERRUPTED") => {
                    if let Some(end) = self.interrupted(&mut playing, file).await? {
                        return Ok(end);
                    }
                }
                Some("ERROR") => {
                    let reason = format!("the receiver could not play {}", file.title());
                    return Ok(ItemEnd::Failed(reason));
                }
                _ => {
                    if let Some((_, resume)) = &mut playing.refused_reload
                        && entry.player_state() != Some("IDLE")
                    {
                        *resume = resume_point(self.shared, self.start);
                    }
                }
            }
        }
    }

    /// LOADs `file` with its subtitles when they are read within a moment, and
    /// without them when the receiver refuses it with them. Those read later
    /// reload it at the point it reached ([`Self::add_subtitles`]).
    async fn load_first(
        &mut self,
        url: &str,
        file: &MediaItem,
    ) -> Result<Option<(PlayingItem<'a>, Value)>> {
        let mut ready = None;
        if let Some(pending) = &mut self.subtitles
            && let Ok(read) = tokio::time::timeout(SUBTITLES_GRACE, &mut pending.reading).await
        {
            let published = publish_subtitles(read, self.server, self.shared);
            ready = self.subtitles.take().filter(|_| published);
        }
        let Some(subtitles) = ready else {
            return self.load(url, file, self.start, None).await;
        };
        match self.load(url, file, self.start, Some(&subtitles)).await {
            Err(NdError::Unsupported(reason)) => {
                let reason = format!("the subtitles could not be added: {reason}");
                self.shared
                    .update(|status| status.control_error = Some(reason));
                self.load(url, file, self.start, None).await
            }
            loading => loading,
        }
    }

    /// LOADs `file` and names the media session the receiver gives it. `None`
    /// when another sender's LOAD took the place of this one.
    async fn load(
        &self,
        url: &str,
        file: &MediaItem,
        start: Option<PlaybackStart>,
        subtitles: Option<&PendingSubtitles>,
    ) -> Result<Option<(PlayingItem<'a>, Value)>> {
        let subtitles_url = self.server.map(FileServer::subtitles_url);
        let track = subtitles.and_then(|pending| pending.track(subtitles_url.as_deref()));
        let ConnectedApp { channel, app } = self.connected;
        let Some(loaded) = channel
            .load_item(app, url, file, self.sender_name, start, track.as_ref())
            .await
            .map_err(|err| match err {
                NdError::Unsupported(reason) => {
                    NdError::Unsupported(format!("the receiver refused {}: {reason}", file.title()))
                }
                err => NdError::Protocol(format!("the receiver refused {}: {err}", file.title())),
            })?
        else {
            return Ok(None);
        };
        let item = PlayingItem {
            connected: self.connected,
            session_id: MediaEntry::first(&loaded)
                .and_then(MediaEntry::session_id)
                .ok_or_else(|| NdError::Protocol("LOAD returned no media session".into()))?,
            url: url.to_owned(),
            photo: file.kind() == MediaKind::Photo,
        };
        Ok(Some((item, loaded)))
    }

    /// Waits for what happens next to the item: `Break` ends it, and
    /// `Continue` brings what the receiver said, if anything.
    async fn next_payload(
        &mut self,
        playing: &mut ItemPlayback<'a>,
        file: &MediaItem,
        queue: &mut Queue,
    ) -> Result<ControlFlow<ItemEnd, Option<Value>>> {
        let payload = tokio::select! {
            command = next_command(&mut self.commands, self.shared) => {
                let Some(command) = command else {
                    return Ok(ControlFlow::Break(ItemEnd::Over(Held::Ours)));
                };
                if queue.edit(&command, self.shared) {
                    return Ok(ControlFlow::Break(ItemEnd::Next));
                }
                playing.item.control(&command, self.shared).await
            }
            _ = tokio::time::sleep_until(playing.photo_end), if playing.item.photo => {
                queue.advance();
                return Ok(ControlFlow::Break(ItemEnd::Next));
            }
            Some(read) = async { Some((&mut self.subtitles.as_mut()?.reading).await) },
                if self.subtitles.is_some() =>
            {
                return Ok(self.add_subtitles(playing, file, read).await);
            }
            _ = playing.second.tick(), if !playing.item.photo && !playing.position.paused => {
                playing.count_second(self.shared).await
            }
            event = self.connected.channel.next_event() => {
                let event =
                    event.ok_or_else(|| NdError::Protocol("media channel closed".into()))?;
                // Another sender took the receiver over: the queue ends here,
                // as the mirroring and HTTP sessions do.
                if event.closes(&self.connected.app) {
                    return Ok(ControlFlow::Break(ItemEnd::Over(Held::Ours)));
                }
                (event.namespace == NS_MEDIA).then_some(event.payload)
            }
            _ = tokio::time::sleep_until(playing.last_status + SILENCE_TIMEOUT),
                if !playing.position.paused =>
            {
                return Err(NdError::Protocol(
                    "media receiver stopped reporting status".into(),
                ));
            }
        };
        Ok(ControlFlow::Continue(payload))
    }

    /// Loads the film again where it is, with the subtitles `read` while it
    /// played. It plays on without them when they cannot be added.
    async fn add_subtitles(
        &mut self,
        playing: &mut ItemPlayback<'a>,
        file: &MediaItem,
        read: std::result::Result<Result<String>, tokio::task::JoinError>,
    ) -> ControlFlow<ItemEnd, Option<Value>> {
        let subtitles = self.subtitles.take();
        if !publish_subtitles(read, self.server, self.shared) {
            return ControlFlow::Continue(None);
        }
        let resume = resume_point(self.shared, self.start);
        let reloading = self.load(&playing.item.url, file, Some(resume), subtitles.as_ref());
        match reloading.await {
            Ok(Some((reloaded, payload))) => {
                playing.item = reloaded;
                ControlFlow::Continue(Some(payload))
            }
            Ok(None) => ControlFlow::Break(ItemEnd::Over(Held::Another)),
            Err(err) => {
                let reason = format!("the subtitles could not be added: {err}");
                self.shared
                    .update(|status| status.control_error = Some(reason));
                playing.refused_reload = Some((Instant::now(), resume));
                ControlFlow::Continue(None)
            }
        }
    }

    /// The receiver dropped the item for another load. After a reload it
    /// refused that load may be our own, and the item is loaded once more;
    /// otherwise another sender loaded something in the same app.
    async fn interrupted(
        &self,
        playing: &mut ItemPlayback<'a>,
        file: &MediaItem,
    ) -> Result<Option<ItemEnd>> {
        let refused = playing
            .refused_reload
            .take()
            .filter(|(since, _)| since.elapsed() < REFUSED_RELOAD_LIMIT);
        let Some((_, resume)) = refused else {
            return Ok(Some(ItemEnd::Over(Held::Another)));
        };
        match self.load(&playing.item.url, file, Some(resume), None).await {
            Ok(None) => Ok(Some(ItemEnd::Over(Held::Another))),
            Ok(Some((reloaded, payload))) => {
                playing.item = reloaded;
                playing.report(&payload, self.shared);
                Ok(None)
            }
            Err(NdError::Unsupported(reason)) => Ok(Some(ItemEnd::Failed(reason))),
            Err(err) => Err(err),
        }
    }
}

/// One playing item's state between the receiver's reports.
struct ItemPlayback<'a> {
    item: PlayingItem<'a>,
    position: Position,
    second: tokio::time::Interval,
    polls: u32,
    last_status: Instant,
    photo_end: Instant,
    /// When the receiver refused the film with its subtitles, and where the
    /// film was.
    refused_reload: Option<(Instant, PlaybackStart)>,
}

impl<'a> ItemPlayback<'a> {
    fn new(item: PlayingItem<'a>, loaded: &Value, shared: &Shared) -> Self {
        let mut second = tokio::time::interval(Duration::from_secs(1));
        second.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let now = Instant::now();
        let mut playing = Self {
            item,
            position: Position::default(),
            second,
            polls: 0,
            last_status: now,
            photo_end: now + Duration::from_secs(PHOTO_SECONDS),
            refused_reload: None,
        };
        playing.report(loaded, shared);
        playing
    }

    /// Publishes what a `MEDIA_STATUS` says of this item, and returns it.
    fn report<'v>(&mut self, payload: &'v Value, shared: &Shared) -> Option<MediaEntry<'v>> {
        let entry = self.item.entry(payload)?;
        self.position.report(entry);
        shared.update(|status| update_playback(&mut status.playback, entry, self.item.photo));
        Some(entry)
    }

    /// Moves the published position a second on, and at times asks the
    /// receiver for its own.
    async fn count_second(&mut self, shared: &Shared) -> Option<Value> {
        shared.update(|status| self.position.count(&mut status.playback));
        self.polls += 1;
        if self.polls % POSITION_POLLS != 1 {
            return None;
        }
        match self.item.request(json!({"type": "GET_STATUS"})).await {
            Ok(reply) => Some(reply),
            // One lost answer: silence and a closed channel have their own
            // ends.
            Err(err) => {
                tracing::debug!(%err, "the receiver did not report its position");
                None
            }
        }
    }
}

/// Where the item is between two of the receiver's reports.
#[derive(Default)]
struct Position {
    paused: bool,
    /// When the receiver last reported the item playing, and where.
    playing: Option<(Instant, f64)>,
}

impl Position {
    fn report(&mut self, entry: MediaEntry<'_>) {
        let state = entry.player_state();
        self.paused = match state {
            Some(state) => state == "PAUSED",
            None => self.paused,
        };
        let playing = match state {
            Some(state) => state == "PLAYING",
            None => self.playing.is_some(),
        };
        self.playing = entry
            .current_time()
            .filter(|seconds| playing && seconds.is_finite())
            .map(|seconds| (Instant::now(), seconds));
    }

    fn count(&self, playback: &mut PlaybackState) {
        if let Some((since, from)) = self.playing {
            let seconds = from + since.elapsed().as_secs_f64();
            playback.seconds = playback
                .duration
                .map_or(seconds, |duration| seconds.min(duration));
        }
    }
}

/// The first file's subtitles, read in WebVTT while it starts: from a file
/// beside it, or from a track of its own, which can take seconds.
pub(super) struct PendingSubtitles {
    pub style: nd_core::subtitles::SubtitleStyle,
    pub reading: tokio::task::JoinHandle<Result<String>>,
    /// Ends the reading, which nobody waits for once the session is over.
    pub cancel: Arc<AtomicBool>,
}

impl Drop for PendingSubtitles {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl PendingSubtitles {
    /// The text track a LOAD names, served at `url`.
    fn track<'a>(&'a self, url: Option<&'a str>) -> Option<TextTrack<'a>> {
        url.map(|url| TextTrack {
            url,
            style: &self.style,
        })
    }
}

/// How long the first file's LOAD waits for its subtitles: a subtitle file
/// or a track on a fast disk is read in less, and goes with it.
const SUBTITLES_GRACE: Duration = Duration::from_secs(1);

/// Hands the lines read to the file server. False, with the reason in the
/// session's status, when they could not be read.
fn publish_subtitles(
    read: std::result::Result<Result<String>, tokio::task::JoinError>,
    server: Option<&FileServer>,
    shared: &Shared,
) -> bool {
    let read = read
        .map_err(|err| NdError::Protocol(err.to_string()))
        .and_then(|read| read);
    match (read, server) {
        (Ok(webvtt), Some(server)) => {
            server.publish_subtitles(webvtt.into());
            true
        }
        (Ok(_), None) => false,
        (Err(err), _) => {
            tracing::warn!(%err, "the subtitles could not be read");
            shared.update(|status| {
                status.control_error = Some(format!("the subtitles could not be read: {err}"));
            });
            false
        }
    }
}

/// Where the receiver is, to load the item again from there: its position,
/// pause, and the volume it reports, or the one the session started with.
fn resume_point(shared: &Shared, start: Option<PlaybackStart>) -> PlaybackStart {
    let playback = shared
        .status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .playback
        .clone();
    PlaybackStart {
        seconds: playback.seconds,
        paused: playback.paused,
        volume: playback
            .volume
            .or(start.map(|start| start.volume))
            .unwrap_or(1.0),
        muted: playback
            .muted
            .or(start.map(|start| start.muted))
            .unwrap_or(false),
        height: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{finished, published};
    use super::super::{MediaFile, MediaSession};
    use super::*;
    use crate::cast::DEFAULT_MEDIA_RECEIVER;
    use crate::cast::test_receiver::TestReceiver;

    fn url(name: &str) -> String {
        format!("https://example.invalid/{name}")
    }

    /// Films a player handed over by address, titled by their names.
    fn films(names: &[&str]) -> Vec<MediaItem> {
        names
            .iter()
            .map(|name| {
                MediaItem::url(url(name), "video/mp4".into(), name.to_string(), false).unwrap()
            })
            .collect()
    }

    fn start(receiver: &TestReceiver, identity: &str, items: Vec<MediaItem>) -> MediaSession {
        MediaSession::start(
            receiver.address,
            identity.into(),
            items,
            0,
            "test".into(),
            None,
        )
        .unwrap()
    }

    /// The status of media session `id`, a film a minute long at five seconds.
    fn status(id: i64, state: &str, reason: Option<&str>) -> Value {
        json!({"type": "MEDIA_STATUS", "status": [{
            "mediaSessionId": id, "playerState": state, "idleReason": reason,
            "currentTime": 5.0, "supportedMediaCommands": 15,
            "volume": {"level": 0.5, "muted": false}, "media": {"duration": 60.0},
        }]})
    }

    /// Also the only wait of [`CastChannel::request`]'s whole limit in these
    /// tests: ten seconds.
    #[tokio::test]
    async fn lost_status_keeps_the_film() {
        let receiver = TestReceiver::start("lost-status", |asked| {
            (asked["type"] == "LOAD").then(|| status(1, "PLAYING", None))
        })
        .await;
        let session = start(&receiver, "lost-status", films(&["a"]));
        receiver.asked("GET_STATUS", 1).await;
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert!(!session.is_finished(), "{:?}", session.status().error);
        session.stop();
        assert_eq!(finished(&session).await.error, None);
    }

    /// Passes `seconds` at once, in steps the control channel outlives: it
    /// hears the receiver, which says nothing of what it plays.
    async fn pass(receiver: &TestReceiver, seconds: u64) {
        for _ in 0..seconds / 15 {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(15)).await;
            tokio::time::resume();
            receiver.say("urn:x-cast:other", json!({}));
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    #[tokio::test]
    async fn silent_receiver_ends_the_queue() {
        for (identity, state, ends) in [
            ("silent-film", "PLAYING", true),
            ("paused-film", "PAUSED", false),
        ] {
            let receiver = TestReceiver::start(identity, move |asked| {
                (asked["type"] == "LOAD").then(|| status(1, state, None))
            })
            .await;
            let session = start(&receiver, identity, films(&["a"]));
            published(&session, |status| status.playback.duration.is_some()).await;
            pass(&receiver, 45).await;
            assert!(!session.is_finished(), "{state}: {:?}", session.status());
            pass(&receiver, 45).await;
            assert_eq!(session.is_finished(), ends, "{state}");
            session.stop();
            let error = finished(&session).await.error;
            let silent = error.is_some_and(|err| err.contains("stopped reporting"));
            assert_eq!(silent, ends, "{state}");
        }
    }

    #[tokio::test]
    async fn position_runs_between_reports() {
        let receiver = TestReceiver::start("position", |asked| {
            let paused = asked["type"] == "PAUSE";
            Some(status(1, if paused { "PAUSED" } else { "PLAYING" }, None))
        })
        .await;
        let session = start(&receiver, "position", films(&["a"]));
        published(&session, |status| status.playback.seconds > 6.5).await;
        session.command(MediaCommand::SetPaused(true)).unwrap();
        published(&session, |status| status.playback.paused).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(session.status().playback.seconds, 5.0, "where it paused");
        let asked = receiver.heard();
        let polls = asked.iter().filter(|m| m["type"] == "GET_STATUS").count();
        assert_eq!(polls, 1, "{asked:?}");
        session.stop();
        finished(&session).await;
    }

    #[tokio::test]
    async fn photos_change_by_themselves() {
        let receiver = TestReceiver::start("photos", |_| Some(status(1, "PAUSED", None))).await;
        let folder = crate::identity::test_store("photos-folder");
        std::fs::create_dir_all(&folder).unwrap();
        let photos = ["a.jpg", "b.jpg"].map(|name| {
            let photo = folder.join(name);
            std::fs::write(&photo, b"photo").unwrap();
            MediaItem::File(MediaFile::inspect(&photo).unwrap())
        });
        let session = start(&receiver, "photos", photos.into());
        published(&session, |status| status.playback.duration.is_some()).await;
        for shown in [1, 2] {
            receiver.asked("LOAD", shown).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(asked_loads(&receiver).len(), shown);
            assert!(!session.is_finished());
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(PHOTO_SECONDS)).await;
            tokio::time::resume();
        }
        assert_eq!(finished(&session).await.error, None);
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// Refused at LOAD, failed once loaded, and one that plays.
    #[tokio::test]
    async fn unplayable_items_are_skipped() {
        let mut loads = 0;
        let receiver = TestReceiver::start("skipped", move |asked| {
            loads += i64::from(asked["type"] == "LOAD");
            Some(match (asked["type"].as_str()?, loads) {
                ("LOAD", 1) => json!({"type": "LOAD_FAILED", "detailedErrorCode": 104}),
                ("LOAD", _) => status(loads, "PLAYING", None),
                (_, 2) => status(2, "IDLE", Some("ERROR")),
                _ => status(loads, "IDLE", Some("FINISHED")),
            })
        })
        .await;
        let session = start(&receiver, "skipped", films(&["torn", "odd", "good"]));
        let ended = finished(&session).await;
        assert_eq!(ended.error, None);
        assert_eq!(ended.title, "good");
        assert!(ended.control_error.unwrap().contains("odd"));
        receiver.asked("LOAD", 3).await;

        let mut loads = 0;
        let receiver = TestReceiver::start("last-skipped", move |asked| {
            loads += i64::from(asked["type"] == "LOAD");
            Some(match (asked["type"].as_str()?, loads) {
                ("LOAD", 1) => status(1, "PLAYING", None),
                (_, 1) => status(1, "IDLE", Some("FINISHED")),
                _ => json!({"type": "LOAD_FAILED"}),
            })
        })
        .await;
        let session = start(&receiver, "last-skipped", films(&["good", "odd"]));
        let error = finished(&session).await.error.unwrap();
        assert!(error.contains("odd"), "{error}");
    }

    #[tokio::test]
    async fn viewer_ends_the_queue() {
        // How the receiver drops the item, and whether its app is ours to stop.
        for (identity, reason, stops) in [
            ("closed", None, 1),
            ("cancelled", Some("CANCELLED"), 1),
            ("interrupted", Some("INTERRUPTED"), 0),
        ] {
            let receiver =
                TestReceiver::start(identity, |_| Some(status(1, "PLAYING", None))).await;
            let session = start(&receiver, identity, films(&["a", "b"]));
            receiver.asked("GET_STATUS", 1).await;
            match reason {
                None => receiver.close_app(),
                Some(_) => receiver.say(NS_MEDIA, status(1, "IDLE", reason)),
            }
            assert_eq!(finished(&session).await.error, None, "{identity}");
            let heard = receiver.heard();
            let asked = |kind: &str| heard.iter().filter(|m| m["type"] == kind).count();
            assert_eq!((asked("LOAD"), asked("STOP")), (1, stops), "{identity}");
        }
    }

    /// The next film must not go over what another person put on.
    #[tokio::test]
    async fn replaced_load_ends_the_queue() {
        let mut loads = 0;
        let receiver = TestReceiver::start("replaced-load", move |asked| {
            loads += i64::from(asked["type"] == "LOAD");
            Some(match (asked["type"].as_str()?, loads) {
                ("LOAD", 2) => json!({"type": "LOAD_CANCELLED"}),
                ("LOAD", _) => status(loads, "PLAYING", None),
                _ => status(loads, "IDLE", Some("FINISHED")),
            })
        })
        .await;
        let session = start(&receiver, "replaced-load", films(&["a", "b", "c"]));
        assert_eq!(finished(&session).await.error, None);
        let heard = receiver.heard();
        let asked = |kind: &str| heard.iter().filter(|m| m["type"] == kind).count();
        assert_eq!((asked("LOAD"), asked("STOP")), (2, 0), "{heard:?}");
    }

    #[tokio::test]
    async fn volume_outlives_a_failed_film() {
        let (mut loads, mut level) = (0, json!(null));
        let receiver = TestReceiver::start("failed-volume", move |asked| {
            loads += i64::from(asked["type"] == "LOAD");
            if asked["type"] == "SET_VOLUME" {
                level = asked["volume"]["level"].clone();
            }
            let failed = level == 0.2 && loads == 1 && asked["type"] == "GET_STATUS";
            let mut now = if failed {
                status(1, "IDLE", Some("ERROR"))
            } else {
                status(loads, "PLAYING", None)
            };
            now["status"][0]["volume"]["level"] = level.clone();
            Some(now)
        })
        .await;
        let session = MediaSession::start(
            receiver.address,
            "failed-volume".into(),
            films(&["a", "b"]),
            0,
            "test".into(),
            Some(PlaybackStart {
                seconds: 0.0,
                paused: false,
                volume: 1.0,
                muted: false,
                height: 0,
            }),
        )
        .unwrap();
        receiver.asked("PLAY", 1).await;
        session.command(MediaCommand::SetVolume(0.2)).unwrap();
        receiver.asked("PLAY", 2).await;
        session.stop();
        finished(&session).await;
        let heard = receiver.heard();
        let levels: Vec<_> = heard
            .iter()
            .filter_map(|asked| asked["volume"]["level"].as_f64())
            .collect();
        assert_eq!(levels, [1.0, 0.2, 0.2]);
    }

    /// A film in a folder of its own, and the server of it.
    async fn served_film(name: &str) -> (std::path::PathBuf, MediaFile, FileServer) {
        let folder = crate::identity::test_store(name);
        std::fs::create_dir_all(&folder).unwrap();
        let film = folder.join("film.mp4");
        std::fs::write(&film, b"film").unwrap();
        let film = MediaFile::inspect(&film).unwrap();
        let receiver = std::net::Ipv4Addr::LOCALHOST.into();
        let server = FileServer::start(receiver, 0, vec![film.clone()]).await;
        (folder, film, server.unwrap())
    }

    fn asked_loads(receiver: &TestReceiver) -> Vec<Value> {
        let mut heard = receiver.heard();
        heard.retain(|asked| asked["type"] == "LOAD");
        heard
    }

    /// A queue whose first film has subtitles that take `reading` to read.
    fn subtitled_queue<'a>(
        connected: &'a ConnectedApp,
        server: &'a FileServer,
        shared: &'a Shared,
        commands: mpsc::Receiver<MediaCommand>,
        reading: Duration,
    ) -> CastQueue<'a> {
        CastQueue {
            connected,
            server: Some(server),
            shared,
            sender_name: "test",
            commands,
            start: None,
            subtitles: Some(PendingSubtitles {
                style: nd_core::subtitles::SubtitleStyle::default(),
                reading: tokio::spawn(async move {
                    tokio::time::sleep(reading).await;
                    Ok("WEBVTT".to_string())
                }),
                cancel: Arc::default(),
            }),
        }
    }

    #[tokio::test]
    async fn receiver_is_given_the_subtitles() {
        let receiver =
            TestReceiver::start("subtitles-taken", |_| Some(status(1, "PLAYING", None))).await;
        let (folder, film, server) = served_film("subtitles-taken-film").await;
        let connected = receiver.open(DEFAULT_MEDIA_RECEIVER).await;
        let shared = Shared::default();
        let (_commands, commands) = mpsc::channel(1);
        let queue = subtitled_queue(&connected, &server, &shared, commands, Duration::ZERO)
            .play(vec![MediaItem::File(film)]);
        tokio::select! {
            _ = queue => panic!("the film still plays"),
            () = receiver.asked("LOAD", 1) => {}
        }
        let load = &asked_loads(&receiver)[0];
        let track = &load["media"]["tracks"][0];
        assert_eq!(load["activeTrackIds"], json!([track["trackId"]]));
        let address = track["trackContentId"].as_str().unwrap();
        let served = crate::file_server::tests::get(address).await;
        assert!(served.ends_with(b"\r\n\r\nWEBVTT"), "{served:?}");
        std::fs::remove_dir_all(folder).unwrap();
    }

    /// Drops the film `later` than its second LOAD, and ends the one played
    /// after that.
    async fn drop_then_finish(receiver: &TestReceiver, later: Duration) {
        receiver.asked("LOAD", 2).await;
        tokio::time::sleep(later).await;
        let mut sought = status(1, "PLAYING", None);
        sought["status"][0]["currentTime"] = 8.0.into();
        receiver.say(NS_MEDIA, sought);
        receiver.say(NS_MEDIA, status(1, "IDLE", Some("INTERRUPTED")));
        receiver.asked("PLAY", 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        receiver.say(NS_MEDIA, status(3, "IDLE", Some("FINISHED")));
    }

    /// Plays a film whose subtitles take `reading` and are refused; the
    /// receiver drops the film `later` than that. How the queue ended, the
    /// LOADs asked and the error shown.
    async fn refused_subtitles(
        identity: &'static str,
        reading: Duration,
        later: Duration,
    ) -> (Held, Vec<Value>, String) {
        let mut loads = 0;
        let receiver = TestReceiver::start(identity, move |asked| {
            loads += i64::from(asked["type"] == "LOAD");
            Some(match loads {
                _ if asked.get("activeTrackIds").is_some() => json!({"type": "LOAD_FAILED"}),
                1 | 2 => status(1, "PLAYING", None),
                _ => status(3, "PLAYING", None),
            })
        })
        .await;
        let (folder, film, server) = served_film(&format!("{identity}-film")).await;
        let connected = receiver.open(DEFAULT_MEDIA_RECEIVER).await;
        let shared = Shared::default();
        let (_commands, commands) = mpsc::channel(1);
        let queue = subtitled_queue(&connected, &server, &shared, commands, reading)
            .play(vec![MediaItem::File(film)]);
        let viewer = drop_then_finish(&receiver, later);
        tokio::pin!(queue, viewer);
        let held = tokio::select! {
            held = &mut queue => held,
            () = viewer => queue.await,
        };
        let error = shared.status.lock().unwrap().control_error.clone();
        std::fs::remove_dir_all(folder).unwrap();
        (held.unwrap(), asked_loads(&receiver), error.unwrap())
    }

    /// Later than the first LOAD waits for them.
    const LATE: Duration = SUBTITLES_GRACE.saturating_add(Duration::from_millis(500));

    #[tokio::test]
    async fn refused_subtitles_leave_the_film() {
        let (_, loads, error) =
            refused_subtitles("subtitles-early", Duration::ZERO, Duration::ZERO).await;
        assert_eq!(loads.len(), 2);
        assert!(loads[1].get("activeTrackIds").is_none(), "{}", loads[1]);
        assert!(error.contains("subtitles"));
    }

    #[tokio::test]
    async fn failed_subtitle_reload_keeps_the_film() {
        // Some receivers drop what they played for the load they refuse.
        let (_, loads, error) =
            refused_subtitles("subtitles", LATE, Duration::from_millis(200)).await;
        assert_eq!(loads.len(), 3);
        assert_eq!(loads[2]["currentTime"], 8.0);
        assert!(loads[2].get("activeTrackIds").is_none(), "{}", loads[2]);
        assert!(error.contains("subtitles"));
    }

    #[tokio::test]
    async fn late_sender_ends_the_queue() {
        let later = REFUSED_RELOAD_LIMIT + Duration::from_millis(500);
        let (held, loads, _) = refused_subtitles("subtitles-later", LATE, later).await;
        assert!(matches!(held, Held::Another));
        assert_eq!(loads.len(), 2);
    }
}
