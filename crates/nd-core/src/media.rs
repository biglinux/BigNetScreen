//! Files and URLs played to a receiver: what they contain, the frame a
//! television is sent them in, and control of a file pipeline once it plays.
//!
//! Shared by every protocol because the kind of file decides how it is
//! played: a Chromecast is handed the file and decodes it, a Miracast receiver
//! is a screen and is sent a picture (`crate::pipeline::VideoSource::Media`).
//! A photo has no sound, a song has no picture, and a film may lack either,
//! each of which stalls a pipeline built for the other.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gstreamer::{self as gst, prelude::*};

/// Maximum files in one playback queue, including additions to a selection.
pub const MAX_FILES: usize = 1000;

#[derive(Clone, PartialEq, Eq)]
pub enum MediaSource {
    File(std::path::PathBuf),
    Url(String),
}

impl std::fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
            // Stream URLs can contain credentials and temporary access tokens.
            Self::Url(_) => f.write_str("Url(<redacted>)"),
        }
    }
}

/// What a media file contains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
    Music,
}

/// Playback controls, independent of the protocol carrying the file.
#[derive(Clone, Debug, PartialEq)]
pub enum MediaCommand {
    TogglePause,
    SetPaused(bool),
    SeekRelative(f64),
    SeekTo(f64),
    SetVolume(f64),
    SetMute(bool),
    Next,
    Remove(std::path::PathBuf),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackState {
    pub paused: bool,
    pub seconds: f64,
    pub duration: Option<f64>,
    pub can_pause: bool,
    pub can_seek: bool,
    /// Per-media level, 0..=1. None means this output cannot report/control it.
    pub volume: Option<f64>,
    pub muted: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaybackStart {
    pub seconds: f64,
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    /// The height of the frame a decoded file is sent in, 0 for the file's
    /// own size. See [`tv_frame`].
    pub height: u32,
}

impl PlaybackStart {
    /// # Errors
    ///
    /// [`NdError::Unsupported`](crate::NdError::Unsupported) when the position,
    /// the volume or the height is out of range.
    pub fn validate(self) -> crate::Result<Self> {
        if !self.volume.is_finite()
            || !(0.0..=1.0).contains(&self.volume)
            || gst::ClockTime::try_from_seconds_f64(self.seconds).is_err()
            || !(self.height == 0 || (240..=TV_FRAME_MAX.1).contains(&self.height))
        {
            return Err(crate::NdError::Unsupported(
                "invalid initial playback position, volume or resolution".into(),
            ));
        }
        Ok(self)
    }
}

/// The tracks of a file a decoder sends, as the person chose them in a player.
///
/// A place counts the file's tracks of that kind in the order its container
/// lists them, which is the order a player's track menu shows them in.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackChoice {
    /// The audio track's place, or `None` to send no sound.
    pub audio: Option<u32>,
    /// The subtitle shown over the picture.
    pub subtitle: Option<Subtitle>,
    /// How the subtitle looks.
    pub subtitle_style: crate::subtitles::SubtitleStyle,
}

impl Default for TrackChoice {
    /// The first audio track and no subtitle: what a receiver fetching the
    /// file itself plays.
    fn default() -> Self {
        Self {
            audio: Some(0),
            subtitle: None,
            subtitle_style: crate::subtitles::SubtitleStyle::default(),
        }
    }
}

impl TrackChoice {
    /// Whether a receiver that fetches the file itself plays these tracks:
    /// the first sound, and no subtitle, so no style to draw.
    pub fn is_default(&self) -> bool {
        self.audio == Some(0) && self.subtitle.is_none()
    }
}

/// The highest track place a [`TrackChoice`] may name: each place before the
/// chosen one costs the pipeline a branch.
pub const MAX_TRACK_PLACE: u32 = 63;

/// A subtitle drawn into the picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Subtitle {
    /// The place among the file's subtitle tracks.
    Track(u32),
    /// A subtitle file beside the video, such as an `.srt`.
    File(std::path::PathBuf),
}

/// The largest frame a television is sent: 4K UHD.
const TV_FRAME_MAX: (u32, u32) = (3840, 2160);

/// The frame a television is sent this file in.
///
/// Always 16:9, black bars included: a television stretches whatever frame it
/// gets over its whole screen. `height` picks the frame; 0 asks for the file's
/// own size, the smallest 16:9 frame that holds its picture, so nothing is
/// scaled that did not need to be. `None` when the file has no picture or
/// could not be read in time. Blocking: it reads the file's headers.
pub fn tv_frame(source: &MediaSource, height: u32) -> Option<(u32, u32)> {
    if height > 0 {
        return Some(frame_of_height(height));
    }
    picture_size(source).map(frame_holding)
}

/// The smallest 16:9 frame that holds a picture of this size.
fn frame_holding((width, height): (u32, u32)) -> (u32, u32) {
    let holding = (u64::from(width) * 9).div_ceil(16);
    frame_of_height(height.max(u32::try_from(holding).unwrap_or(u32::MAX)))
}

fn frame_of_height(height: u32) -> (u32, u32) {
    let height = height.clamp(2, TV_FRAME_MAX.1) & !1;
    ((height * 16 / 9 + 1) & !1, height)
}

/// The size the file's picture is shown at, pixel shape included.
fn picture_size(source: &MediaSource) -> Option<(u32, u32)> {
    let discovered = discover(source)?;
    let video = discovered.video_streams().into_iter().next()?;
    let par = video.par();
    let (numer, denom) = (
        u64::try_from(par.numer()).ok().filter(|n| *n > 0)?,
        u64::try_from(par.denom()).ok().filter(|d| *d > 0)?,
    );
    let width = u32::try_from(u64::from(video.width()) * numer / denom).ok()?;
    Some((width, video.height())).filter(|&(w, h)| w > 0 && h > 0)
}

/// How many pictures a second the file shows, rounded up; `None` for a
/// still picture, sound alone or a file that could not be read. Blocking.
pub fn frame_rate(source: &MediaSource) -> Option<u32> {
    let video = discover(source)?.video_streams().into_iter().next()?;
    let rate = video.framerate();
    let (numer, denom) = (
        u32::try_from(rate.numer()).ok().filter(|n| *n > 0)?,
        u32::try_from(rate.denom()).ok().filter(|d| *d > 0)?,
    );
    Some(numer.div_ceil(denom))
}

/// How long the file plays, read from its headers. Blocking.
pub fn duration(source: &MediaSource) -> Option<f64> {
    discover(source)?
        .duration()
        .map(|duration| duration.seconds_f64())
        .filter(|seconds| *seconds > 0.0)
}

/// Whether every Cast receiver plays every stream of the file as it is, by
/// Google's list for the oldest of them: 8-bit H.264 up to High at level 4.1
/// or VP8, both up to 1080p, and AAC, MP3, Opus, Vorbis, FLAC or PCM sound. A
/// receiver cannot be asked what it decodes, so VP9, HEVC and larger
/// pictures, which only newer ones play, are decoded here. The container is
/// no guide: a `.webm` may carry AV1. `None` when the file could not be read.
/// Blocking.
pub fn cast_plays_streams(source: &MediaSource) -> Option<bool> {
    use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
    let discovered = discover(source)?;
    let video = discovered.video_streams().into_iter().map(|s| s.caps());
    let audio = discovered.audio_streams().into_iter().map(|s| s.caps());
    Some(video.chain(audio).all(|caps| {
        caps.and_then(|caps| caps.structure(0).map(cast_plays_stream))
            .unwrap_or(false)
    }))
}

/// Whether the file's `place`-th subtitle track is text, which a receiver can
/// be sent as text, rather than pictures (DVD, DVB, Blu-ray), which are
/// drawn into the picture. `None` when the file could not be read or has no
/// such track. Blocking.
pub fn subtitle_is_text(source: &MediaSource, place: u32) -> Option<bool> {
    use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
    let discovered = discover(source)?;
    let track = discovered
        .subtitle_streams()
        .into_iter()
        .nth(usize::try_from(place).ok()?)?;
    let caps = track.caps()?;
    let name = caps.structure(0)?.name();
    Some(
        name.starts_with("text/")
            || matches!(name.as_str(), "application/x-ass" | "application/x-ssa"),
    )
}

/// A film's streams in the terms DLNA names its MP4 profiles by
/// (`AVC_MP4_HP_HD_AAC`): the H.264 profile, whether the picture is HD, and
/// the sound a receiver plays first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcFilm {
    pub profile: AvcProfile,
    /// Taller than standard definition's 576 lines.
    pub hd: bool,
    /// `None` for a film without sound.
    pub audio: Option<FilmAudio>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvcProfile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilmAudio {
    Aac,
    Mp3,
}

/// Describes a film that a DLNA profile can name: one 8-bit H.264 picture,
/// and AAC or MP3 as its first sound, the formats every television listing
/// `video/mp4` decodes. `None` for anything else, or a file that could not
/// be read. Blocking.
pub fn avc_film(source: &MediaSource) -> Option<AvcFilm> {
    use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
    let discovered = discover(source)?;
    let [video] = discovered.video_streams().try_into().ok()?;
    let caps = video.caps()?;
    let picture = caps.structure(0)?;
    if picture.name() != "video/x-h264"
        || picture
            .get::<u32>("bit-depth-luma")
            .is_ok_and(|depth| depth != 8)
    {
        return None;
    }
    let profile = match picture.get::<&str>("profile").ok()? {
        "baseline" | "constrained-baseline" => AvcProfile::Baseline,
        "main" => AvcProfile::Main,
        "high" | "progressive-high" | "constrained-high" => AvcProfile::High,
        _ => return None,
    };
    let audio = match discovered.audio_streams().first() {
        None => None,
        Some(sound) => {
            let caps = sound.caps()?;
            let sound = caps.structure(0)?;
            match (sound.name().as_str(), sound.get::<i32>("mpegversion")) {
                ("audio/mpeg", Ok(2 | 4)) => Some(FilmAudio::Aac),
                ("audio/mpeg", Ok(1)) if mp3_or_aac(sound) => Some(FilmAudio::Mp3),
                _ => return None,
            }
        }
    };
    Some(AvcFilm {
        profile,
        hd: video.height() > 576,
        audio,
    })
}

pub(crate) fn cast_plays_stream(stream: &gst::StructureRef) -> bool {
    match stream.name().as_str() {
        "video/x-h264" => avc_every_cast_plays(stream) && within_full_hd(stream),
        "video/x-vp8" => within_full_hd(stream),
        "audio/x-opus" | "audio/x-vorbis" | "audio/x-flac" | "audio/x-raw" => true,
        "audio/mpeg" => mp3_or_aac(stream),
        _ => false,
    }
}

/// 8-bit H.264 up to High profile at level 4.1, which a first Chromecast
/// decodes.
fn avc_every_cast_plays(stream: &gst::StructureRef) -> bool {
    let profile = stream.get::<&str>("profile").is_ok_and(|profile| {
        matches!(
            profile,
            "baseline"
                | "constrained-baseline"
                | "main"
                | "high"
                | "progressive-high"
                | "constrained-high"
        )
    });
    let eight_bit = stream
        .get::<u32>("bit-depth-luma")
        .map_or(true, |depth| depth == 8);
    let level = stream
        .get::<&str>("level")
        .ok()
        .and_then(|level| {
            let (major, minor) = level.split_once('.').unwrap_or((level, "0"));
            Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
        })
        .is_some_and(|level| level <= (4, 1));
    profile && eight_bit && level
}

/// At most 1920 by 1080 pixels, either way round.
fn within_full_hd(stream: &gst::StructureRef) -> bool {
    match (stream.get::<i32>("width"), stream.get::<i32>("height")) {
        (Ok(width), Ok(height)) => {
            let (long, short) = (width.max(height), width.min(height));
            long <= 1920 && short <= 1080
        }
        _ => false,
    }
}

/// MPEG-1 layer 3 (MP3), or AAC; layer 2 is not played.
pub(crate) fn mp3_or_aac(stream: &gst::StructureRef) -> bool {
    match stream.get::<i32>("mpegversion") {
        Ok(1) => stream.get::<i32>("layer").map_or(true, |layer| layer == 3),
        Ok(2 | 4) => true,
        _ => false,
    }
}

/// What GStreamer can tell of a file without playing it; up to five seconds,
/// twice for one whose picture only the graphics card decodes.
pub(crate) fn discover(source: &MediaSource) -> Option<gstreamer_pbutils::DiscovererInfo> {
    crate::pipeline::init().ok()?;
    let uri = match source {
        MediaSource::File(path) => gst::glib::filename_to_uri(path, None).ok()?.to_string(),
        MediaSource::Url(uri) => uri.clone(),
    };
    let timeout = gst::ClockTime::from_seconds(5);
    let discoverer = gstreamer_pbutils::Discoverer::new(timeout).ok()?;
    let skipped = Arc::new(AtomicBool::new(false));
    let in_setup = skipped.clone();
    discoverer.connect_source_setup(move |_, source| {
        if let Some(decoder) = source.parent() {
            skip_hardware_decoders(&decoder, in_setup.clone());
        }
    });
    let described = discoverer.discover_uri(&uri).ok();
    let undecoded = described.as_ref().is_none_or(|info| {
        info.result() == gstreamer_pbutils::DiscovererResult::MissingPlugins
            && info.video_streams().is_empty()
    });
    if !undecoded || !skipped.load(Ordering::Relaxed) {
        return described;
    }
    let discoverer = gstreamer_pbutils::Discoverer::new(timeout).ok()?;
    discoverer.discover_uri(&uri).ok()
}

/// Leaves the graphics card alone while a file is only described: opening its
/// decoder takes longer than reading the file, and one file waits for another.
/// `skipped` tells whether there was one.
fn skip_hardware_decoders(uridecodebin: &gst::Object, skipped: Arc<AtomicBool>) {
    uridecodebin.connect("autoplug-select", false, move |arguments| {
        let hardware = arguments[3]
            .get::<gst::ElementFactory>()
            .is_ok_and(|factory| factory.has_type(gst::ElementFactoryType::HARDWARE));
        skipped.fetch_or(hardware, Ordering::Relaxed);
        let answers = gst::glib::Type::from_name("GstAutoplugSelectResult")
            .and_then(gst::glib::EnumClass::with_type)?;
        answers.to_value_by_nick(if hardware { "skip" } else { "try" })
    });
}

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
    ["file-video-sync", "file-audio-sync"]
        .iter()
        .find_map(|name| {
            let pad = pipeline.by_name(name)?.static_pad("sink")?;
            let event = pad.sticky_event::<gst::event::Segment>(0)?;
            let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
            segment.to_stream_time(segment.position_from_running_time(running)?)
        })
}

/// Weak access to a file pipeline; never keeps a stopped session alive.
#[derive(Clone, Debug, Default)]
pub struct FilePlaybackControl {
    pipeline: Arc<Mutex<gst::glib::WeakRef<gst::Pipeline>>>,
    /// Whether the end of stream reached each of the pipeline's sinks, by name.
    ended: Arc<Mutex<BTreeMap<String, bool>>>,
    keeps_timeline: Arc<AtomicBool>,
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
        self.watch_end(pipeline);
        self.keeps_timeline.store(false, Ordering::Relaxed);
        self.pipeline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(Some(pipeline));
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

    /// Attaches to `pipeline` and, given a start, applies it on a worker
    /// before a receiver can consume any buffers. `Ok(false)` when `cancel`
    /// fired first; the pipeline is then stopped.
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
        self.attach(pipeline);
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
                let _ = pipeline.set_state(gst::State::Null);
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
            pipeline
                .set_state(gst::State::Paused)
                .map_err(|e| crate::NdError::Gst(e.to_string()))?;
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
            paused: pipeline.current_state() == gst::State::Paused,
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
            MediaCommand::TogglePause if state.can_pause => set_paused(&pipeline, !state.paused),
            MediaCommand::SetPaused(paused) if state.can_pause => set_paused(&pipeline, *paused),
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
    pipeline
        .set_state(state)
        .map(|_| ())
        .map_err(|err| crate::NdError::Gst(err.to_string()))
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while now()
            .iter()
            .zip(&before)
            .any(|(count, before)| *count < before + frames)
        {
            assert!(
                std::time::Instant::now() < deadline,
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
            std::thread::sleep(std::time::Duration::from_millis(50));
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

    #[test]
    fn unseekable_stream_plays_from_where_it_is() {
        crate::pipeline::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "fakesrc name={} ! fakesink",
            crate::pipeline::FILE_DECODER_NAME
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _guard = crate::pipeline::PipelineGuard::new(pipeline.clone());
        let control = FilePlaybackControl::default();
        control.attach(&pipeline);
        control
            .prepare(PlaybackStart {
                seconds: 7.0,
                paused: false,
                volume: 1.0,
                muted: false,
                height: 0,
            })
            .unwrap();
    }

    /// The WFD sender for `source`, with its RTP packets pushed into the
    /// receiver's `wire` appsrc instead of a UDP socket.
    fn wfd_sender_into(
        receiver: &gst::Pipeline,
        source: &crate::pipeline::VideoSource,
        cfg: &crate::pipeline::StreamConfig,
    ) -> gst::Pipeline {
        use crate::pipeline::{self, WfdTransport};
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

    /// Oracle: Google's Cast media list for the first Chromecast.
    #[test]
    fn every_cast_plays_full_hd_h264() {
        crate::pipeline::init().unwrap();
        let h264 = |profile: &str, level: &str, depth: u32, width: i32, height: i32| {
            gst::Structure::builder("video/x-h264")
                .field("profile", profile)
                .field("level", level)
                .field("bit-depth-luma", depth)
                .field("width", width)
                .field("height", height)
                .build()
        };
        assert!(cast_plays_stream(&h264("high", "4.1", 8, 1920, 1080)));
        assert!(cast_plays_stream(&h264("main", "4", 8, 1912, 816)));
        assert!(cast_plays_stream(&h264("high", "3.1", 8, 720, 1280)));
        for (stream, why) in [
            (h264("high", "4.2", 8, 1920, 1080), "level 4.2"),
            (h264("high-10", "4.1", 10, 1920, 1080), "10 bits"),
            (h264("high", "5.1", 8, 3840, 2160), "4K"),
            (h264("high-4:4:4", "4", 8, 1280, 720), "4:4:4"),
        ] {
            assert!(!cast_plays_stream(&stream), "{why}");
        }
        let vp9 = gst::Structure::builder("video/x-vp9")
            .field("width", 1280i32)
            .field("height", 720i32)
            .build();
        assert!(!cast_plays_stream(&vp9), "VP9 is newer receivers' only");
    }

    #[test]
    fn file_streams_are_read() {
        crate::pipeline::init().unwrap();
        let dir = std::env::temp_dir();
        let played = dir.join(format!("bns-codecs-vp8-{}.webm", std::process::id()));
        let unplayed = dir.join(format!("bns-codecs-theora-{}.mkv", std::process::id()));
        let film = dir.join(format!("bns-codecs-h264-{}.mp4", std::process::id()));
        let deep = dir.join(format!("bns-codecs-h264-10bit-{}.mp4", std::process::id()));
        let h264 =
            |format| format!("videoconvert ! video/x-raw,format={format} ! x264enc ! h264parse");
        for (path, mux, video, audio) in [
            (&played, "webmmux", "vp8enc deadline=1".into(), "vorbisenc"),
            (&unplayed, "matroskamux", "theoraenc".into(), "vorbisenc"),
            (&film, "mp4mux", h264("I420"), "avenc_aac ! aacparse"),
            (&deep, "mp4mux", h264("I420_10LE"), "avenc_aac ! aacparse"),
        ] {
            crate::pipeline::write_test_media(&format!(
                "{mux} name=mux ! filesink location=\"{}\" videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48,framerate=10/1 ! {video} ! mux. audiotestsrc num-buffers=10 ! {audio} ! mux.",
                path.display()
            ));
        }
        assert_eq!(
            cast_plays_streams(&MediaSource::File(played.clone())),
            Some(true)
        );
        assert_eq!(
            cast_plays_streams(&MediaSource::File(unplayed.clone())),
            Some(false)
        );
        assert_eq!(
            cast_plays_streams(&MediaSource::File(dir.join("bns-missing.webm"))),
            None
        );
        // DLNA names an H.264 film with AAC, and has no MP4 profile for VP8
        // with Vorbis, though both reach a Chromecast as they are.
        assert_eq!(
            avc_film(&MediaSource::File(film.clone())),
            Some(AvcFilm {
                profile: AvcProfile::High,
                hd: false,
                audio: Some(FilmAudio::Aac),
            })
        );
        assert_eq!(
            cast_plays_streams(&MediaSource::File(film.clone())),
            Some(true)
        );
        assert_eq!(avc_film(&MediaSource::File(played.clone())), None);
        // No DLNA profile names 10-bit H.264, which few televisions decode.
        assert_eq!(avc_film(&MediaSource::File(deep.clone())), None);
        // Ten frames a second, as the fixture was written.
        assert_eq!(frame_rate(&MediaSource::File(played.clone())), Some(10));
        for path in [played, unplayed, film, deep] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn tv_frame_is_16_by_9() {
        let file = MediaSource::File("/nonexistent.mkv".into());
        for (height, frame) in [
            (720, (1280, 720)),
            (1080, (1920, 1080)),
            (1440, (2560, 1440)),
            (2160, (3840, 2160)),
            (480, (854, 480)),
        ] {
            assert_eq!(tv_frame(&file, height), Some(frame), "{height}");
        }
        // A 2.39:1 film keeps its width; a 4:3 one keeps its height; nothing
        // grows past 4K.
        assert_eq!(frame_holding((1920, 802)), (1920, 1080));
        assert_eq!(frame_holding((1440, 1080)), (1920, 1080));
        assert_eq!(frame_holding((4096, 2160)), (3840, 2160));
        // A width read from a hostile header must not overflow the arithmetic.
        assert_eq!(frame_holding((u32::MAX, 1)), (3840, 2160));
        let start = |height| PlaybackStart {
            seconds: 0.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height,
        };
        assert!(start(100).validate().is_err());
        assert!(start(4320).validate().is_err());
        assert!(start(1080).validate().is_ok());
        assert!(start(0).validate().is_ok());
    }

    #[test]
    fn volume_and_mute_change_samples() {
        use crate::pipeline::{AudioSource, PipelineGuard};
        crate::pipeline::init().unwrap();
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

    #[test]
    fn mirrored_transport_survives_pause_and_seek() {
        use crate::pipeline::{
            self, AudioSource, H264Encoder, PipelineGuard, StreamConfig, VideoSource,
        };
        // The sender's latency follows the global profile.
        let _lock = crate::latency::exclusive();
        pipeline::init().unwrap();
        let path =
            std::env::temp_dir().join(format!("bns-transport-playback-{}.mkv", std::process::id()));
        crate::pipeline::write_test_media(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" videotestsrc num-buffers=600 ! video/x-raw,width=160,height=90,framerate=30/1 ! vp8enc deadline=1 keyframe-max-dist=30 ! mux. audiotestsrc num-buffers=938 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
            path.display()
        ));
        let receiver = ts_receiver();
        let _receiver_guard = PipelineGuard::new(receiver.clone());
        let counts = count_handoffs(&receiver);
        receiver.set_state(gst::State::Playing).unwrap();
        let source = VideoSource::Media {
            source: crate::media::MediaSource::File(path.clone()),
            kind: MediaKind::Video,
            title: "test".into(),
            subtitle: None,
        };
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
        sender.state(gst::ClockTime::from_seconds(3)).0.unwrap();
        let encoded = Arc::new(AtomicUsize::new(0));
        let encoded_count = encoded.clone();
        sender
            .by_name("enc")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                encoded_count.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let control = FilePlaybackControl::default();
        control.attach(&sender);
        let flowing = || {
            wait_for_both_tracks(&counts, 4, &[&sender, &receiver], || {
                format!(
                    "encoded={}, playback={:?}",
                    encoded.load(Ordering::Relaxed),
                    control.state()
                )
            })
        };
        flowing();
        control.command(&MediaCommand::TogglePause).unwrap();
        sender.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        assert!(control.state().paused);
        control.command(&MediaCommand::SeekRelative(5.0)).unwrap();
        sender.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        control.command(&MediaCommand::TogglePause).unwrap();
        flowing();
        control.command(&MediaCommand::SeekRelative(-10.0)).unwrap();
        flowing();
        drop(guard);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn local_file_survives_pause_and_seek() {
        use crate::pipeline::{self, AudioSource, PipelineGuard, VideoSource};
        use std::time::Duration;
        pipeline::init().unwrap();
        let path = std::env::temp_dir().join(format!("bns-playback-{}.mkv", std::process::id()));
        crate::pipeline::write_test_media(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" videotestsrc num-buffers=360 ! video/x-raw,width=160,height=90,framerate=30/1 ! vp8enc deadline=1 ! mux. audiotestsrc num-buffers=563 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
            path.display()
        ));
        let video = VideoSource::Media {
            source: crate::media::MediaSource::File(path.clone()),
            kind: MediaKind::Video,
            title: "test".into(),
            subtitle: None,
        };
        let description = format!(
            "{} ! fakesink name=video sync=true signal-handoffs=true {} ! fakesink name=audio sync=true signal-handoffs=true",
            video.description(),
            AudioSource::MediaFile { track: Some(0) }.description()
        );
        let (pipeline, _) = pipeline::build_pipeline(&description, 0).unwrap();
        let guard = PipelineGuard::new(pipeline.clone());
        let counts = count_handoffs(&pipeline);
        pipeline.set_state(gst::State::Playing).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(3)).0.unwrap();
        let control = FilePlaybackControl::default();
        control.attach(&pipeline);
        // A loaded machine prerolls late: the file can be sought only then.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !control.state().can_seek || control.state().paused {
            assert!(
                std::time::Instant::now() < deadline,
                "{:?}",
                control.state()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        control.command(&MediaCommand::TogglePause).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        assert!(control.state().paused);
        let before = control.state().seconds;
        control.command(&MediaCommand::SetPaused(true)).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        assert!(control.state().paused, "explicit pause is idempotent");
        std::thread::sleep(Duration::from_millis(200));
        assert!((control.state().seconds - before).abs() < 0.1);
        control.command(&MediaCommand::SeekRelative(4.0)).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        assert!(control.state().paused, "seek must preserve pause");
        control.command(&MediaCommand::SeekTo(4.0)).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        assert!(control.state().paused, "absolute seek must preserve pause");
        control.command(&MediaCommand::TogglePause).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(2)).0.unwrap();
        wait_for_both_tracks(&counts, 1, &[&pipeline], || {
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
}
