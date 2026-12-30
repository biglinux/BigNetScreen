//! A queue decoded here and streamed through a sink: each item becomes a
//! [`CaptureSource`] played over the sink's own transport (Cast mirroring,
//! DLNA, Miracast), for receivers that cannot fetch the file themselves.
//!
//! Pause, seek and volume act on the local decoder through
//! [`FilePlaybackControl`]; for a DLNA television the volume is the set's own.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use nd_core::capture::{CaptureSource, MediaPlayback};
use nd_core::media::{
    FilePlaybackControl, MediaCommand, PlaybackStart, PlaybackState, seek_target,
};
use nd_core::sink::Sink;
use nd_core::{NdError, Result};
use nd_dlna::renderer::Renderer;

use super::{MediaItem, PHOTO_SECONDS, Queue, Shared, next_command};
use crate::file_server::MediaKind;

/// How an item handed to the sink stopped.
enum ItemEnd {
    /// Played out, skipped or removed: on to the next item.
    Next,
    /// It could not be decoded: on to the next item.
    Failed,
    /// A seek: the same item again from the new position.
    Restart,
    /// Cancelled, or nobody can send commands any more.
    Stop,
}

/// The queue's state across items.
pub(super) struct DecodedQueue<'a> {
    sink: Arc<dyn Sink>,
    /// A DLNA television: its own volume is the one the player's volume
    /// control moves and shows, not the level of our stream.
    tv: Option<&'a Renderer>,
    /// The level and mute the television last told. `None` for one without a
    /// usable volume: the stream's own level is then moved instead.
    tv_volume: Option<(f64, bool)>,
    shared: &'a Shared,
    cancelled: watch::Receiver<bool>,
    commands: mpsc::Receiver<MediaCommand>,
    start: Option<PlaybackStart>,
    /// The length of an item sought while it played, for the position bar
    /// while it is held paused. The outer `None` is an item that has not
    /// played yet, which cannot be sought.
    sought: Option<Option<f64>>,
}

impl<'a> DecodedQueue<'a> {
    pub(super) fn new(
        sink: Arc<dyn Sink>,
        tv: Option<&'a Renderer>,
        shared: &'a Shared,
        cancelled: watch::Receiver<bool>,
        commands: mpsc::Receiver<MediaCommand>,
        start: Option<PlaybackStart>,
    ) -> Self {
        Self {
            sink,
            tv,
            tv_volume: None,
            shared,
            cancelled,
            commands,
            start,
            sought: None,
        }
    }

    /// Reads the television's volume before an item, keeping the last one
    /// known when the answer is lost. `false` once cancelled.
    async fn read_tv_volume(&mut self) -> bool {
        let Some(tv) = self.tv else {
            return true;
        };
        tokio::select! {
            volume = tv.volume() => {
                self.tv_volume = volume.or(self.tv_volume);
                true
            }
            () = stopped(&mut self.cancelled) => false,
        }
    }

    /// Has the television carry out a volume command. `None` when the command
    /// is another one, or the television has no volume of its own.
    async fn command_tv(&mut self, command: &MediaCommand) -> Option<Result<()>> {
        let (tv, known) = (self.tv?, self.tv_volume?);
        tokio::select! {
            changed = set_tv_volume(tv, known, command) => Some(changed?.map(|volume| {
                self.tv_volume = Some(volume);
            })),
            () = stopped(&mut self.cancelled) => Some(Ok(())),
        }
    }

    pub(super) async fn play(mut self, files: Vec<MediaItem>) -> Result<()> {
        let mut queue = Queue::new(files);
        while let Some((_, file)) = queue.pending.front().cloned() {
            if *self.cancelled.borrow() {
                return Ok(());
            }
            queue.publish(self.shared, true);
            let end = match self.hold_while_paused(&mut queue).await {
                Some(held) => held,
                None => self.play_item(&file, &mut queue).await?,
            };
            match end {
                ItemEnd::Next => {
                    self.shared.next_start(&mut self.start);
                    self.sought = None;
                }
                ItemEnd::Failed => {
                    self.shared.start_after_failure(&mut self.start);
                    self.sought = None;
                }
                ItemEnd::Restart => {}
                ItemEnd::Stop => return Ok(()),
            }
        }
        queue.outcome()
    }

    /// Holds an item that starts paused until it is asked to play, keeping the
    /// volume and mute set meanwhile; `None` means play it now. DLNA renderers
    /// can fetch inside `SetAVTransportURI`, so the handshake waits too instead
    /// of briefly playing a paused item.
    async fn hold_while_paused(&mut self, queue: &mut Queue) -> Option<ItemEnd> {
        if !self.start.is_some_and(|initial| initial.paused) {
            return None;
        }
        if !self.read_tv_volume().await {
            return Some(ItemEnd::Stop);
        }
        while let Some(mut initial) = self.start.filter(|initial| initial.paused) {
            let (volume, muted) = self.tv_volume.unwrap_or((initial.volume, initial.muted));
            let held = PlaybackState {
                paused: true,
                seconds: initial.seconds,
                duration: self.sought.flatten(),
                can_pause: true,
                can_seek: self.sought.is_some(),
                volume: Some(volume),
                muted: Some(muted),
            };
            self.shared.update(|status| status.playback = held.clone());
            let command = tokio::select! {
                () = stopped(&mut self.cancelled) => return Some(ItemEnd::Stop),
                command = next_command(&mut self.commands, self.shared) => command,
            };
            let Some(command) = command else {
                return Some(ItemEnd::Stop);
            };
            if queue.edit(&command, self.shared) {
                return Some(ItemEnd::Next);
            }
            if let Some(changed) = self.command_tv(&command).await {
                self.shared.update(|status| {
                    status.control_error = changed.err().map(|err| err.to_string());
                });
                continue;
            }
            let supported = command_held(&command, &held, &mut initial);
            self.start = Some(initial);
            self.shared.update(|status| {
                status.control_error = (!supported)
                    .then(|| "playback control is not available before starting this item".into())
            });
        }
        None
    }

    /// The item as the sink captures it, at the frame the television shows it
    /// in. `None` once stopped.
    async fn source(
        &mut self,
        file: &MediaItem,
        control: &FilePlaybackControl,
    ) -> Option<CaptureSource> {
        let source = file.source();
        let height = self.start.map_or(0, |start| start.height);
        let reading =
            tokio::task::spawn_blocking(move || nd_core::media::tv_frame(&source, height));
        let frame = tokio::select! {
            frame = reading => frame.ok().flatten().unwrap_or((1920, 1080)),
            () = stopped(&mut self.cancelled) => return None,
        };
        Some(CaptureSource::media_file(
            MediaPlayback {
                source: file.source(),
                kind: file.kind(),
                title: file.title(),
                control: Some(control.clone()),
                start: stream_start(self.start, self.tv_volume.is_some()),
                tracks: file.tracks(),
            },
            frame,
        ))
    }

    /// Streams one item until it ends, is skipped, sought or cancelled. The
    /// sink's session is always waited for, so its cleanup completes.
    async fn play_item(&mut self, file: &MediaItem, queue: &mut Queue) -> Result<ItemEnd> {
        let control = FilePlaybackControl::with_subtitle_style(file.tracks().subtitle_style);
        if !self.read_tv_volume().await {
            return Ok(ItemEnd::Stop);
        }
        let Some(source) = self.source(file, &control).await else {
            return Ok(ItemEnd::Stop);
        };
        let sink = self.sink.clone();
        let playing = sink.start_stream(source);
        tokio::pin!(playing);
        let mut item = ItemPlayback {
            control,
            photo: file.kind() == MediaKind::Photo,
            photo_started: None,
            polls: 0,
        };
        let mut poll = tokio::time::interval(Duration::from_millis(250));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let end = loop {
            tokio::select! {
                biased;
                result = &mut playing => {
                    return item.finished(result, file, queue);
                }
                () = stopped(&mut self.cancelled) => break ItemEnd::Stop,
                command = next_command(&mut self.commands, self.shared) => {
                    let Some(command) = command else { break ItemEnd::Stop };
                    if queue.edit(&command, self.shared) {
                        break ItemEnd::Next;
                    }
                    if let Some(restart) = self.command(&command, &item).await {
                        self.start = Some(restart);
                        self.sought = Some(item.control.state().duration);
                        break ItemEnd::Restart;
                    }
                }
                _ = poll.tick() => {
                    let shown = tokio::select! {
                        shown = item.poll(self.tv, &mut self.tv_volume, self.shared) => shown,
                        () = stopped(&mut self.cancelled) => break ItemEnd::Stop,
                    };
                    if shown {
                        queue.advance();
                        break ItemEnd::Next;
                    }
                }
            }
        };
        let _ = self.sink.stop_stream().await;
        playing.await?;
        Ok(end)
    }

    /// Carries out a player command on a playing item. `Some` is the start
    /// to restart the item from, for a seek.
    async fn command(
        &mut self,
        command: &MediaCommand,
        item: &ItemPlayback,
    ) -> Option<PlaybackStart> {
        if matches!(command, MediaCommand::Remove(_)) {
            return None;
        }
        if let Some(changed) = self.command_tv(command).await {
            self.shared
                .update(|status| status.control_error = changed.err().map(|err| err.to_string()));
            return None;
        }
        // A jump inside a stream that is already live sends the receiver
        // timestamps that run backwards or leap, and some receivers then
        // drop the stream. Starting the item again from there works as any
        // start does.
        if !item.control.keeps_timeline()
            && let Some(restart) = seek_restart(command, &item.control.state(), self.start)
        {
            return Some(restart);
        }
        let control = item.control.clone();
        let command = command.clone();
        let outcome = tokio::task::spawn_blocking(move || control.command(&command)).await;
        self.shared.update(|status| {
            status.control_error = match outcome {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(err) => Some(err.to_string()),
            }
        });
        None
    }
}

/// One playing item's state between polls.
struct ItemPlayback {
    control: FilePlaybackControl,
    photo: bool,
    /// When a photo first showed; it stays [`PHOTO_SECONDS`].
    photo_started: Option<tokio::time::Instant>,
    polls: u32,
}

impl ItemPlayback {
    /// What the sink's own end of the stream means for the queue.
    fn finished(&self, result: Result<()>, file: &MediaItem, queue: &mut Queue) -> Result<ItemEnd> {
        match result {
            Ok(()) => {}
            // The file's own fault, not the receiver's.
            Err(NdError::Gst(reason)) if !self.control.began() => {
                queue.fail(format!("{} could not be played: {reason}", file.title()));
                return Ok(ItemEnd::Failed);
            }
            Err(err) => return Err(err),
        }
        // The viewer pressed Stop, or another sender took the screen: the next
        // item must not take it back.
        if !self.control.played_to_end() {
            return Ok(ItemEnd::Stop);
        }
        queue.advance();
        Ok(ItemEnd::Next)
    }

    /// Publishes the playback state. True when a photo has been shown long
    /// enough to move on.
    async fn poll(
        &mut self,
        tv: Option<&Renderer>,
        tv_volume: &mut Option<(f64, bool)>,
        shared: &Shared,
    ) -> bool {
        let mut playback = self.control.state();
        // Read back every few seconds: the remote moves it too. One that gave
        // none before the item has the stream's level moved until the next.
        self.polls += 1;
        if let (Some(tv), Some(known)) = (tv, tv_volume.as_mut())
            && self.polls.is_multiple_of(12)
        {
            *known = tv.volume().await.unwrap_or(*known);
        }
        if let Some((volume, muted)) = *tv_volume {
            playback.volume = Some(volume);
            playback.muted = Some(muted);
        }
        if self.photo {
            if playback.can_pause {
                self.photo_started
                    .get_or_insert_with(tokio::time::Instant::now);
            }
            playback.can_pause = false;
            playback.can_seek = false;
            if self
                .photo_started
                .is_some_and(|start| start.elapsed() >= Duration::from_secs(PHOTO_SECONDS))
            {
                return true;
            }
        }
        shared.update(|status| status.playback = playback);
        false
    }
}

/// Applies a command to the start of an item held paused before it plays.
/// False when it is not available there.
fn command_held(command: &MediaCommand, held: &PlaybackState, initial: &mut PlaybackStart) -> bool {
    match command {
        MediaCommand::SeekTo(_) | MediaCommand::SeekRelative(_) => {
            let target = seek_restart(command, held, Some(*initial));
            if let Some(target) = target {
                initial.seconds = target.seconds;
            }
            target.is_some()
        }
        MediaCommand::TogglePause => {
            initial.paused = false;
            true
        }
        MediaCommand::SetPaused(paused) => {
            initial.paused = *paused;
            true
        }
        MediaCommand::SetVolume(volume) if volume.is_finite() && (0.0..=1.0).contains(volume) => {
            initial.volume = *volume;
            true
        }
        MediaCommand::SetMute(muted) => {
            initial.muted = *muted;
            true
        }
        MediaCommand::Remove(_) => true,
        _ => false,
    }
}

/// Waits until the session is cancelled, or nobody can cancel it any more.
async fn stopped(cancelled: &mut watch::Receiver<bool>) {
    let _ = cancelled.wait_for(|cancelled| *cancelled).await;
}

/// Sets the television's volume or mute, `known` until now, and gives what it
/// took. `None` when the command is not one of those.
async fn set_tv_volume(
    tv: &Renderer,
    (level, muted): (f64, bool),
    command: &MediaCommand,
) -> Option<Result<(f64, bool)>> {
    let changed = match *command {
        MediaCommand::SetVolume(level) if level.is_finite() && (0.0..=1.0).contains(&level) => {
            tv.set_volume(level).await.map(|()| (level, muted))
        }
        MediaCommand::SetMute(muted) => tv.set_mute(muted).await.map(|()| (level, muted)),
        _ => return None,
    };
    Some(changed)
}

/// The start the stream itself plays from. A television with a volume of
/// its own gets the stream at full level: the player's volume moves the
/// set's, and a start that carries the set's level would lower the sound
/// once more at each new item.
fn stream_start(start: Option<PlaybackStart>, tv_volume: bool) -> Option<PlaybackStart> {
    start.map(|start| {
        if tv_volume {
            PlaybackStart {
                volume: 1.0,
                muted: false,
                ..start
            }
        } else {
            start
        }
    })
}

/// Where a seek on a decoded item restarts it, keeping its pause, volume and
/// frame. None for any other command, or a seek the item cannot take.
fn seek_restart(
    command: &MediaCommand,
    state: &PlaybackState,
    start: Option<PlaybackStart>,
) -> Option<PlaybackStart> {
    if !state.can_seek {
        return None;
    }
    let seconds = match command {
        MediaCommand::SeekTo(seconds) => seek_target(0.0, *seconds, state.duration),
        MediaCommand::SeekRelative(offset) => seek_target(state.seconds, *offset, state.duration),
        _ => return None,
    }?;
    Some(PlaybackStart {
        seconds,
        paused: state.paused,
        volume: state
            .volume
            .or(start.map(|start| start.volume))
            .unwrap_or(1.0),
        muted: state
            .muted
            .or(start.map(|start| start.muted))
            .unwrap_or(false),
        height: start.map_or(0, |start| start.height),
    })
}

#[cfg(test)]
mod tests {
    use super::super::MediaSession;
    use super::super::recording_sink::{RecordingSink, playing_film};
    use super::super::television::{Answer, Television};
    use super::super::tests::{finished, fixture, published};
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn own_volume_gets_full_stream() {
        let start = PlaybackStart {
            seconds: 30.0,
            paused: false,
            volume: 0.5,
            muted: true,
            height: 720,
        };
        assert_eq!(
            stream_start(Some(start), true),
            Some(PlaybackStart {
                volume: 1.0,
                muted: false,
                ..start
            })
        );
        assert_eq!(stream_start(Some(start), false), Some(start));
        assert_eq!(stream_start(None, true), None);
    }

    #[test]
    fn seek_restarts_at_requested_position() {
        let state = PlaybackState {
            paused: true,
            seconds: 40.0,
            duration: Some(100.0),
            can_pause: true,
            can_seek: true,
            volume: Some(0.3),
            muted: Some(true),
        };
        let start = Some(PlaybackStart {
            seconds: 0.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 720,
        });
        let to = seek_restart(&MediaCommand::SeekTo(90.0), &state, start).unwrap();
        assert_eq!(
            (to.seconds, to.paused, to.volume, to.muted, to.height),
            (90.0, true, 0.3, true, 720)
        );
        let back = seek_restart(&MediaCommand::SeekRelative(-50.0), &state, start).unwrap();
        assert_eq!(back.seconds, 0.0);
        // Past the end is the end; not a seek, or not seekable, is no restart.
        assert_eq!(
            seek_restart(&MediaCommand::SeekTo(500.0), &state, start)
                .unwrap()
                .seconds,
            100.0
        );
        assert!(seek_restart(&MediaCommand::SetPaused(true), &state, start).is_none());
        let fixed = PlaybackState {
            can_seek: false,
            ..state
        };
        assert!(seek_restart(&MediaCommand::SeekTo(10.0), &fixed, start).is_none());
    }

    #[tokio::test]
    async fn removal_and_skip_update_running_queue() {
        // A cold plugin registry is scanned here, outside the deadlines below.
        nd_core::pipeline::init().unwrap();
        let sink = RecordingSink::new();
        let session = MediaSession::start_mirroring(
            sink.clone(),
            vec![fixture("a.mp4"), fixture("b.mp4"), fixture("c.mp4")],
            None,
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), sink.ready.notified())
            .await
            .unwrap();
        session
            .command(MediaCommand::Remove("b.mp4".into()))
            .unwrap();
        session
            .command(MediaCommand::Remove("a.mp4".into()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), sink.ready.notified())
            .await
            .unwrap();
        assert_eq!(
            *sink.started.lock().unwrap(),
            vec![PathBuf::from("a.mp4"), PathBuf::from("c.mp4")]
        );
        assert_eq!(session.status().queue, vec![PathBuf::from("c.mp4")]);
        session.command(MediaCommand::Next).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !session.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(session.status().error.is_none());
    }

    #[tokio::test]
    async fn only_played_out_file_advances() {
        // A cold plugin registry is scanned here, outside the deadlines below.
        nd_core::pipeline::init().unwrap();
        let sink = RecordingSink::new();
        let session = MediaSession::start_mirroring(
            sink.clone(),
            vec![fixture("a.mp4"), fixture("b.mp4"), fixture("c.mp4")],
            None,
        )
        .unwrap();
        sink.ready.notified().await;
        sink.play_out.notify_one();
        tokio::time::timeout(Duration::from_secs(5), sink.ready.notified())
            .await
            .expect("the next file follows one that played out");
        // Stop on the television's remote: the next film must not take it back.
        sink.stop_on_receiver.notify_one();
        let status = finished(&session).await;
        assert_eq!(status.error, None);
        assert_eq!(
            *sink.started.lock().unwrap(),
            [PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]
        );
    }

    /// Whose fault an error is, and whether the item had begun, decide what
    /// becomes of the queue.
    #[tokio::test]
    async fn undecodable_file_is_skipped() {
        nd_core::pipeline::init().unwrap();
        let undecodable = || NdError::Gst("no decoder".into());
        let gone = NdError::Protocol("the receiver stopped responding".into());
        let (never, a_second) = (Duration::ZERO, Duration::from_secs(1));
        // The film cannot be sought, so it plays from its beginning.
        let late = PlaybackStart {
            seconds: 120.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        for (error, start, played_for, skipped) in [
            (undecodable(), None, never, true),
            (undecodable(), None, a_second, false),
            (undecodable(), Some(late), a_second, false),
            (gone, None, never, false),
        ] {
            let case = format!("{error} after {played_for:?} from {start:?}");
            let sink = RecordingSink::new();
            *sink.failure.lock().unwrap() = Some((error, played_for));
            let files = vec![fixture("odd.mp4"), fixture("good.mp4")];
            let session = MediaSession::start_mirroring(sink.clone(), files, start).unwrap();
            sink.play_out.notify_one();
            let ended = finished(&session).await;
            let started = sink.started.lock().unwrap().len();
            assert_eq!(
                (ended.error.is_none(), started > 1),
                (skipped, skipped),
                "{case}"
            );
            if skipped {
                let reason = ended.control_error.unwrap();
                assert!(
                    reason.contains("odd") && reason.contains("no decoder"),
                    "{reason}"
                );
            }
        }

        let sink = RecordingSink::new();
        *sink.failure.lock().unwrap() = Some((undecodable(), never));
        let session = MediaSession::start_mirroring(sink, vec![fixture("odd.mp4")], None).unwrap();
        let error = finished(&session).await.error.unwrap();
        assert!(error.contains("no decoder"), "{error}");
    }

    #[tokio::test]
    async fn stop_leaves_a_silent_address() {
        nd_core::pipeline::init().unwrap();
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/film.mp4", silent.local_addr().unwrap());
        let film = MediaItem::url(address, "video/mp4".into(), "film".into(), false).unwrap();
        let sink = RecordingSink::new();
        let session = MediaSession::start_mirroring(sink.clone(), vec![film], None).unwrap();
        let reading = tokio::time::timeout(Duration::from_secs(10), silent.accept()).await;
        let _unanswered = reading.expect("the film is looked at").unwrap();
        session.stop();
        tokio::time::timeout(Duration::from_secs(2), finished(&session))
            .await
            .expect("Stop does not wait for the address");
        assert!(sink.started.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn held_item_moves_the_sets_volume() {
        nd_core::pipeline::init().unwrap();
        let tv = Television::start(|action, _| {
            Answer::Of(match action {
                "GetVolume" => "<CurrentVolume>40</CurrentVolume>".into(),
                "GetMute" => "<CurrentMute>0</CurrentMute>".into(),
                _ => String::new(),
            })
        })
        .await;
        let sink = RecordingSink::new();
        let start = PlaybackStart {
            seconds: 0.0,
            paused: true,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        let session = MediaSession::start_upnp(
            sink,
            tv.renderer.clone(),
            vec![fixture("a.mkv")],
            0,
            Some(start),
        )
        .unwrap();
        let held = published(&session, |status| status.playback.can_pause).await;
        assert_eq!(held.playback.volume, Some(0.4), "the set's level, not ours");
        session.command(MediaCommand::SetVolume(0.25)).unwrap();
        published(&session, |status| status.playback.volume == Some(0.25)).await;
        let asked = tv.asked("SetVolume");
        assert_eq!(asked.len(), 1);
        assert!(asked[0].contains("<DesiredVolume>25<"), "{asked:?}");
        session.stop();
        finished(&session).await;
    }

    fn playing(volume: f64, muted: bool) -> PlaybackStart {
        PlaybackStart {
            seconds: 0.0,
            paused: false,
            volume,
            muted,
            height: 0,
        }
    }

    fn item(control: &FilePlaybackControl, photo: bool) -> ItemPlayback {
        ItemPlayback {
            control: control.clone(),
            photo,
            photo_started: None,
            polls: 0,
        }
    }

    /// The first volume read of an item is lost; the set answers after it.
    #[tokio::test]
    async fn lost_volume_answer_keeps_the_level() {
        nd_core::pipeline::init().unwrap();
        let mut reads = 0;
        let tv = Television::start(move |action, _| {
            reads += u32::from(action == "GetVolume");
            match action {
                "GetVolume" if reads == 2 => Answer::Silence,
                "GetVolume" => Answer::Of("<CurrentVolume>40</CurrentVolume>".into()),
                "GetMute" => Answer::Of("<CurrentMute>1</CurrentMute>".into()),
                _ => Answer::Of(String::new()),
            }
        })
        .await;
        let sink = RecordingSink::new();
        let files = vec![fixture("a.mkv"), fixture("b.mkv")];
        let start = Some(playing(1.0, false));
        let session =
            MediaSession::start_upnp(sink.clone(), tv.renderer.clone(), files, 0, start).unwrap();
        published(&session, |status| status.playback.volume == Some(0.4)).await;
        session.command(MediaCommand::Next).unwrap();
        published(&session, |_| sink.initial.lock().unwrap().len() == 2).await;
        session.stop();
        finished(&session).await;
        let full = Some(playing(1.0, false));
        assert_eq!(*sink.initial.lock().unwrap(), [full, full]);
    }

    #[tokio::test]
    async fn volume_moves_the_stream_instead() {
        nd_core::pipeline::init().unwrap();
        let tv = Television::start(|_, _| Answer::Refusal).await;
        let renderer = Renderer::new(&tv.renderer).unwrap();
        let shared = Shared::default();
        let (_commands, incoming) = mpsc::channel(1);
        let (_cancel, cancelled) = watch::channel(false);
        let sink = RecordingSink::new();
        let mut queue =
            DecodedQueue::new(sink, Some(&renderer), &shared, cancelled, incoming, None);
        assert!(queue.read_tv_volume().await);
        let control = FilePlaybackControl::default();
        let _film = playing_film(&control);
        let item = item(&control, false);
        queue.command(&MediaCommand::SetVolume(0.25), &item).await;
        assert_eq!(control.state().volume, Some(0.25));
        assert!(tv.asked("SetVolume").is_empty());
    }

    #[tokio::test]
    async fn photo_leaves_after_its_time() {
        nd_core::pipeline::init().unwrap();
        let control = FilePlaybackControl::default();
        let shared = Shared::default();
        let mut photo = item(&control, true);
        assert!(!photo.poll(None, &mut None, &shared).await);
        assert_eq!(photo.photo_started, None, "it does not show yet");
        let _shown = playing_film(&control);
        assert!(!photo.poll(None, &mut None, &shared).await);
        let playback = shared.status.lock().unwrap().playback.clone();
        assert!(!playback.can_pause && !playback.can_seek);
        let started = photo.photo_started.unwrap();
        photo.photo_started = started.checked_sub(Duration::from_secs(PHOTO_SECONDS));
        assert!(photo.poll(None, &mut None, &shared).await);
    }

    /// A television that takes a request and never answers it.
    #[tokio::test]
    async fn stop_interrupts_a_volume_request() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let service = |name: &str| nd_core::sink::UpnpService {
            control_url: format!("http://{address}/{name}"),
            service_type: format!("urn:schemas-upnp-org:service:{name}:1"),
            description_url: None,
        };
        let renderer = Renderer::new(&nd_core::sink::UpnpRenderer {
            address: address.ip(),
            av_transport: service("AVTransport"),
            rendering_control: Some(service("RenderingControl")),
            connection_manager: None,
        })
        .unwrap();
        let shared = Shared::default();
        for paused in [false, true] {
            let (_commands, incoming) = mpsc::channel(1);
            let (cancel, cancelled) = watch::channel(false);
            let start = PlaybackStart {
                paused,
                ..playing(1.0, false)
            };
            let sink = RecordingSink::new();
            let queue = DecodedQueue::new(
                sink.clone(),
                Some(&renderer),
                &shared,
                cancelled,
                incoming,
                Some(start),
            );
            let stopping = async {
                let request = silent.accept().await.unwrap();
                cancel.send(true).unwrap();
                request
            };
            let ended = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(queue.play(vec![fixture("a.mkv")]), stopping).0
            });
            assert!(matches!(ended.await, Ok(Ok(()))), "held paused: {paused}");
            assert!(sink.started.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn seek_restarts_unless_timeline_runs_on() {
        nd_core::pipeline::init().unwrap();
        let control = FilePlaybackControl::default();
        let _film = playing_film(&control);
        let item = item(&control, false);
        let shared = Shared::default();
        let (_commands, incoming) = mpsc::channel(1);
        let (_cancel, cancelled) = watch::channel(false);
        let mut queue = DecodedQueue::new(
            RecordingSink::new(),
            None,
            &shared,
            cancelled,
            incoming,
            None,
        );
        let seek = MediaCommand::SeekTo(12.0);
        let restart = queue.command(&seek, &item).await;
        assert_eq!(restart.map(|start| start.seconds), Some(12.0));
        control.keep_timeline();
        assert!(queue.command(&seek, &item).await.is_none());
        assert_eq!(shared.status.lock().unwrap().control_error, None);
        assert!(control.state().seconds >= 12.0, "sought where it plays");
    }

    #[tokio::test]
    async fn sought_item_held_paused_seeks_again() {
        let shared = Shared::default();
        let (commands, incoming) = mpsc::channel(8);
        let (_cancel, cancelled) = watch::channel(false);
        let start = PlaybackStart {
            seconds: 30.0,
            paused: true,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        let sink = RecordingSink::new();
        let mut decoded = DecodedQueue::new(sink, None, &shared, cancelled, incoming, Some(start));
        // What a seek of a paused film leaves behind.
        decoded.sought = Some(Some(100.0));
        let mut queue = Queue::new(vec![fixture("a.mp4")]);
        let play = async {
            commands
                .send(MediaCommand::SeekRelative(20.0))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let held = shared.status.lock().unwrap().playback.clone();
            commands.send(MediaCommand::SetPaused(false)).await.unwrap();
            held
        };
        let (end, held) = tokio::join!(decoded.hold_while_paused(&mut queue), play);
        assert!(end.is_none(), "played once asked to");
        assert_eq!((held.seconds, held.duration), (50.0, Some(100.0)));
        assert!(held.can_seek);
        assert_eq!(decoded.start.unwrap().seconds, 50.0);
        assert_eq!(shared.status.lock().unwrap().control_error, None);
    }

    #[tokio::test]
    async fn paused_renderer_waits_for_play() {
        // A cold plugin registry is scanned here, outside the deadlines below.
        nd_core::pipeline::init().unwrap();
        let sink = RecordingSink::new();
        let session = MediaSession::start_mirroring(
            sink.clone(),
            vec![fixture("a.mp4")],
            Some(PlaybackStart {
                seconds: 12.0,
                paused: true,
                volume: 0.25,
                muted: true,
                height: 0,
            }),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !session.status().playback.can_pause {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(session.status().playback.paused);
        assert!(sink.started.lock().unwrap().is_empty());
        session.command(MediaCommand::SetVolume(0.37)).unwrap();
        session.command(MediaCommand::SetMute(false)).unwrap();
        session.command(MediaCommand::SetPaused(false)).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sink.ready.notified())
            .await
            .unwrap();
        assert_eq!(
            *sink.initial.lock().unwrap(),
            [Some(PlaybackStart {
                seconds: 12.0,
                paused: false,
                volume: 0.37,
                muted: false,
                height: 0,
            })]
        );
        session.stop();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !session.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(session.status().error.is_none());
    }
}
