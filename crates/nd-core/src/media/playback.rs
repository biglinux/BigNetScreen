//! Control of a file's pipeline once it plays: pause, seek, volume, where it
//! is and whether it reached its end.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gstreamer::{self as gst, prelude::*};

use super::{MediaCommand, PlaybackStart, PlaybackState};

/// `seconds + offset`, clamped to `0..=duration`; `None` for a non-finite
/// position or offset.
pub fn seek_target(seconds: f64, offset: f64, duration: Option<f64>) -> Option<f64> {
    if !seconds.is_finite() || !offset.is_finite() {
        return None;
    }
    let target = (seconds + offset).max(0.0);
    if !target.is_finite() {
        return None;
    }
    Some(
        match duration.filter(|value| value.is_finite() && *value >= 0.0) {
            Some(duration) => target.min(duration),
            None => target,
        },
    )
}

/// Where playback is, from the clock that paces it.
///
/// The decoder answers a position query with how far it has read, and its
/// queues read seconds ahead of the picture being sent. The `identity
/// sync=true` elements release each buffer at its running time, so the
/// segment they carry and the pipeline's running time give the position
/// actually leaving.
fn played_position(pipeline: &gst::Pipeline) -> Option<gst::ClockTime> {
    let running = if pipeline.current_state() == gst::State::Playing {
        pipeline
            .clock()?
            .time()
            .checked_sub(pipeline.base_time()?)?
    } else {
        pipeline.start_time()?
    };
    FILE_SYNCS.iter().find_map(|name| {
        let pad = pipeline.by_name(name)?.static_pad("sink")?;
        let event = pad.sticky_event::<gst::event::Segment>(0)?;
        let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
        segment.to_stream_time(segment.position_from_running_time(running)?)
    })
}

/// The elements that let the file's own picture and sound out on time.
const FILE_SYNCS: [&str; 2] = ["file-video-sync", "file-audio-sync"];

/// Weak access to a file pipeline; never keeps a stopped session alive.
#[derive(Clone, Debug, Default)]
pub struct FilePlaybackControl {
    pipeline: Arc<Mutex<gst::glib::WeakRef<gst::Pipeline>>>,
    /// Whether the end of stream reached each of the pipeline's sinks, by name.
    ended: Arc<Mutex<BTreeMap<String, bool>>>,
    began: Arc<AtomicBool>,
    keeps_timeline: Arc<AtomicBool>,
    /// The pause or resume last asked for, kept when another pipeline takes
    /// the file over.
    pause_asked: Arc<AtomicBool>,
    /// The receiver does not show the file yet, so a pause or resume is only
    /// noted.
    awaits_receiver: Arc<AtomicBool>,
    /// Held while a pause or resume is noted and applied, so that the last one
    /// asked for is the one in force.
    pausing: Arc<Mutex<()>>,
    subtitle_style: Arc<crate::subtitles::SubtitleStyle>,
}

impl FilePlaybackControl {
    /// Controls a file whose subtitle text is drawn in `style`.
    pub fn with_subtitle_style(style: crate::subtitles::SubtitleStyle) -> Self {
        Self {
            subtitle_style: Arc::new(style),
            ..Self::default()
        }
    }

    pub fn attach(&self, pipeline: &gst::Pipeline) {
        style_subtitle_text(pipeline, &self.subtitle_style);
        self.watch_start(pipeline);
        self.watch_end(pipeline);
        self.keeps_timeline.store(false, Ordering::Relaxed);
        self.pipeline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(Some(pipeline));
    }

    /// Attaches to a `pipeline` the session starts itself: a pause or resume
    /// waits for [`Self::release_hold`].
    pub fn attach_held(&self, pipeline: &gst::Pipeline) {
        self.awaits_receiver.store(true, Ordering::SeqCst);
        self.attach(pipeline);
    }

    /// Whether any picture or sound of the film or song has left its pipeline.
    /// The answer outlives the pipeline.
    pub fn began(&self) -> bool {
        self.began.load(Ordering::Relaxed)
    }

    /// Whether the file played out, as opposed to a session ended by its
    /// receiver. The answer outlives the pipeline.
    pub fn played_to_end(&self) -> bool {
        let ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        !ended.is_empty() && ended.values().all(|ended| *ended)
    }

    /// Leaves `sink`, whose track nobody receives, out of [`Self::played_to_end`].
    pub fn ignore_end_of(&self, sink: &str) {
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(sink);
    }

    /// Says that the receiver let go of the file before it had shown all that
    /// was sent, so it did not play out.
    pub fn cut_short(&self) {
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Says that the stream's timestamps run on across a seek. Holds until the
    /// next [`Self::attach`].
    pub fn keep_timeline(&self) {
        self.keeps_timeline.store(true, Ordering::Relaxed);
    }

    /// Whether the file can be sought while it is sent. Otherwise the receiver
    /// would see the timestamps jump, and the file is started again instead.
    pub fn keeps_timeline(&self) -> bool {
        self.keeps_timeline.load(Ordering::Relaxed)
    }

    fn watch_start(&self, pipeline: &gst::Pipeline) {
        self.began.store(false, Ordering::Relaxed);
        for output in FILE_SYNCS
            .iter()
            .filter_map(|name| pipeline.by_name(name)?.static_pad("src"))
        {
            let began = self.began.clone();
            output.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                began.store(true, Ordering::Relaxed);
                gst::PadProbeReturn::Remove
            });
        }
    }

    fn watch_end(&self, pipeline: &gst::Pipeline) {
        let inputs: Vec<(String, gst::Pad)> = pipeline
            .iterate_sinks()
            .into_iter()
            .flatten()
            .filter_map(|sink| Some((sink.name().to_string(), sink.static_pad("sink")?)))
            .collect();
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = inputs
            .iter()
            .map(|(sink, _)| (sink.clone(), false))
            .collect();
        for (sink, input) in inputs {
            let shared = self.ended.clone();
            let on_event = move |ended| {
                let mut marks = shared.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(mark) = marks.get_mut(&sink) {
                    *mark = ended;
                }
            };
            input.add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH,
                move |_, info| {
                    match info.event().map(|event| event.type_()) {
                        Some(gst::EventType::Eos) => on_event(true),
                        // A seek back from the end.
                        Some(gst::EventType::FlushStop) => on_event(false),
                        _ => {}
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        }
    }

    /// [`Self::attach_held`], and, given a start, applies it on a worker before
    /// a receiver can consume any buffers. `Ok(false)` when `cancel` fired
    /// first; the pipeline is then stopped.
    ///
    /// # Errors
    ///
    /// The start is invalid or the pipeline refused it.
    pub async fn attach_and_prepare(
        &self,
        pipeline: &gst::Pipeline,
        start: Option<PlaybackStart>,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
    ) -> crate::Result<bool> {
        self.attach_held(pipeline);
        let Some(start) = start else {
            return Ok(true);
        };
        let control = self.clone();
        let mut prepare = tokio::task::spawn_blocking(move || control.prepare(start));
        tokio::select! {
            result = &mut prepare => {
                result.map_err(|err| crate::NdError::Gst(err.to_string()))??;
                Ok(true)
            }
            _ = cancel.changed() => {
                // Marked as stopped, or the worker could set it going again.
                crate::pipeline::stop(pipeline);
                let _ = prepare.await;
                Ok(false)
            }
        }
    }

    /// Prepare on a worker before a receiver can consume any buffers. A stream
    /// that cannot be sought, such as a radio, keeps its own position.
    ///
    /// # Errors
    ///
    /// The start is invalid, or the pipeline is missing, refuses a step or does
    /// not preroll in time.
    pub fn prepare(&self, start: PlaybackStart) -> crate::Result<()> {
        let start = start.validate()?;
        let pipeline = self
            .pipeline()
            .ok_or_else(|| crate::NdError::Gst("media pipeline is not ready".into()))?;
        // A Miracast screen without speakers gets the picture alone.
        if pipeline
            .by_name(crate::pipeline::FILE_VOLUME_NAME)
            .is_some()
        {
            self.command(&MediaCommand::SetVolume(start.volume))?;
            self.command(&MediaCommand::SetMute(start.muted))?;
        }
        if start.seconds > 0.0 {
            set_paused(&pipeline, true)?;
            let decoder = pipeline
                .by_name(crate::pipeline::FILE_DECODER_NAME)
                .ok_or_else(|| crate::NdError::Gst("media decoder is missing".into()))?;
            // Synthetic live tracks let the pipeline reach PAUSED while an
            // HTTP decoder is still discovering its streams.
            let (result, state, _) = decoder.state(gst::ClockTime::from_seconds(10));
            result.map_err(|e| crate::NdError::Gst(e.to_string()))?;
            if state != gst::State::Paused {
                return Err(crate::NdError::Gst("media preparation timed out".into()));
            }
            if !can_seek(&decoder) {
                tracing::info!("this stream cannot be sought; it plays from where it is");
                return Ok(());
            }
            self.command(&MediaCommand::SeekTo(start.seconds))?;
        }
        Ok(())
    }

    fn pipeline(&self) -> Option<gst::Pipeline> {
        self.pipeline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
    }

    pub fn state(&self) -> PlaybackState {
        let Some(pipeline) = self.pipeline() else {
            return PlaybackState::default();
        };
        let Some(decoder) = pipeline.by_name(crate::pipeline::FILE_DECODER_NAME) else {
            return PlaybackState::default();
        };
        if pipeline.current_state() < gst::State::Paused {
            return PlaybackState::default();
        }
        PlaybackState {
            paused: if self.awaits_receiver.load(Ordering::SeqCst) {
                self.pause_asked.load(Ordering::SeqCst)
            } else {
                pipeline.current_state() == gst::State::Paused
            },
            seconds: played_position(&pipeline)
                .or_else(|| decoder.query_position::<gst::ClockTime>())
                .map(|v| v.seconds_f64())
                .unwrap_or(0.0),
            duration: decoder
                .query_duration::<gst::ClockTime>()
                .map(|v| v.seconds_f64()),
            can_pause: true,
            can_seek: can_seek(&decoder),
            volume: pipeline
                .by_name(crate::pipeline::FILE_VOLUME_NAME)
                .map(|v| v.property("volume")),
            muted: pipeline
                .by_name(crate::pipeline::FILE_VOLUME_NAME)
                .map(|v| v.property("mute")),
        }
    }

    /// Applies one control to the playing file. Blocking: call from the
    /// session worker, never the GTK main thread.
    ///
    /// # Errors
    ///
    /// [`NdError::Gst`](crate::NdError::Gst) when no pipeline is attached or it
    /// refuses the step, and
    /// [`NdError::Unsupported`](crate::NdError::Unsupported) for a control this
    /// playback does not have.
    pub fn command(&self, command: &MediaCommand) -> crate::Result<()> {
        let pipeline = self
            .pipeline()
            .ok_or_else(|| crate::NdError::Gst("media pipeline is not ready".into()))?;
        let state = self.state();
        match command {
            MediaCommand::TogglePause if state.can_pause => {
                self.ask_paused(&pipeline, !state.paused)
            }
            MediaCommand::SetPaused(paused) if state.can_pause => {
                self.ask_paused(&pipeline, *paused)
            }
            MediaCommand::SeekRelative(offset) if state.can_seek => seek(
                &pipeline,
                seek_target(state.seconds, *offset, state.duration),
                gst::SeekFlags::KEY_UNIT,
            ),
            MediaCommand::SeekTo(seconds) if state.can_seek => seek(
                &pipeline,
                seek_target(0.0, *seconds, state.duration),
                gst::SeekFlags::ACCURATE,
            ),
            MediaCommand::SetVolume(level) if level.is_finite() && (0.0..=1.0).contains(level) => {
                let volume = pipeline
                    .by_name(crate::pipeline::FILE_VOLUME_NAME)
                    .ok_or_else(|| {
                        crate::NdError::Unsupported("media volume is unavailable".into())
                    })?;
                volume.set_property("volume", *level);
                Ok(())
            }
            MediaCommand::SetMute(muted) => {
                let volume = pipeline
                    .by_name(crate::pipeline::FILE_VOLUME_NAME)
                    .ok_or_else(|| {
                        crate::NdError::Unsupported("media mute is unavailable".into())
                    })?;
                volume.set_property("mute", *muted);
                Ok(())
            }
            _ => Err(crate::NdError::Unsupported(
                "playback control is not available for this item".into(),
            )),
        }
    }

    fn ask_paused(&self, pipeline: &gst::Pipeline, paused: bool) -> crate::Result<()> {
        let _order = self.pausing.lock().unwrap_or_else(PoisonError::into_inner);
        self.pause_asked.store(paused, Ordering::SeqCst);
        if self.awaits_receiver.load(Ordering::SeqCst) {
            return Ok(());
        }
        set_paused(pipeline, paused)
    }

    /// Says that the receiver shows the file, and pauses it if that was asked
    /// for meanwhile.
    ///
    /// # Errors
    ///
    /// The pipeline is gone or refuses to pause.
    pub async fn release_hold(&self) -> crate::Result<()> {
        let control = self.clone();
        tokio::task::spawn_blocking(move || control.apply_held_pause())
            .await
            .map_err(|err| crate::NdError::Gst(err.to_string()))?
    }

    fn apply_held_pause(&self) -> crate::Result<()> {
        let _order = self.pausing.lock().unwrap_or_else(PoisonError::into_inner);
        self.awaits_receiver.store(false, Ordering::SeqCst);
        if !self.pause_asked.load(Ordering::SeqCst) {
            return Ok(());
        }
        let pipeline = self
            .pipeline()
            .ok_or_else(|| crate::NdError::Gst("media pipeline is not ready".into()))?;
        set_paused(&pipeline, true)
    }
}

fn can_seek(decoder: &gst::Element) -> bool {
    let mut seeking = gst::query::Seeking::new(gst::Format::Time);
    decoder.query(&mut seeking) && seeking.result().0
}

fn set_paused(pipeline: &gst::Pipeline, paused: bool) -> crate::Result<()> {
    let state = if paused {
        gst::State::Paused
    } else {
        gst::State::Playing
    };
    crate::pipeline::change_state(pipeline, state)
}

/// Draws the subtitle text of `pipeline` in `style`. The subtitle overlay
/// picks its renderer once it sees what the subtitle is: a text renderer is
/// styled as it joins; DVD, DVB and Blu-ray subtitles are pictures already.
fn style_subtitle_text(pipeline: &gst::Pipeline, style: &Arc<crate::subtitles::SubtitleStyle>) {
    let Some(overlay) = pipeline.by_name(crate::pipeline::FILE_SUBTITLES_NAME) else {
        return;
    };
    // The overlay hands its own font to the renderer it picks.
    overlay.set_property("font-desc", style.font_description());
    let Ok(overlay) = overlay.downcast::<gst::Bin>() else {
        return;
    };
    let style = style.clone();
    overlay.connect_deep_element_added(move |_, _, element| {
        if element
            .factory()
            .is_some_and(|factory| factory.name() == "textoverlay")
        {
            style.style_text_overlay(element);
        }
    });
}

/// Flushing seek, which keeps a paused pipeline paused.
fn seek(
    pipeline: &gst::Pipeline,
    target: Option<f64>,
    precision: gst::SeekFlags,
) -> crate::Result<()> {
    let target = target.ok_or_else(|| crate::NdError::Gst("invalid seek position".into()))?;
    let position = gst::ClockTime::try_from_seconds_f64(target)
        .map_err(|err| crate::NdError::Gst(err.to_string()))?;
    // A playing pipeline resumes by itself after a flush, and a second flush
    // arriving meanwhile leaves its sink paused for good. So the pipeline is
    // paused until every part has moved.
    let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
    let playing = pending == gst::State::Playing
        || (pending == gst::State::VoidPending && current == gst::State::Playing);
    if playing {
        set_paused(pipeline, true)?;
    }
    let sought = flush_to(pipeline, position, precision);
    if playing {
        set_paused(pipeline, false)?;
    }
    sought
}

/// Moves every part of the file's playback to `position`.
fn flush_to(
    pipeline: &gst::Pipeline,
    position: gst::ClockTime,
    precision: gst::SeekFlags,
) -> crate::Result<()> {
    // The mixer is sought, not just the decoder: a mixer flushed through one
    // input keeps its running time while the picture starts again at zero,
    // which stamps the sound ahead of the picture. Through the file's sound
    // the seek also reaches the decoder; without it, the decoder is sought
    // too.
    let sound_from_file = pipeline
        .by_name(crate::pipeline::FILE_AUDIO_QUEUE_NAME)
        .and_then(|queue| queue.static_pad("sink"))
        .is_some_and(|pad| pad.is_linked());
    let movers: &[&str] = match (
        pipeline.by_name(crate::pipeline::FILE_MIXER_NAME),
        sound_from_file,
    ) {
        (Some(_), true) => &[crate::pipeline::FILE_MIXER_NAME],
        (Some(_), false) => &[
            crate::pipeline::FILE_MIXER_NAME,
            crate::pipeline::FILE_DECODER_NAME,
        ],
        (None, _) => &[crate::pipeline::FILE_DECODER_NAME],
    };
    for mover in movers {
        pipeline
            .by_name(mover)
            .ok_or_else(|| crate::NdError::Gst(format!("media element {mover} is missing")))?
            .seek_simple(gst::SeekFlags::FLUSH | precision, position)
            .map_err(|err| crate::NdError::Gst(format!("{mover}: {err}")))?;
    }
    // A subtitle file is read apart from the decoder: left where it was, its
    // lines would show at their old time against the moved picture.
    if let Some(subtitles) = pipeline.by_name(crate::pipeline::FILE_SUBTITLE_PARSER_NAME) {
        let input = subtitles
            .static_pad("sink")
            .ok_or_else(|| crate::NdError::Gst("the subtitle parser has no input".into()))?;
        // subparse restarts its source before it takes the new segment: a line
        // read first would go out under the old one, and the new never would.
        let hold = input.add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
            |_, _| gst::PadProbeReturn::Ok,
        );
        let sought = subtitles
            .seek_simple(gst::SeekFlags::FLUSH | precision, position)
            .map_err(|err| crate::NdError::Gst(err.to_string()));
        if let Some(hold) = hold {
            input.remove_probe(hold);
        }
        sought?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaKind, MediaSource};
    use crate::pipeline::{
        self, AudioSource, H264Encoder, PipelineGuard, StreamConfig, VideoSource,
    };
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    const LATE_START: PlaybackStart = PlaybackStart {
        seconds: 7.0,
        paused: false,
        volume: 1.0,
        muted: false,
        height: 0,
    };

    /// Waits up to four seconds for both counters to advance by `frames`,
    /// failing on a pipeline error or a stall.
    fn wait_for_both_tracks(
        counts: &[Arc<AtomicUsize>],
        frames: usize,
        pipelines: &[&gst::Pipeline],
        context: impl Fn() -> String,
    ) {
        let now = || {
            counts
                .iter()
                .map(|count| count.load(Ordering::Relaxed))
                .collect::<Vec<_>>()
        };
        let before = now();
        let deadline = Instant::now() + Duration::from_secs(4);
        while now()
            .iter()
            .zip(&before)
            .any(|(count, before)| *count < before + frames)
        {
            assert!(
                Instant::now() < deadline,
                "tracks stalled: before={before:?}, after={:?}, {}",
                now(),
                context()
            );
            for pipeline in pipelines {
                let error = pipeline
                    .bus()
                    .unwrap()
                    .pop_filtered(&[gst::MessageType::Error]);
                assert!(error.is_none(), "{error:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Counts the buffers reaching the `video` and `audio` fakesinks.
    fn count_handoffs(pipeline: &gst::Pipeline) -> Vec<Arc<AtomicUsize>> {
        ["video", "audio"]
            .iter()
            .map(|name| {
                let count = Arc::new(AtomicUsize::new(0));
                let observed = count.clone();
                pipeline
                    .by_name(name)
                    .unwrap()
                    .connect("handoff", false, move |_| {
                        observed.fetch_add(1, Ordering::Relaxed);
                        None
                    });
                count
            })
            .collect()
    }

    /// Freed while it runs, a pipeline takes the process with it.
    #[test]
    fn late_pause_leaves_the_film_stopped() {
        pipeline::init().unwrap();
        let film = gst::parse::launch(&format!(
            "videotestsrc is-live=true name={} ! fakesink",
            pipeline::FILE_DECODER_NAME
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let control = FilePlaybackControl::default();
        control.attach(&film);
        film.set_state(gst::State::Playing).unwrap();
        film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        let (stops, stopping) = std::sync::mpsc::channel();
        film.bus().unwrap().set_sync_handler(move |_, message| {
            // The pipeline holds its state lock here, so the pause waits for it.
            if let gst::MessageView::StateChanged(change) = message.view()
                && change.old() == gst::State::Playing
                && stops.send(()).is_ok()
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            gst::BusSyncReply::Drop
        });
        let paused = std::thread::scope(|scope| {
            scope.spawn(|| pipeline::stop(&film));
            stopping.recv().unwrap();
            control.command(&MediaCommand::SetPaused(true))
        });
        let (_, state, _) = film.state(gst::ClockTime::ZERO);
        // Before the check: a pipeline freed running ends the test run.
        let _ = film.set_state(gst::State::Null);
        assert_eq!(state, gst::State::Null);
        assert!(paused.is_err());
    }

    /// Stop pressed before the film is prepared, its address silent.
    #[tokio::test(flavor = "multi_thread")]
    async fn early_stop_ends_the_preparation() {
        pipeline::init().unwrap();
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let film = VideoSource::Media {
            source: MediaSource::Url(format!("http://{}/film", silent.local_addr().unwrap())),
            kind: MediaKind::Video,
            title: "film".into(),
            subtitle: None,
        };
        let description = format!("{} ! fakesink", film.description());
        let guard = PipelineGuard::new(pipeline::build_pipeline(&description, 0).unwrap().0);
        let (stop, mut cancelled) = tokio::sync::watch::channel(false);
        stop.send(true).unwrap();
        let control = FilePlaybackControl::default();
        let preparing =
            control.attach_and_prepare(guard.pipeline(), Some(LATE_START), &mut cancelled);
        let ended = tokio::time::timeout(Duration::from_secs(5), preparing).await;
        assert!(matches!(ended, Ok(Ok(false))), "{ended:?}");
    }

    /// Mirroring falls back to HTTP, and Miracast tries the next encoder.
    #[tokio::test]
    async fn early_pause_follows_the_file() {
        pipeline::init().unwrap();
        let film = || {
            let film = gst::parse::launch(&format!(
                "videotestsrc is-live=true name={} ! fakesink",
                pipeline::FILE_DECODER_NAME
            ));
            let film = film.unwrap().downcast::<gst::Pipeline>().unwrap();
            film.set_state(gst::State::Playing).unwrap();
            film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
            PipelineGuard::new(film)
        };
        let (first, second) = (film(), film());
        let control = FilePlaybackControl::default();
        control.attach_held(first.pipeline());
        control.command(&MediaCommand::SetPaused(true)).unwrap();
        control.attach_held(second.pipeline());
        assert_eq!(second.pipeline().current_state(), gst::State::Playing);
        control.release_hold().await.unwrap();
        settled(second.pipeline());
        assert_eq!(second.pipeline().current_state(), gst::State::Paused);
    }

    /// The resume comes before the pause that waited for the receiver is applied.
    #[test]
    fn resume_outlasts_the_held_pause() {
        pipeline::init().unwrap();
        let film = gst::parse::launch(&format!(
            "videotestsrc is-live=true name={} ! fakesink",
            pipeline::FILE_DECODER_NAME
        ));
        let guard = PipelineGuard::new(film.unwrap().downcast::<gst::Pipeline>().unwrap());
        let film = guard.pipeline();
        film.set_state(gst::State::Playing).unwrap();
        film.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        let control = FilePlaybackControl::default();
        control.attach_held(film);
        control.command(&MediaCommand::SetPaused(true)).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (free, busy) = std::sync::mpsc::channel::<()>();
            let worker = tokio::task::spawn_blocking(move || busy.recv());
            let released = control.release_hold();
            tokio::pin!(released);
            assert!(futures::poll!(&mut released).is_pending());
            control.command(&MediaCommand::SetPaused(false)).unwrap();
            free.send(()).unwrap();
            worker.await.unwrap().unwrap();
            released.await.unwrap();
        });
        settled(film);
        assert_eq!(film.current_state(), gst::State::Playing);
    }

    #[test]
    fn unseekable_stream_ignores_the_start() {
        pipeline::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "fakesrc name={} ! fakesink",
            pipeline::FILE_DECODER_NAME
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _guard = PipelineGuard::new(pipeline.clone());
        let control = FilePlaybackControl::default();
        control.attach(&pipeline);
        assert!(
            control.command(&MediaCommand::TogglePause).is_err(),
            "nothing plays yet"
        );
        control.prepare(LATE_START).unwrap();
        settled(&pipeline);
        assert!(control.state().can_pause);
        assert!(control.command(&MediaCommand::SeekTo(1.0)).is_err());
        assert!(control.command(&MediaCommand::SeekRelative(1.0)).is_err());
    }

    /// The WFD sender for `source`, with its RTP packets pushed into the
    /// receiver's `wire` appsrc instead of a UDP socket.
    fn wfd_sender_into(
        receiver: &gst::Pipeline,
        source: &VideoSource,
        cfg: &StreamConfig,
    ) -> gst::Pipeline {
        use crate::pipeline::WfdTransport;
        let transport = WfdTransport::new("127.0.0.1".parse().unwrap(), 19000);
        let description = pipeline::wfd_pipeline_description(cfg, source, &transport)
            .replace(
                &format!(
                    "udpsink name=rtpsink host=127.0.0.1 port=19000 bind-port={} sync=true async=false",
                    transport.local_rtp_port
                ),
                "fakesink name=wire-out sync=true async=false signal-handoffs=true",
            )
            .replace(
                &format!(
                    "udpsink host=127.0.0.1 port=19001 bind-port={} sync=false async=false",
                    transport.local_rtp_port + 1
                ),
                "fakesink sync=false async=false",
            );
        assert!(!description.contains("udpsink"));
        let (sender, _) = pipeline::build_pipeline(&description, cfg.latency_ms()).unwrap();
        let appsrc = receiver.by_name("wire").unwrap();
        // Only packet bytes cross the bridge, as with UDP; no seek/flush events.
        sender
            .by_name("wire-out")
            .unwrap()
            .connect("handoff", false, move |values| {
                let mut packet = values[1].get::<gst::Buffer>().unwrap().copy();
                let packet_data = packet.make_mut();
                packet_data.set_pts(None);
                packet_data.set_dts(None);
                packet_data.set_duration(None);
                packet_data.unset_flags(gst::BufferFlags::DISCONT | gst::BufferFlags::RESYNC);
                let _ = appsrc.emit_by_name::<gst::FlowReturn>("push-buffer", &[&packet]);
                None
            });
        sender
    }

    /// A receiver for the WFD RTP stream, fed through the `wire` appsrc and
    /// decoding into the `video` and `audio` fakesinks.
    ///
    /// The sinks do not preroll: the jitter buffer releases nothing before
    /// PLAYING, so a preroll that its first packets cannot complete would
    /// hold the pipeline in PAUSED.
    fn ts_receiver() -> gst::Pipeline {
        let receiver = gst::parse::launch(
            "appsrc name=wire is-live=true do-timestamp=true format=time \
             caps=\"application/x-rtp,media=video,clock-rate=90000,encoding-name=MP2T,payload=33\" \
             ! rtpjitterbuffer latency=30 ! rtpmp2tdepay ! tsdemux name=demux \
             queue name=video-input ! h264parse ! avdec_h264 max-threads=2 \
             ! fakesink name=video sync=false async=false signal-handoffs=true \
             queue name=audio-input ! aacparse ! avdec_aac \
             ! fakesink name=audio sync=false async=false signal-handoffs=true",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let weak_receiver = receiver.downgrade();
        receiver
            .by_name("demux")
            .unwrap()
            .connect_pad_added(move |_, pad| {
                let Some(receiver) = weak_receiver.upgrade() else {
                    return;
                };
                let name = if pad.name().starts_with("video") {
                    "video-input"
                } else if pad.name().starts_with("audio") {
                    "audio-input"
                } else {
                    return;
                };
                let sink = receiver.by_name(name).unwrap().static_pad("sink").unwrap();
                // MPEG-TS updates its program map when the audio track joins.
                if let Some(previous) = sink.peer() {
                    previous.unlink(&sink).unwrap();
                }
                pad.link(&sink).unwrap();
            });
        receiver
    }

    #[test]
    fn volume_and_mute_change_samples() {
        pipeline::init().unwrap();
        let description = format!(
            "audiotestsrc is-live=true samplesperbuffer=480 ! audio/x-raw,rate=48000 ! identity name=filedec {} ! audio/x-raw,format=F32LE ! appsink name=measure sync=false max-buffers=1 drop=true",
            AudioSource::MediaFile { track: Some(0) }.description()
        );
        let pipeline = gst::parse::launch(&description)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let _guard = PipelineGuard::new(pipeline.clone());
        let control = FilePlaybackControl::default();
        control.attach(&pipeline);
        pipeline.set_state(gst::State::Playing).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        let sink = pipeline.by_name("measure").unwrap();
        let rms = || {
            let mut result = 0.0;
            // Discard frames already in flight when the command was applied.
            for _ in 0..8 {
                let sample = sink
                    .emit_by_name::<Option<gst::Sample>>(
                        "try-pull-sample",
                        &[&gst::ClockTime::from_seconds(1)],
                    )
                    .expect("audio frame");
                let buffer = sample.buffer().unwrap().map_readable().unwrap();
                let samples: Vec<f64> = buffer
                    .as_slice()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f64::from(f32::from_le_bytes(*b)))
                    .collect();
                result = (samples.iter().map(|v| v * v).sum::<f64>() / samples.len() as f64).sqrt();
            }
            result
        };
        // The mixer sends silence until the first sound arrives.
        assert!((0..50).any(|_| rms() > 0.1));
        let full = rms();
        control.command(&MediaCommand::SetVolume(0.25)).unwrap();
        assert!((rms() / full - 0.25).abs() < 0.02);
        assert!(control.command(&MediaCommand::SetVolume(f64::NAN)).is_err());
        control.command(&MediaCommand::SetMute(true)).unwrap();
        assert_eq!(rms(), 0.0);
        control.command(&MediaCommand::SetMute(false)).unwrap();
        assert!((rms() / full - 0.25).abs() < 0.02);
        assert_eq!(control.state().volume, Some(0.25));
        assert_eq!(control.state().muted, Some(false));
    }

    #[test]
    fn seeking_clamps_and_rejects_invalid_positions() {
        assert_eq!(seek_target(3.0, -10.0, Some(60.0)), Some(0.0));
        assert_eq!(seek_target(57.0, 10.0, Some(60.0)), Some(60.0));
        assert_eq!(seek_target(57.0, 10.0, None), Some(67.0));
        assert_eq!(seek_target(f64::NAN, 10.0, None), None);
        assert_eq!(seek_target(0.0, f64::INFINITY, None), None);
    }

    /// A WebM film with a tone of `frames` pictures at 30 a second, a key
    /// frame each second.
    fn film(name: &str, frames: u32) -> (PathBuf, VideoSource) {
        pipeline::init().expect("GStreamer starts");
        let path = std::env::temp_dir().join(format!("bns-{name}-{}.mkv", std::process::id()));
        pipeline::write_test_media(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" videotestsrc num-buffers={frames} ! video/x-raw,width=160,height=90,framerate=30/1 ! vp8enc deadline=1 keyframe-max-dist=30 ! mux. audiotestsrc num-buffers={} ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
            path.display(),
            // 48000 samples a second, 1024 a buffer.
            frames * 1600 / 1024
        ));
        let source = video_of(&path);
        (path, source)
    }

    fn video_of(path: &Path) -> VideoSource {
        VideoSource::Media {
            source: MediaSource::File(path.to_path_buf()),
            kind: MediaKind::Video,
            title: "test".into(),
            subtitle: None,
        }
    }

    /// Plays `source` into the counted `video` and `audio` fakesinks, once it
    /// can be sought.
    fn play_locally(source: &VideoSource) -> (PipelineGuard, FilePlaybackControl) {
        let description = format!(
            "{} ! fakesink name=video sync=true signal-handoffs=true {} ! fakesink name=audio sync=true signal-handoffs=true",
            source.description(),
            AudioSource::MediaFile { track: Some(0) }.description()
        );
        let (pipeline, _) = pipeline::build_pipeline(&description, 0).expect("it builds");
        let guard = PipelineGuard::new(pipeline.clone());
        pipeline.set_state(gst::State::Playing).expect("it plays");
        settled(&pipeline);
        let control = FilePlaybackControl::default();
        control.attach(&pipeline);
        // A loaded machine prerolls late: the file can be sought only then.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !control.state().can_seek || control.state().paused {
            assert!(Instant::now() < deadline, "{:?}", control.state());
            std::thread::sleep(Duration::from_millis(50));
        }
        (guard, control)
    }

    /// Waits for a state change under way to end.
    fn settled(pipeline: &gst::Pipeline) {
        pipeline
            .state(gst::ClockTime::from_seconds(3))
            .0
            .expect("the state change ends");
    }

    #[test]
    fn mirrored_transport_survives_pause_and_seek() {
        // The sender's latency follows the global profile.
        let _lock = crate::latency::exclusive();
        let (path, source) = film("transport-playback", 600);
        let receiver = ts_receiver();
        let _receiver_guard = PipelineGuard::new(receiver.clone());
        let counts = count_handoffs(&receiver);
        receiver.set_state(gst::State::Playing).unwrap();
        let cfg = StreamConfig {
            width: 320,
            height: 240,
            fps: 30,
            encoder: H264Encoder::X264,
            audio: AudioSource::MediaFile { track: Some(0) },
            ..Default::default()
        };
        let sender = wfd_sender_into(&receiver, &source, &cfg);
        let guard = PipelineGuard::new(sender.clone());
        sender.set_state(gst::State::Playing).unwrap();
        settled(&sender);
        let control = FilePlaybackControl::default();
        control.attach(&sender);
        let flowing = || {
            wait_for_both_tracks(&counts, 4, &[&sender, &receiver], || {
                format!("playback={:?}", control.state())
            })
        };
        flowing();
        control.command(&MediaCommand::TogglePause).unwrap();
        settled(&sender);
        assert!(control.state().paused);
        control.command(&MediaCommand::SeekRelative(5.0)).unwrap();
        settled(&sender);
        control.command(&MediaCommand::TogglePause).unwrap();
        flowing();
        control.command(&MediaCommand::SeekRelative(-10.0)).unwrap();
        flowing();
        drop(guard);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn local_file_survives_pause_and_seek() {
        let (path, source) = film("playback", 360);
        let (guard, control) = play_locally(&source);
        let pipeline = guard.pipeline();
        let counts = count_handoffs(pipeline);
        wait_for_both_tracks(&counts, 1, &[pipeline], || "at the start".into());
        assert!(control.began());
        control.command(&MediaCommand::TogglePause).unwrap();
        settled(pipeline);
        assert!(control.state().paused);
        let before = control.state().seconds;
        control.command(&MediaCommand::SetPaused(true)).unwrap();
        settled(pipeline);
        assert!(control.state().paused, "explicit pause is idempotent");
        std::thread::sleep(Duration::from_millis(200));
        assert!((control.state().seconds - before).abs() < 0.1);
        for seek in [MediaCommand::SeekRelative(4.0), MediaCommand::SeekTo(4.0)] {
            control.command(&seek).unwrap();
            settled(pipeline);
            assert!(control.state().paused, "{seek:?} must preserve pause");
        }
        control.command(&MediaCommand::TogglePause).unwrap();
        settled(pipeline);
        wait_for_both_tracks(&counts, 1, &[pipeline], || {
            format!("playback={:?}", control.state())
        });
        assert!(control.state().seconds >= 3.0, "{:?}", control.state());
        control.command(&MediaCommand::SeekRelative(-10.0)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            control.state().seconds < 3.0,
            "backward seek must reach start: {:?}",
            control.state()
        );
        drop(guard);
        assert!(!control.state().can_pause);
        std::fs::remove_file(path).unwrap();
    }

    /// A second flush reaching a pipeline on its way back to PLAYING leaves a
    /// sink paused for good.
    #[test]
    fn playing_file_pauses_to_seek() {
        let (path, source) = film("seek-pause", 360);
        let (guard, control) = play_locally(&source);
        let pipeline = guard.pipeline();
        let sought_in = Arc::new(Mutex::new(Vec::new()));
        let seen = sought_in.clone();
        let watched = pipeline.downgrade();
        pipeline
            .by_name(pipeline::FILE_MIXER_NAME)
            .and_then(|mixer| mixer.static_pad("src"))
            .unwrap()
            .add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
                if let Some(event) = info.event()
                    && event.type_() == gst::EventType::Seek
                    && let Some(pipeline) = watched.upgrade()
                {
                    let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
                    let target = if pending == gst::State::VoidPending {
                        current
                    } else {
                        pending
                    };
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(target);
                }
                gst::PadProbeReturn::Ok
            });
        control.command(&MediaCommand::SeekTo(4.0)).unwrap();
        settled(pipeline);
        assert_eq!(pipeline.current_state(), gst::State::Playing);
        let sought_in = sought_in.lock().unwrap();
        assert_eq!(*sought_in, [gst::State::Paused]);
        drop(guard);
        std::fs::remove_file(path).unwrap();
    }
}
