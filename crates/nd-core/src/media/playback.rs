//! Control of a file's pipeline once it plays: pause, seek, volume, where it
//! is and whether it reached its end.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gstreamer::{self as gst, prelude::*};

use super::{MediaCommand, PlaybackStart, PlaybackState};
use crate::pipeline::{FILE_AUDIO_SYNC_NAME, FILE_PHOTO_NAME, FILE_VIDEO_SYNC_NAME};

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
const FILE_SYNCS: [&str; 2] = [FILE_VIDEO_SYNC_NAME, FILE_AUDIO_SYNC_NAME];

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

    /// Whether any picture or sound of the file has left its pipeline.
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
            .chain([&FILE_PHOTO_NAME])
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
mod tests;
