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
//! - `file_tracks`: ending the silence and the drawn picture a file is sent with.
//! - `mux_start`: holding the muxer until it knows every track.
//! - `running`: starting and stopping a pipeline that several threads hold.
//! - `diagnostics`: probes that count and time buffers in a running pipeline.

mod decode_buffer;
mod diagnostics;
mod encoder;
mod encoder_selection;
mod file_tracks;
mod mirror;
mod mux_start;
mod running;
mod scale;
mod source;
mod stream_config;
mod ts_http;
mod wfd;

use std::sync::atomic::{AtomicBool, Ordering};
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
pub use mux_start::MUX_NAME;
pub(crate) use running::change_state;
pub use running::{PipelineGuard, play, stop};
pub use scale::{
    SCALE_CAPS, VideoTarget, delivered_capture_size, gpu_path_requested, measured_video_size,
    negotiated_video_size, pin_video_size,
};
pub use source::{
    AudioSource, CAPTURE_SOURCE_NAME, FILE_AUDIO_QUEUE_NAME, FILE_DECODER_NAME, FILE_MIXER_NAME,
    FILE_SUBTITLE_PARSER_NAME, FILE_SUBTITLES_NAME, FILE_VOLUME_NAME, Monitor, SQUARE_PIXELS,
    VideoSource,
};
pub(crate) use source::{FILE_AUDIO_SYNC_NAME, FILE_PHOTO_NAME, FILE_VIDEO_SYNC_NAME};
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

/// The channel through which bus events reach the caller.
pub type PipelineEvents = futures::channel::mpsc::Receiver<PipelineEvent>;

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
    file_tracks::finish_file_sources(&pipeline);
    mux_start::start_mux_with_every_track(&pipeline, mux_start::SOUND_LIMIT_SECONDS);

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
    use std::sync::atomic::AtomicUsize;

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
