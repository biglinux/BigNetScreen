//! A queue the Cast receiver plays itself: each item is LOADed by URL into
//! the Default Media Receiver, which fetches it from the [`FileServer`] or
//! from the web, and reports position and state in `MEDIA_STATUS`.

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use nd_core::media::{MediaCommand, PlaybackStart, PlaybackState, seek_target};
use nd_core::{NdError, Result};

use super::{MediaItem, PHOTO_SECONDS, Queue, Shared, next_command};
use crate::cast::{CastChannel, Held, LaunchedApp, NS_MEDIA, TextTrack};
use crate::file_server::{FileServer, MediaKind};

/// How long the receiver may go without reporting on an item it plays. A
/// paused one has nothing to report.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(60);
/// Ticks of a second, each moving the position on, between two questions
/// about it: the receiver reports every other change on its own.
const POSITION_POLLS: u32 = 10;
/// How soon after a reload the receiver refused it may drop the film too.
const REFUSED_RELOAD_LIMIT: Duration = Duration::from_secs(10);

#[expect(
    clippy::too_many_arguments,
    reason = "the session's channel, server and queue, passed through once"
)]
pub(super) async fn play_queue(
    channel: &CastChannel,
    app: &LaunchedApp,
    server: Option<&FileServer>,
    shared: &Shared,
    sender_name: &str,
    files: Vec<MediaItem>,
    mut commands: mpsc::Receiver<MediaCommand>,
    mut start: Option<PlaybackStart>,
    mut subtitles: Option<PendingSubtitles>,
) -> Result<Held> {
    let mut queue = Queue::new(files);
    'items: while let Some((index, file)) = queue.pending.front().cloned() {
        if shared.stopping.load(Ordering::SeqCst) {
            break;
        }
        queue.publish(shared, true);
        let url = match &file {
            MediaItem::Url { uri, .. } => uri.clone(),
            MediaItem::File(_) => server
                .ok_or_else(|| NdError::Protocol("file server unavailable".into()))?
                .url(index),
        };
        // Only the first file comes with subtitles, read while it starts:
        // lines read within a moment go with its LOAD, later ones reload it
        // at the point it reached.
        let mut subtitles = subtitles.take().filter(|_| index == 0);
        let mut subtitles_ready = false;
        if let Some(pending) = &mut subtitles
            && let Ok(read) = tokio::time::timeout(SUBTITLES_GRACE, &mut pending.reading).await
        {
            subtitles_ready = publish_subtitles(read, server, shared);
            subtitles = subtitles.filter(|_| subtitles_ready);
        }
        let subtitles_url = server.map(FileServer::subtitles_url);
        let ready_track = subtitles
            .as_ref()
            .filter(|_| subtitles_ready)
            .and_then(|pending| pending.track(subtitles_url.as_deref()));
        let mut loading = load(
            channel,
            app,
            &url,
            &file,
            sender_name,
            start,
            ready_track.as_ref(),
        )
        .await;
        if ready_track.is_some()
            && let Err(NdError::Unsupported(reason)) = &loading
        {
            let reason = format!("the subtitles could not be added: {reason}");
            shared.update(|status| status.control_error = Some(reason));
            loading = load(channel, app, &url, &file, sender_name, start, None).await;
        }
        let (mut item, loaded) = match loading {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return Ok(Held::Another),
            // Its answer is about this item; silence is about the receiver.
            Err(NdError::Unsupported(reason)) => {
                queue.fail(reason);
                shared.start_after_failure(&mut start);
                continue;
            }
            Err(err) => return Err(err),
        };
        if subtitles_ready {
            subtitles = None;
        }
        let mut position = Position::default();
        item.report(&loaded, &mut position, shared);
        let mut second = tokio::time::interval(Duration::from_secs(1));
        second.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut polls = 0u32;
        // When the receiver refused the film with its subtitles, and where the
        // film was.
        let mut refused_reload = None;
        let mut last_status = tokio::time::Instant::now();
        let photo_end = last_status + Duration::from_secs(PHOTO_SECONDS);
        loop {
            let payload = tokio::select! {
                command = next_command(&mut commands, shared) => {
                    let Some(command) = command else { return Ok(Held::Ours); };
                    if queue.edit(&command, shared) { break; }
                    match item.control(&command, shared).await {
                        Some(reply) => reply,
                        None => continue,
                    }
                }
                _ = tokio::time::sleep_until(photo_end), if item.photo => { queue.advance(); break; }
                Some(read) = async { Some((&mut subtitles.as_mut()?.reading).await) }, if subtitles.is_some() => {
                    let Some(pending) = subtitles.take() else { continue };
                    if !publish_subtitles(read, server, shared) {
                        continue;
                    }
                    let resume = resume_point(shared, start);
                    match load(
                        channel, app, &item.url, &file, sender_name, Some(resume),
                        pending.track(subtitles_url.as_deref()).as_ref(),
                    )
                    .await
                    {
                        Ok(Some((reloaded, payload))) => {
                            item = reloaded;
                            payload
                        }
                        Ok(None) => return Ok(Held::Another),
                        // The film plays on without them.
                        Err(err) => {
                            let reason = format!("the subtitles could not be added: {err}");
                            shared.update(|status| status.control_error = Some(reason));
                            refused_reload = Some((tokio::time::Instant::now(), resume));
                            continue;
                        }
                    }
                }
                _ = second.tick(), if !item.photo && !position.paused => {
                    shared.update(|status| position.count(&mut status.playback));
                    polls += 1;
                    if polls % POSITION_POLLS != 1 { continue; }
                    match item.request(json!({"type": "GET_STATUS"})).await {
                        Ok(reply) => reply,
                        // One lost answer: silence and a closed channel have
                        // their own ends below.
                        Err(err) => {
                            tracing::debug!(%err, "the receiver did not report its position");
                            continue;
                        }
                    }
                }
                event = channel.next_event() => {
                    let event = event.ok_or_else(|| NdError::Protocol("media channel closed".into()))?;
                    // Another sender took the receiver over: the queue ends
                    // here, as the mirroring and HTTP sessions do.
                    if event.closes(app) { return Ok(Held::Ours); }
                    if event.namespace != NS_MEDIA { continue; }
                    event.payload
                }
                _ = tokio::time::sleep_until(last_status + SILENCE_TIMEOUT), if !position.paused => {
                    return Err(NdError::Protocol("media receiver stopped reporting status".into()));
                }
            };
            let Some(entry) = item.report(&payload, &mut position, shared) else {
                continue;
            };
            last_status = tokio::time::Instant::now();
            let failure = match idle_reason(entry) {
                None => continue,
                // A photo has its own time to end.
                Some("FINISHED" | "CANCELLED") if item.photo => continue,
                Some("FINISHED") => {
                    queue.advance();
                    break;
                }
                // Stopped on the receiver.
                Some("CANCELLED") => return Ok(Held::Ours),
                Some("INTERRUPTED") => {
                    let refused = refused_reload
                        .take()
                        .filter(|(since, _)| since.elapsed() < REFUSED_RELOAD_LIMIT);
                    // Another sender loaded something in the same app.
                    let Some((_, resume)) = refused else {
                        return Ok(Held::Another);
                    };
                    let again = load(channel, app, &url, &file, sender_name, Some(resume), None);
                    match again.await {
                        Ok(None) => return Ok(Held::Another),
                        Ok(Some((reloaded, payload))) => {
                            item = reloaded;
                            item.report(&payload, &mut position, shared);
                            continue;
                        }
                        Err(NdError::Unsupported(reason)) => reason,
                        Err(err) => return Err(err),
                    }
                }
                Some("ERROR") => format!("the receiver could not play {}", file.title()),
                Some(_) => continue,
            };
            queue.fail(failure);
            shared.start_after_failure(&mut start);
            continue 'items;
        }
        shared.next_start(&mut start);
    }
    queue.outcome(shared).map(|()| Held::Ours)
}

/// Where the item is between two of the receiver's reports.
#[derive(Default)]
struct Position {
    paused: bool,
    /// When the receiver last reported the item playing, and where.
    playing: Option<(tokio::time::Instant, f64)>,
}

impl Position {
    fn report(&mut self, entry: &Value) {
        let state = entry.get("playerState").and_then(Value::as_str);
        self.paused = match state {
            Some(state) => state == "PAUSED",
            None => self.paused,
        };
        let playing = match state {
            Some(state) => state == "PLAYING",
            None => self.playing.is_some(),
        };
        self.playing = entry
            .get("currentTime")
            .and_then(Value::as_f64)
            .filter(|seconds| playing && seconds.is_finite())
            .map(|seconds| (tokio::time::Instant::now(), seconds));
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

/// LOADs `file` and names the media session the receiver gives it. `None`
/// when another sender's LOAD took the place of this one.
async fn load<'a>(
    channel: &'a CastChannel,
    app: &'a LaunchedApp,
    url: &str,
    file: &MediaItem,
    sender_name: &str,
    start: Option<PlaybackStart>,
    subtitles: Option<&TextTrack<'_>>,
) -> Result<Option<(PlayingItem<'a>, Value)>> {
    let Some(loaded) = channel
        .load_item(app, url, file, sender_name, start, subtitles)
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
        channel,
        app,
        session_id: loaded
            .pointer("/status/0/mediaSessionId")
            .and_then(Value::as_i64)
            .ok_or_else(|| NdError::Protocol("LOAD returned no media session".into()))?,
        url: url.to_owned(),
        photo: file.kind() == MediaKind::Photo,
    };
    Ok(Some((item, loaded)))
}

/// The item the receiver is playing: where its commands go, and which status
/// entries are its own.
struct PlayingItem<'a> {
    channel: &'a CastChannel,
    app: &'a LaunchedApp,
    url: String,
    session_id: i64,
    photo: bool,
}

impl PlayingItem<'_> {
    /// This item's entry in a `MEDIA_STATUS`, never an earlier item's.
    fn entry<'v>(&self, payload: &'v Value) -> Option<&'v Value> {
        active_status(payload, self.session_id, &self.url)
    }

    /// Publishes what a `MEDIA_STATUS` says of this item, and returns it.
    fn report<'v>(
        &self,
        payload: &'v Value,
        position: &mut Position,
        shared: &Shared,
    ) -> Option<&'v Value> {
        let entry = self.entry(payload)?;
        position.report(entry);
        shared.update(|status| update_playback(&mut status.playback, entry, self.photo));
        Some(entry)
    }

    /// A media request for this item; `mediaSessionId` is filled in.
    async fn request(&self, mut payload: Value) -> Result<Value> {
        payload["mediaSessionId"] = json!(self.session_id);
        self.channel
            .request(NS_MEDIA, &self.app.transport_id, payload)
            .await
    }

    /// Carries out a player command, publishing why when it cannot. The
    /// receiver's confirming status, when it gave one.
    async fn control(&self, command: &MediaCommand, shared: &Shared) -> Option<Value> {
        if matches!(command, MediaCommand::Remove(_)) {
            return None;
        }
        let playback = shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .playback
            .clone();
        let Some(request) = control_request(command, self.session_id, &playback) else {
            shared.update(|status| {
                status.control_error =
                    Some("playback control is not available for this item".into())
            });
            return None;
        };
        let error = match self.request(request).await {
            Ok(reply) if self.entry(&reply).is_some() => {
                shared.update(|status| status.control_error = None);
                return Some(reply);
            }
            Ok(_) => "receiver rejected the playback control".to_string(),
            Err(err) => err.to_string(),
        };
        shared.update(|status| status.control_error = Some(error));
        None
    }
}

fn update_playback(playback: &mut PlaybackState, entry: &Value, photo: bool) {
    if let Some(seconds) = entry
        .get("currentTime")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
    {
        playback.seconds = seconds;
    }
    if let Some(duration) = entry
        .pointer("/media/duration")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
    {
        playback.duration = Some(duration);
    }
    if let Some(state) = entry.get("playerState").and_then(Value::as_str) {
        playback.paused = state == "PAUSED";
    }
    if let Some(flags) = entry.get("supportedMediaCommands").and_then(Value::as_u64) {
        playback.can_pause = !photo && flags & 1 != 0;
        playback.can_seek = !photo && flags & 2 != 0;
        playback.volume = if !photo && flags & 4 != 0 {
            entry
                .pointer("/volume/level")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                .or(playback.volume)
        } else {
            None
        };
        playback.muted = if !photo && flags & 8 != 0 {
            entry
                .pointer("/volume/muted")
                .and_then(Value::as_bool)
                .or(playback.muted)
        } else {
            None
        };
    } else {
        if playback.volume.is_some() {
            playback.volume = entry
                .pointer("/volume/level")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                .or(playback.volume);
        }
        if playback.muted.is_some() {
            playback.muted = entry
                .pointer("/volume/muted")
                .and_then(Value::as_bool)
                .or(playback.muted);
        }
    }
}

fn control_request(
    command: &MediaCommand,
    session_id: i64,
    state: &PlaybackState,
) -> Option<Value> {
    match command {
        MediaCommand::TogglePause if state.can_pause => Some(
            json!({"type": if state.paused {"PLAY"} else {"PAUSE"}, "mediaSessionId": session_id}),
        ),
        MediaCommand::SetPaused(paused) if state.can_pause => {
            Some(json!({"type": if *paused {"PAUSE"} else {"PLAY"}, "mediaSessionId": session_id}))
        }
        MediaCommand::SeekTo(seconds) if state.can_seek => {
            Some(json!({"type": "SEEK", "mediaSessionId": session_id,
            "currentTime": seek_target(0.0, *seconds, state.duration)?}))
        }
        MediaCommand::SetVolume(level)
            if state.volume.is_some() && level.is_finite() && (0.0..=1.0).contains(level) =>
        {
            Some(
                json!({"type": "SET_VOLUME", "mediaSessionId": session_id, "volume": {"level": level}}),
            )
        }
        MediaCommand::SetMute(muted) if state.muted.is_some() => Some(
            json!({"type": "SET_VOLUME", "mediaSessionId": session_id, "volume": {"muted": muted}}),
        ),
        MediaCommand::SeekRelative(offset) if state.can_seek => {
            Some(json!({"type": "SEEK", "mediaSessionId": session_id,
            "currentTime": seek_target(state.seconds, *offset, state.duration)?}))
        }
        _ => None,
    }
}

pub(crate) fn active_status<'a>(
    payload: &'a Value,
    session_id: i64,
    url: &str,
) -> Option<&'a Value> {
    if payload.get("type").and_then(Value::as_str) != Some("MEDIA_STATUS") {
        return None;
    }
    payload.get("status")?.as_array()?.iter().find(|entry| {
        entry.get("mediaSessionId").and_then(Value::as_i64) == Some(session_id)
            && !entry
                .pointer("/media/contentId")
                .and_then(Value::as_str)
                .is_some_and(|id| id != url)
    })
}

/// Why the item is idle, once it has ended.
///
/// The receiver reports the end as `playerState: IDLE` with an `idleReason`.
/// `IDLE` on its own is also what it reports before the first item starts,
/// and reading that as the end would skip the file the person asked for.
pub(crate) fn idle_reason(entry: &Value) -> Option<&str> {
    if entry.get("playerState").and_then(Value::as_str) != Some("IDLE") {
        return None;
    }
    entry.get("idleReason").and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{finished, published};
    use super::super::{MediaFile, MediaSession};
    use super::*;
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

        let receiver =
            TestReceiver::start("all-skipped", |_| Some(json!({"type": "LOAD_FAILED"}))).await;
        let session = start(&receiver, "all-skipped", films(&["torn", "odd"]));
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
        let folder = crate::identity::test_store(&format!("{identity}-film"));
        std::fs::create_dir_all(&folder).unwrap();
        let film = folder.join("film.mp4");
        std::fs::write(&film, b"film").unwrap();
        let film = MediaFile::inspect(&film).unwrap();
        let server = FileServer::start(receiver.address.ip(), 0, vec![film.clone()])
            .await
            .unwrap();
        let channel =
            CastChannel::connect_to(receiver.address.ip(), receiver.address.port(), identity)
                .await
                .unwrap();
        let app = channel
            .launch(crate::cast::DEFAULT_MEDIA_RECEIVER)
            .await
            .unwrap();
        let shared = Shared::default();
        let subtitles = PendingSubtitles {
            style: nd_core::subtitles::SubtitleStyle::default(),
            reading: tokio::spawn(async move {
                tokio::time::sleep(reading).await;
                Ok("WEBVTT".to_string())
            }),
        };
        let (_commands, incoming) = mpsc::channel(1);
        let queue = play_queue(
            &channel,
            &app,
            Some(&server),
            &shared,
            "test",
            vec![MediaItem::File(film)],
            incoming,
            None,
            Some(subtitles),
        );
        let viewer = async {
            receiver.asked("LOAD", 2).await;
            tokio::time::sleep(later).await;
            receiver.say(NS_MEDIA, status(1, "IDLE", Some("INTERRUPTED")));
            receiver.asked("PLAY", 1).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            receiver.say(NS_MEDIA, status(3, "IDLE", Some("FINISHED")));
        };
        tokio::pin!(queue, viewer);
        let held = tokio::select! {
            held = &mut queue => held,
            () = viewer => queue.await,
        };
        let mut heard = receiver.heard();
        heard.retain(|asked| asked["type"] == "LOAD");
        let error = shared.status.lock().unwrap().control_error.clone();
        std::fs::remove_dir_all(folder).unwrap();
        (held.unwrap(), heard, error.unwrap())
    }

    /// Later than the first LOAD waits for them.
    const LATE: Duration = Duration::from_millis(1200);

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
        assert_eq!(loads[2]["currentTime"], 5.0);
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

    #[test]
    fn receiver_updates_keep_duration() {
        let mut playback = PlaybackState::default();
        update_playback(
            &mut playback,
            &json!({"currentTime": 8.0, "media": {"duration": 50.0}, "playerState": "PLAYING", "supportedMediaCommands": 3}),
            false,
        );
        assert!(playback.can_seek && playback.can_pause);
        update_playback(
            &mut playback,
            &json!({"currentTime": 9.0, "playerState": "PAUSED"}),
            false,
        );
        assert_eq!(playback.duration, Some(50.0));
        assert!(playback.paused);
        let request = control_request(&MediaCommand::TogglePause, 7, &playback).unwrap();
        assert_eq!(request, json!({"type": "PLAY", "mediaSessionId": 7}));
        let request = control_request(&MediaCommand::SeekRelative(-10.0), 7, &playback).unwrap();
        assert_eq!(request["currentTime"], 0.0);
        assert!(
            request.get("resumeState").is_none(),
            "seeking preserves pause"
        );
        update_playback(&mut playback, &json!({"supportedMediaCommands": 0}), false);
        assert!(control_request(&MediaCommand::TogglePause, 7, &playback).is_none());
    }

    #[test]
    fn controls_target_owned_media_only() {
        let mut state = PlaybackState::default();
        update_playback(
            &mut state,
            &json!({"supportedMediaCommands": 15,
            "volume": {"level": 0.5, "muted": false}, "media": {"duration": 60.0}}),
            false,
        );
        for (command, expected) in [
            (
                MediaCommand::SetPaused(true),
                json!({"type":"PAUSE", "mediaSessionId":7}),
            ),
            (
                MediaCommand::SetPaused(false),
                json!({"type":"PLAY", "mediaSessionId":7}),
            ),
            (
                MediaCommand::SeekTo(90.0),
                json!({"type":"SEEK", "mediaSessionId":7, "currentTime":60.0}),
            ),
            (
                MediaCommand::SetVolume(0.37),
                json!({"type":"SET_VOLUME", "mediaSessionId":7, "volume":{"level":0.37}}),
            ),
            (
                MediaCommand::SetMute(true),
                json!({"type":"SET_VOLUME", "mediaSessionId":7, "volume":{"muted":true}}),
            ),
        ] {
            assert_eq!(control_request(&command, 7, &state), Some(expected));
        }
        for level in [f64::NAN, f64::INFINITY, -0.1, 1.01] {
            assert!(control_request(&MediaCommand::SetVolume(level), 7, &state).is_none());
        }
        update_playback(
            &mut state,
            &json!({"volume":{"level":0.83, "muted":true}}),
            false,
        );
        assert_eq!(state.volume, Some(0.83));
        assert_eq!(state.muted, Some(true));
        update_playback(&mut state, &json!({"supportedMediaCommands":0}), false);
        assert!(control_request(&MediaCommand::SetVolume(0.5), 7, &state).is_none());
        assert!(control_request(&MediaCommand::SetMute(false), 7, &state).is_none());
    }

    #[test]
    fn stale_status_keeps_current_item() {
        let status = json!({"type": "MEDIA_STATUS", "status": [{"mediaSessionId": 5, "media": {"contentId": "file-one"}, "playerState": "IDLE", "idleReason": "FINISHED"}]});
        assert!(active_status(&status, 6, "file-two").is_none());
        assert!(active_status(&status, 5, "file-two").is_none());
        assert!(active_status(&status, 5, "file-one").is_some());
        assert!(active_status(&json!({"type": "PING"}), 5, "file-one").is_none());
    }

    #[test]
    fn idle_ends_item_only_with_reason() {
        let ended = json!({"playerState": "IDLE", "idleReason": "FINISHED"});
        assert_eq!(idle_reason(&ended), Some("FINISHED"));
        // The receiver is IDLE when the app has just started.
        assert_eq!(idle_reason(&json!({"playerState": "IDLE"})), None);
        assert_eq!(idle_reason(&Value::Null), None);
        for state in ["PLAYING", "BUFFERING", "PAUSED"] {
            // A receiver may repeat the reason its last item ended.
            let playing = json!({"playerState": state, "idleReason": "FINISHED"});
            assert_eq!(idle_reason(&playing), None, "{state}");
        }
    }
}
