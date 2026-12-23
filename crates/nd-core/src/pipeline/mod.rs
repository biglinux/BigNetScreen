//! GStreamer pipeline construction for every transmission path.
//!
//! The protocol crates ask this module for a `gst-launch` description and
//! build it with [`build_pipeline`]; capture, scaling, encoding and queueing
//! are decided here once instead of in each protocol. Latency is mostly a
//! property of the description: short queues, an encoder told to add no delay
//! (no lookahead, no B-frames, CBR) whichever element it is, and a pipeline
//! latency that is applied rather than only declared.
//!
//! - `source`: where frames and sound come from (PipeWire, a file, a pattern).
//! - `scale`: sizing the picture and reading back what was negotiated.
//! - `encoder`, `encoder_selection`: the H.264 element, its properties in each
//!   encoder's own units, and which one a machine can run.
//! - `stream_config`: one session's parameters and the stages derived from them.
//! - `wfd`, `mirror`, `ts_http`: the complete descriptions for Miracast RTP,
//!   Cast mirroring access units, and MPEG-TS over HTTP for Cast and DLNA.
//! - `diagnostics`: probes that count and time buffers in a running pipeline.

mod decode_buffer;
mod diagnostics;
mod encoder;
mod encoder_selection;
mod mirror;
mod scale;
mod source;
mod stream_config;
mod ts_http;
mod wfd;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use gst::prelude::*;
use gstreamer as gst;

use crate::{NdError, Result};

pub use diagnostics::{capture_memory, count_buffers, log_min_latency};
use diagnostics::{instrument_framerate, instrument_latency};
pub use encoder::{
    ENCODER_NAME, H264Encoder, H264Profile, OPENH264_PIPELINE_LATENCY_MS, PIPELINE_LATENCY_AUTO,
    force_key_unit, set_encoder_bitrate, software_encode_threads,
};
pub use encoder_selection::{
    Acceleration, GpuDriver, MonitoredPipeline, best_encoder, build_monitored, encoder_candidates,
    probe_encoders, working_encoder,
};
pub use mirror::{MIRROR_AUDIO_SINK, MIRROR_VIDEO_SINK, mirror_pipeline_description};
pub use scale::{
    SCALE_CAPS, VideoTarget, delivered_capture_size, gpu_path_requested, measured_video_size,
    negotiated_video_size, pin_video_size,
};
pub use source::{
    AudioSource, CAPTURE_SOURCE_NAME, FILE_AUDIO_QUEUE_NAME, FILE_DECODER_NAME, FILE_MIXER_NAME,
    FILE_SUBTITLE_PARSER_NAME, FILE_SUBTITLES_NAME, FILE_VOLUME_NAME, Monitor, SQUARE_PIXELS,
    VideoSource,
};
pub use stream_config::{
    AUDIO_QUEUE_BUFFERS, AUDIO_QUEUE_MS, MIRROR_AUDIO_QUEUE_BUFFERS, MIRROR_AUDIO_QUEUE_MS,
    PACED_VBV_FRAMES, StreamConfig, VIDEO_QUEUE_BUFFERS, VIDEO_QUEUE_MS,
};
pub use ts_http::{
    CHROMECAST_MAX_RESOLUTION, DLNA_MAX_RESOLUTION, TS_HTTP_SINK_NAME, dlna_backlog_bytes,
    ts_http_pipeline_description,
};
pub use wfd::{
    LOCAL_RTP_PORT, SHARED_RADIO_MAX_BITRATE_KBPS, WFD_AUDIO_PID, WFD_GOP_SECONDS, WFD_MIN_QP,
    WFD_VIDEO_PID, WfdTransport, pace_rtp, wfd_pipeline_description,
};

/// The memoised result of `gst::init()`.
static GST_INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();

/// Initialises GStreamer exactly once per process.
///
/// # Errors
///
/// [`NdError::Gst`] when GStreamer cannot start, the same one on every call.
pub fn init() -> Result<()> {
    GST_INIT
        .get_or_init(|| {
            // GLib deadlocks when one thread first registers this type to load
            // the HTTP plugin and another to create a `multisocketsink`.
            let _ = gio::Socket::static_type();
            gst::init().map_err(|e| e.to_string())
        })
        .clone()
        .map_err(NdError::Gst)
}

/// An event coming off a running pipeline's bus.
#[derive(Clone, Debug)]
pub enum PipelineEvent {
    /// Fatal error: the pipeline stopped producing media.
    Error { message: String, debug: String },
    /// End of stream.
    Eos,
}

/// Takes `pipeline` to `Playing` on a blocking thread: `pipewiresrc` can hold
/// the state change while it connects to its stream.
///
/// # Errors
///
/// [`NdError::Gst`] when an element refuses to start.
pub async fn play(pipeline: &gst::Pipeline) -> Result<()> {
    let starting = pipeline.clone();
    tokio::task::spawn_blocking(move || starting.set_state(gst::State::Playing))
        .await
        .map_err(|err| NdError::Gst(err.to_string()))?
        .map_err(|err| NdError::Gst(err.to_string()))?;
    Ok(())
}

/// How long the picture of a share waits for its sound to begin.
const SOUND_LIMIT_SECONDS: u32 = 10;

/// How long [`stop`] waits for the elements to let go.
const STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Takes `pipeline` to `Null`. `pipewiresrc` holds that for half a minute
/// when its node was gone at the start: past `STOP_LIMIT` the rest happens
/// on a thread of its own. The locked state, which has no other meaning
/// without a parent, tells a pause arriving meanwhile that it comes too late.
pub fn stop(pipeline: &gst::Pipeline) {
    pipeline.set_locked_state(true);
    let owned = pipeline.clone();
    let (stopped, done) = std::sync::mpsc::channel();
    let stopping = std::thread::Builder::new()
        .name("pipeline-stop".into())
        .spawn(move || {
            if let Err(err) = owned.set_state(gst::State::Null) {
                tracing::debug!(%err, "failed to take the pipeline to NULL");
            }
            let _ = stopped.send(());
        });
    if stopping.is_err() {
        let _ = pipeline.set_state(gst::State::Null);
    } else if done.recv_timeout(STOP_LIMIT).is_err() {
        tracing::info!("the pipeline is still stopping");
    }
}

/// The next error on `bus`, as one of reading `path`, and the element it
/// came from.
pub(crate) fn file_error(
    bus: &gst::Bus,
    path: &std::path::Path,
) -> Option<(NdError, Option<gst::Object>)> {
    let message = bus.pop_filtered(&[gst::MessageType::Error])?;
    let gst::MessageView::Error(error) = message.view() else {
        return None;
    };
    let text = format!("{}: {}", path.display(), error.error());
    Some((NdError::Gst(text), message.src().cloned()))
}

/// Takes the branch from `queue` to the file mixer out of `pipeline` and
/// releases its mixer input. An input nothing feeds would never end, and a
/// seek through the mixer would wait on it for a flush that never comes.
fn drop_unfed_sound(pipeline: &gst::Pipeline, queue: &gst::Element) {
    let mut branch = Vec::new();
    let mut element = queue.clone();
    let mixer_input = loop {
        let Some(peer) = element.static_pad("src").and_then(|pad| pad.peer()) else {
            return;
        };
        let Some(next) = peer.parent_element() else {
            return;
        };
        branch.push(element);
        if next.name() == FILE_MIXER_NAME {
            break (next, peer);
        }
        element = next;
    };
    let (mixer, input) = mixer_input;
    if let Some(last) = branch.last().and_then(|e| e.static_pad("src"))
        && let Err(err) = last.unlink(&input)
    {
        tracing::warn!(%err, "the unfed sound branch stays linked to the mixer");
        return;
    }
    mixer.release_request_pad(&input);
    for element in branch {
        // Or the pipeline's own change of state could set it running again.
        element.set_locked_state(true);
        if let Err(err) = element.set_state(gst::State::Null) {
            tracing::warn!(%err, element = %element.name(), "an unfed sound element did not stop");
        }
        if let Err(err) = pipeline.remove(&element) {
            tracing::warn!(%err, element = %element.name(), "an unfed sound element stays in the pipeline");
        }
    }
}

/// The channel through which bus events reach the caller.
pub type PipelineEvents = futures::channel::mpsc::Receiver<PipelineEvent>;

/// Ends the synthetic tracks of a file once every decoded track has ended.
///
/// A file's silence (`file-silence`) and drawn picture (`file-picture`) are
/// live sources that never end by themselves; without this a song or a film
/// with no audio track would never reach end of stream. A decoded file with no
/// audio leaves `file-audio-queue` unlinked, and its branch leaves the mixer
/// ([`drop_unfed_sound`]). A photo is held on screen by `imagefreeze` and
/// never ends.
fn finish_file_sources(pipeline: &gst::Pipeline) {
    let Some(decoder) = pipeline.by_name(FILE_DECODER_NAME) else {
        return;
    };
    if let Some(queue) = pipeline.by_name(FILE_AUDIO_QUEUE_NAME) {
        let weak = queue.downgrade();
        decoder.connect_no_more_pads(move |decoder| {
            if let Some(queue) = weak.upgrade()
                && queue.static_pad("sink").is_some_and(|pad| !pad.is_linked())
                && let Some(pipeline) = decoder.parent().and_downcast::<gst::Pipeline>()
            {
                // Before the decoder is ready, so that a seek finds it gone.
                drop_unfed_sound(&pipeline, &queue);
            }
        });
    }
    if pipeline.by_name("file-photo").is_some() {
        return;
    }
    let remaining = Arc::new(AtomicUsize::new(0));
    let weak = pipeline.downgrade();
    decoder.connect_pad_added(move |_, pad| {
        remaining.fetch_add(1, Ordering::SeqCst);
        let remaining = remaining.clone();
        let weak = weak.clone();
        let ended = AtomicBool::new(false);
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if info
                .event()
                .is_some_and(|event| event.type_() == gst::EventType::Eos)
                && !ended.swap(true, Ordering::SeqCst)
                && remaining.fetch_sub(1, Ordering::SeqCst) == 1
                && let Some(pipeline) = weak.upgrade()
            {
                pipeline.call_async(|pipeline| {
                    for name in ["file-silence", "file-picture"] {
                        if let Some(source) = pipeline.by_name(name) {
                            source.send_event(gst::event::Eos::new());
                        }
                    }
                });
            }
            gst::PadProbeReturn::Ok
        });
    });
}

/// Holds the tracks at the transport-stream muxer (`mux`) until every track
/// has caps there, so its first program table lists them all.
///
/// Every multiplexed path needs it (DLNA, the Cast fallback, Miracast): a
/// file's tracks are decoded at their own pace, and a 60 Hz screen's picture
/// reaches the muxer before its sound. A picture whose sound does not come
/// within `sound_limit` seconds of playing ends the pipeline with an error.
fn start_mux_with_every_track(pipeline: &gst::Pipeline, sound_limit: u32) {
    let Some(mux) = pipeline.by_name("mux") else {
        return;
    };
    let held = Arc::new(Mutex::new(Vec::new()));
    let waiting = Arc::new(AtomicBool::new(false));
    for pad in mux.sink_pads() {
        let release = held.clone();
        let waiting = waiting.clone();
        let mux = mux.downgrade();
        let id = pad.add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |pad, _| {
                let Some(mux) = mux.upgrade() else {
                    return gst::PadProbeReturn::Ok;
                };
                if !has_every_track(&mux) {
                    if is_picture(pad) && !waiting.swap(true, Ordering::Relaxed) {
                        report_missing_sound(&mux, sound_limit);
                    }
                    return gst::PadProbeReturn::Ok;
                }
                let held: Vec<(gst::glib::WeakRef<gst::Pad>, gst::PadProbeId)> =
                    std::mem::take(&mut *release.lock().unwrap_or_else(PoisonError::into_inner));
                for (other, id) in held {
                    if let Some(other) = other.upgrade()
                        && &other != pad
                    {
                        other.remove_probe(id);
                    }
                }
                gst::PadProbeReturn::Remove
            },
        );
        if let Some(id) = id {
            held.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((pad.downgrade(), id));
        }
    }
}

fn has_every_track(mux: &gst::Element) -> bool {
    mux.sink_pads().iter().all(|pad| pad.has_current_caps())
}

fn is_picture(pad: &gst::Pad) -> bool {
    pad.current_caps()
        .and_then(|caps| Some(caps.structure(0)?.name().starts_with("video/")))
        .unwrap_or(false)
}

/// Posts an error on `mux` once it has played `seconds` without its sound
/// track. Paused time does not count: a live sound source gives nothing then.
fn report_missing_sound(mux: &gst::Element, seconds: u32) {
    let clock = gst::SystemClock::obtain();
    let next = clock.new_single_shot_id(clock.time() + gst::ClockTime::SECOND);
    let mux = mux.downgrade();
    let scheduled = next.wait_async(move |_, _, _| {
        let Some(mux) = mux.upgrade().filter(|mux| !has_every_track(mux)) else {
            return;
        };
        let left = seconds - u32::from(mux.current_state() == gst::State::Playing);
        if left > 0 {
            report_missing_sound(&mux, left);
        } else {
            gst::element_error!(
                mux,
                gst::StreamError::Failed,
                ("the sound source of this share gives no sound")
            );
        }
    });
    if let Err(err) = scheduled {
        tracing::warn!(%err, "a missing sound source would go unnoticed");
    }
}

/// Builds a pipeline from a `gst-launch` description, applies the latency,
/// installs the diagnostics and leaves it in READY.
///
/// `latency_ms` of [`PIPELINE_LATENCY_AUTO`] lets GStreamer use the minimum
/// the pipeline reports. Errors and end of stream arrive on the returned
/// channel.
///
/// # Errors
///
/// Those of [`build_configured_pipeline`].
pub fn build_pipeline(
    description: &str,
    latency_ms: u64,
) -> Result<(gst::Pipeline, PipelineEvents)> {
    build_configured_pipeline(description, latency_ms, |_| Ok(()))
}

/// [`build_pipeline`], with `configure` run on the parsed pipeline before
/// READY, when elements may open devices or sockets.
///
/// # Errors
///
/// [`NdError::Gst`] when the description does not parse or the pipeline does
/// not reach READY, and whatever `configure` returns.
pub fn build_configured_pipeline(
    description: &str,
    latency_ms: u64,
    configure: impl FnOnce(&gst::Pipeline) -> Result<()>,
) -> Result<(gst::Pipeline, PipelineEvents)> {
    init()?;
    tracing::debug!(latency_ms, "building the pipeline");

    let remote_media = description.contains("uridecodebin ");
    let element = gst::parse::launch(description).map_err(|e| {
        NdError::Gst(if remote_media {
            format!(
                "could not build online media pipeline ({:?})",
                e.kind::<gst::ParseError>()
            )
        } else {
            e.to_string()
        })
    })?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| NdError::Gst("the description did not produce a Pipeline".into()))?;
    configure(&pipeline)?;
    decode_buffer::declare_decode_buffer(&pipeline);

    // Below the minimum the pipeline reports, sinks drop every buffer as late
    // and the receiver shows black; above it is only delay. A fixed value is
    // for headroom over an encoder with latency spikes.
    if latency_ms > 0 {
        pipeline.set_latency(gst::ClockTime::from_mseconds(latency_ms));
    }
    instrument_framerate(&pipeline);
    if std::env::var("BIGNETSCREEN_LATENCY").is_ok() {
        instrument_latency(&pipeline);
    }
    source::hold_to_virtual_card(&pipeline);
    finish_file_sources(&pipeline);
    start_mux_with_every_track(&pipeline, SOUND_LIMIT_SECONDS);

    // Bounded: a pipeline nobody drains must not grow without limit, and
    // `try_send` drops what does not fit rather than block a streaming thread.
    let (tx, rx) = futures::channel::mpsc::channel(32);
    let tx = Mutex::new(tx);
    let weak_pipeline = pipeline.downgrade();
    let recalculating = Arc::new(AtomicBool::new(false));
    if let Some(bus) = pipeline.bus() {
        bus.set_sync_handler(move |_, message| {
            forward_bus_message(message, remote_media, &tx, &weak_pipeline, &recalculating);
            // There is no main loop guaranteed on the protocol threads to pop
            // the bus, so nothing is left queued on it.
            gst::BusSyncReply::Drop
        });
    }

    // `multisocketsink` accepts a receiver's socket only once out of NULL, and
    // the HTTP server hands it one before the pipeline plays.
    if let Err(err) = pipeline.set_state(gst::State::Ready) {
        let _ = pipeline.set_state(gst::State::Null);
        return Err(NdError::Gst(format!(
            "could not prepare the pipeline: {err}"
        )));
    }

    Ok((pipeline, rx))
}

/// What kind of error it is, without its text: one from an HTTP source can
/// repeat credentials or redirected URLs.
fn error_category(error: &gst::glib::Error) -> String {
    format!(
        "resource={:?}; stream={:?}",
        error.kind::<gst::ResourceError>(),
        error.kind::<gst::StreamError>()
    )
}

/// Turns one bus message into a [`PipelineEvent`], from a streaming thread.
fn forward_bus_message(
    message: &gst::Message,
    remote_media: bool,
    events: &Mutex<futures::channel::mpsc::Sender<PipelineEvent>>,
    pipeline: &gst::glib::WeakRef<gst::Pipeline>,
    recalculating: &Arc<AtomicBool>,
) {
    let send = |event| {
        let sent = events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_send(event);
        if let Err(err) = sent {
            tracing::debug!(event = ?err.into_inner(), "pipeline event dropped");
        }
    };
    match message.view() {
        gst::MessageView::Error(err) => {
            let (message, details) = if remote_media {
                (
                    "Could not read or decode the online media. Check the link and connection."
                        .to_string(),
                    error_category(&err.error()),
                )
            } else {
                (
                    err.error().to_string(),
                    err.debug().map(|d| d.to_string()).unwrap_or_default(),
                )
            };
            tracing::error!(error = %message, %details, "pipeline error");
            send(PipelineEvent::Error {
                message,
                debug: details,
            });
        }
        // Logged here, not sent: a burst would crowd errors and end of stream
        // out of the bounded channel.
        gst::MessageView::Warning(warning) => {
            let message = if remote_media {
                format!("online media: {}", error_category(&warning.error()))
            } else {
                warning.error().to_string()
            };
            tracing::warn!(error = %message, "pipeline warning");
        }
        gst::MessageView::Eos(_) => send(PipelineEvent::Eos),
        gst::MessageView::Latency(_) => {
            if let Some(pipeline) = pipeline.upgrade() {
                recalculate_latency(pipeline, recalculating);
            }
        }
        _ => {}
    }
}

/// Spreads a changed latency over the pipeline, which a bin does not do by
/// itself. Hardware encoders often learn their delay from the first caps,
/// after PLAYING, and the synchronised sinks would drop every frame as late.
/// It runs off the streaming thread, one thread for a burst of messages.
fn recalculate_latency(pipeline: gst::Pipeline, recalculating: &Arc<AtomicBool>) {
    if recalculating.swap(true, Ordering::AcqRel) {
        return;
    }
    let recalculating = recalculating.clone();
    std::thread::spawn(move || {
        recalculating.store(false, Ordering::Release);
        match pipeline.recalculate_latency() {
            Ok(()) => tracing::debug!("pipeline latency recalculated"),
            Err(err) => tracing::debug!(%err, "latency could not be recalculated"),
        }
    });
}

/// Takes the pipeline to `Null` when it goes out of scope.
///
/// A pipeline dropped while `Playing` logs a GStreamer critical warning and
/// leaves its elements running. Tied to a scope, the teardown also runs on an early `?`
/// return and when a cancelled future is dropped mid-await.
#[derive(Debug)]
pub struct PipelineGuard {
    pipeline: gst::Pipeline,
    armed: bool,
}

impl PipelineGuard {
    pub fn new(pipeline: gst::Pipeline) -> Self {
        Self {
            pipeline,
            armed: true,
        }
    }

    /// Transfer teardown to an owner that already retains the pipeline.
    pub fn disarm(mut self) {
        self.armed = false;
    }

    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }
}

impl Drop for PipelineGuard {
    fn drop(&mut self) {
        if self.armed {
            stop(&self.pipeline);
        }
    }
}

/// Runs a description that writes a test file, until it ends.
#[cfg(test)]
pub(crate) fn write_test_media(description: &str) {
    init().unwrap();
    let pipeline = gst::parse::launch(description)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let guard = PipelineGuard::new(pipeline);
    guard.pipeline().set_state(gst::State::Playing).unwrap();
    let message = guard
        .pipeline()
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the fixture pipeline must finish");
    assert_eq!(message.type_(), gst::MessageType::Eos, "{message:?}");
}

#[cfg(test)]
mod tests {
    use super::source::quoted;
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn stuck_pipeline_stops_in_bounded_time() {
        init().unwrap();
        let (pipeline, _events) = build_pipeline("fakesrc ! fakesink", 0).unwrap();
        let guard = PipelineGuard::new(pipeline.clone());
        let bus = pipeline.bus().unwrap();
        bus.unset_sync_handler();
        bus.set_sync_handler(|_, _| {
            std::thread::sleep(STOP_LIMIT * 2);
            gst::BusSyncReply::Drop
        });
        let start = std::time::Instant::now();
        drop(guard);
        assert!(start.elapsed() < STOP_LIMIT * 3 / 2);
    }

    #[test]
    fn silent_sound_source_is_reported() {
        init().unwrap();
        let guard = PipelineGuard::new(
            gst::parse::launch(
                "mpegtsmux name=mux ! fakesink \
                 videotestsrc is-live=true ! video/x-raw,width=320,height=240 \
                 ! x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! mux. \
                 audiotestsrc is-live=true ! valve drop=true ! avenc_aac ! aacparse ! mux.",
            )
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap(),
        );
        let pipeline = guard.pipeline();
        start_mux_with_every_track(pipeline, 1);
        let bus = pipeline.bus().unwrap();
        let next_error = |seconds| {
            bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(seconds),
                &[gst::MessageType::Error],
            )
        };
        pipeline.set_state(gst::State::Paused).unwrap();
        assert!(next_error(2).is_none(), "nothing plays while paused");
        pipeline.set_state(gst::State::Playing).unwrap();
        let error = next_error(5).expect("the picture would wait for ever");
        assert_eq!(
            error.src(),
            pipeline.by_name("mux").as_ref().map(|m| m.upcast_ref())
        );
    }

    /// Freed while its queue still runs, a branch takes the process with it.
    #[test]
    fn unfed_sound_stays_stopped() {
        init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "audiotestsrc is-live=true ! audiomixer name={FILE_MIXER_NAME} ! fakesink \
             queue name={FILE_AUDIO_QUEUE_NAME} ! audioconvert ! {FILE_MIXER_NAME}."
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let queue = pipeline.by_name(FILE_AUDIO_QUEUE_NAME).unwrap();
        let stopping = queue.clone();
        let (stops, stopped) = std::sync::mpsc::channel();
        pipeline.bus().unwrap().set_sync_handler(move |_, message| {
            // The queue holds its state lock here: the pipeline's own change
            // reaches it meanwhile.
            if let gst::MessageView::StateChanged(change) = message.view()
                && message.src() == Some(stopping.upcast_ref())
                && change.current() < change.old()
            {
                let _ = stops.send(());
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            gst::BusSyncReply::Drop
        });
        pipeline.set_state(gst::State::Paused).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| drop_unfed_sound(&pipeline, &queue));
            stopped.recv().unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
        });
        let (_, state, _) = queue.state(gst::ClockTime::from_seconds(5));
        // Before the check: a queue freed running ends the test run.
        let _ = queue.set_state(gst::State::Null);
        stop(&pipeline);
        assert_eq!(state, gst::State::Null);
        assert!(queue.parent().is_none());
    }

    /// Guards: concurrency: a mixer with an input nothing feeds refuses a seek.
    #[test]
    fn unfed_sound_leaves_before_preroll() {
        init().unwrap();
        let path = std::env::temp_dir().join(format!("nd-unfed-{}.mkv", std::process::id()));
        crate::pipeline::write_test_media(&format!(
            "videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48 ! matroskamux \
             ! filesink location={}",
            quoted(&path)
        ));
        let pipeline = gst::parse::launch(&format!(
            "filesrc location={} ! decodebin name={FILE_DECODER_NAME} \
             {FILE_DECODER_NAME}. ! queue ! fakesink \
             audiotestsrc is-live=true ! audiomixer name={FILE_MIXER_NAME} ! fakesink \
             queue name={FILE_AUDIO_QUEUE_NAME} ! audioconvert ! {FILE_MIXER_NAME}.",
            quoted(&path)
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _guard = PipelineGuard::new(pipeline.clone());
        finish_file_sources(&pipeline);
        let queue = pipeline.by_name(FILE_AUDIO_QUEUE_NAME).unwrap();
        let (ready, known) = std::sync::mpsc::channel();
        pipeline
            .by_name(FILE_DECODER_NAME)
            .unwrap()
            .connect_no_more_pads(move |_| ready.send(queue.parent().is_none()).unwrap());
        pipeline.set_state(gst::State::Paused).unwrap();
        let gone = known.recv_timeout(std::time::Duration::from_secs(20));
        std::fs::remove_file(path).unwrap();
        assert_eq!(gone, Ok(true));
    }

    #[tokio::test]
    async fn finite_music_ends_synthetic_tracks() {
        use futures::StreamExt;
        init().unwrap();
        let path = std::env::temp_dir().join(format!("nd-eos-{}.wav", std::process::id()));
        crate::pipeline::write_test_media(&format!(
            "audiotestsrc num-buffers=10 ! wavenc ! filesink location={}",
            quoted(&path)
        ));
        let source = VideoSource::Media {
            source: crate::media::MediaSource::File(path.clone()),
            kind: crate::media::MediaKind::Music,
            title: "Regression".into(),
            subtitle: None,
        };
        // Exercise the finite decoder, silence mixer and synthetic picture without network or encoders.
        let description = format!(
            "{} ! video/x-raw,width=320,height=240 ! fakesink sync=true {} ! audioconvert ! fakesink sync=true",
            source.description(),
            AudioSource::MediaFile { track: Some(0) }.description()
        );
        let (pipeline, mut events) = build_pipeline(&description, 0).unwrap();
        let guard = PipelineGuard::new(pipeline.clone());
        let control = crate::media::FilePlaybackControl::default();
        control.attach(&pipeline);
        pipeline.set_state(gst::State::Playing).unwrap();
        assert!(!control.played_to_end());
        let event = tokio::time::timeout(std::time::Duration::from_secs(4), events.next())
            .await
            .expect("finite media must finish")
            .unwrap();
        assert!(matches!(event, PipelineEvent::Eos), "{event:?}");
        drop((guard, pipeline));
        assert!(control.played_to_end(), "known once the pipeline is gone");
        std::fs::remove_file(path).unwrap();
    }

    /// Half a second of film at 30 pictures a second.
    fn short_film(with_audio: bool) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "nd-video-eos-{}-{with_audio}.mkv",
            std::process::id()
        ));
        let audio = if with_audio {
            "audiotestsrc num-buffers=22 ! audio/x-raw,rate=48000 ! vorbisenc ! mux."
        } else {
            ""
        };
        write_test_media(&format!(
            "videotestsrc num-buffers=15 ! video/x-raw,width=320,height=240,framerate=30/1 ! vp8enc deadline=1 ! matroskamux name=mux ! filesink location={} {audio}",
            quoted(&path)
        ));
        path
    }

    #[tokio::test]
    async fn finite_video_keeps_frames_and_ends() {
        use futures::StreamExt;
        init().unwrap();
        for with_audio in [false, true] {
            let path = short_film(with_audio);
            let video = VideoSource::Media {
                source: crate::media::MediaSource::File(path.clone()),
                kind: crate::media::MediaKind::Video,
                title: "Test".into(),
                subtitle: None,
            };
            let description = format!(
                "{} ! fakesink name=video-check sync=true {} ! audioconvert ! fakesink sync=true",
                video.description(),
                AudioSource::MediaFile { track: Some(0) }.description()
            );
            let (pipeline, mut events) = build_pipeline(&description, 0).unwrap();
            let guard = PipelineGuard::new(pipeline.clone());
            let frames = Arc::new(AtomicUsize::new(0));
            let count = frames.clone();
            pipeline
                .by_name("video-check")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    count.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            let start = std::time::Instant::now();
            pipeline.set_state(gst::State::Playing).unwrap();
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.next())
                .await
                .expect("video must finish")
                .unwrap();
            assert!(
                matches!(event, PipelineEvent::Eos),
                "audio={with_audio}: {event:?}"
            );
            assert_eq!(frames.load(Ordering::Relaxed), 15);
            assert!(start.elapsed() >= std::time::Duration::from_millis(400));
            drop(guard);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn online_failure_hides_the_address() {
        use futures::StreamExt;
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                let _ = client.read(&mut [0; 1024]);
                let _ = client.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let source = VideoSource::Media {
            source: crate::media::MediaSource::Url(format!("http://{address}/secret-film")),
            kind: crate::media::MediaKind::Video,
            title: "film".into(),
            subtitle: None,
        };
        let description = format!("{} ! fakesink", source.description());
        let (pipeline, mut events) = build_pipeline(&description, 0).unwrap();
        let guard = PipelineGuard::new(pipeline);
        let _ = guard.pipeline().set_state(gst::State::Playing);
        let event = futures::executor::block_on(events.next());
        assert!(
            matches!(event, Some(PipelineEvent::Error { .. })),
            "{event:?}"
        );
        let told = format!("{event:?}");
        assert!(!told.contains("secret"), "{told}");
    }

    #[test]
    fn pipeline_guard_sets_null() {
        // A pipeline dropped while playing leaves its elements running.
        init().expect("gstreamer");
        let pipeline = gst::parse::launch("fakesrc num-buffers=1 ! fakesink")
            .expect("test pipeline")
            .downcast::<gst::Pipeline>()
            .expect("it is a Pipeline");
        pipeline.set_state(gst::State::Playing).expect("playing");

        let kept = pipeline.clone();
        {
            let _guard = PipelineGuard::new(pipeline);
        }

        assert_eq!(
            kept.current_state(),
            gst::State::Null,
            "the guard takes the pipeline to NULL when it leaves scope"
        );
    }

    #[test]
    fn profile_carries_cabac_setting() {
        // Constrained baseline forbids CABAC, so the two must never be set
        // apart: a "high" profile encoded without CABAC would throw away most
        // of what raising it was for, and nothing would report the mistake.
        for encoder in [
            H264Encoder::X264,
            H264Encoder::VaH264,
            H264Encoder::VaapiH264,
        ] {
            let base = StreamConfig {
                encoder,
                ..Default::default()
            };
            let high = StreamConfig {
                profile: H264Profile::High,
                ..base
            };
            for (cfg, setting) in [(base, "cabac=false"), (high, "cabac=true")] {
                let description = encoder.encoder_description(&cfg);
                assert!(description.contains(setting), "{encoder:?}: {description}");
            }
        }

        // Miracast pins the profile itself: the Wi-Fi Display specification
        // requires it, so it is not the caller's to raise.
        let high = StreamConfig {
            profile: H264Profile::High,
            ..Default::default()
        };
        let wfd = wfd_pipeline_description(
            &high,
            &VideoSource::Test,
            &WfdTransport::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19000),
        );
        assert!(wfd.contains("profile=constrained-baseline"), "{wfd}");
        assert!(wfd.contains("cabac=false"), "{wfd}");

        // Cast mirroring takes whatever the session decided.
        for (cfg, profile) in [
            (high, "profile=high"),
            (StreamConfig::default(), "profile=constrained-baseline"),
        ] {
            let mirrored = mirror_pipeline_description(
                &cfg,
                &VideoSource::Test,
                CHROMECAST_MAX_RESOLUTION,
                false,
            );
            assert!(mirrored.contains(profile), "{mirrored}");
        }
    }

    #[test]
    fn h264_paths_share_capture_stage() {
        // The three H.264 paths differ in what they do with the result (Cast
        // mirroring sends access units, Cast HTTP and Miracast mux) and not in
        // how the picture reaches the encoder, so they share that stage.
        let cfg = StreamConfig {
            width: 1920,
            height: 1080,
            encoder: H264Encoder::NvH264,
            ..Default::default()
        };
        let mirror = mirror_pipeline_description(&cfg, &VideoSource::Test, (2560, 1440), false);
        let http = ts_http_pipeline_description(
            &cfg,
            &VideoSource::Test,
            VideoTarget::UpTo((2560, 1440)),
            None,
        );
        let wfd = wfd_pipeline_description(
            &cfg,
            &VideoSource::Test,
            &WfdTransport::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19000),
        );
        for desc in [&mirror, &http, &wfd] {
            assert!(
                desc.contains("format={ BGRA, BGRx, RGBA, RGBx, NV12 }"),
                "{desc}"
            );
            assert!(desc.contains("cudaupload ! nvh264enc"), "{desc}");
            assert!(desc.contains("capsfilter name=scale-caps"), "{desc}");
        }
        // What differs: Wi-Fi Display agreed one mode with the sink in M3/M4.
        // Nothing was promised on either Cast path, so the capture's own size
        // stands there.
        assert!(wfd.contains("width=1920,height=1080"), "{wfd}");
        for desc in [&mirror, &http] {
            assert!(
                desc.contains("width=[2,2560,2],height=[2,1440,2]"),
                "{desc}"
            );
        }
    }

    /// Validates the descriptions against GStreamer's real parser: it catches
    /// syntax errors and non-existent properties at test time rather than in
    /// front of the user. Encoders/muxers missing from the machine are
    /// tolerated.
    #[test]
    fn descriptions_parse_in_gstreamer() {
        if init().is_err() {
            return;
        }
        for enc in probe_encoders() {
            let cfg = StreamConfig {
                encoder: enc,
                ..Default::default()
            };
            for desc in [
                ts_http_pipeline_description(
                    &cfg,
                    &VideoSource::Test,
                    VideoTarget::Exact((cfg.width, cfg.height)),
                    None,
                ),
                wfd_pipeline_description(
                    &cfg,
                    &VideoSource::Test,
                    &WfdTransport::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19000),
                ),
            ] {
                if let Err(err) = gst::parse::launch(&desc) {
                    let msg = err.to_string();
                    // "no element" = a plugin missing from the test machine,
                    // not our error. Anything else is a bug in the description.
                    assert!(
                        msg.contains("no element") || msg.contains("elemento"),
                        "{enc:?}: {msg}\n{desc}"
                    );
                }
            }
        }
    }
}
