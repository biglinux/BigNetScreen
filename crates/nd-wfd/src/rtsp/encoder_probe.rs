//! Bringing up the streaming pipeline with an encoder that works here.

use std::sync::Arc;
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;

use nd_core::pipeline::{self, AudioSource, StreamConfig, WfdTransport};
use nd_core::sink::{SinkStatus, StreamLink};
use nd_core::{NdError, Result};

use super::WfdCastConfig;
use super::negotiation::Format;

/// The window in which an encoder must prove it produces frames.
///
/// Short enough not to delay the picture noticeably, long enough for a
/// hardware encoder to initialise its driver.
const ENCODER_PROBE: Duration = Duration::from_millis(1200);
/// How long a file gets to show its first picture: one started far from a key
/// frame decodes everything from there on first.
const FIRST_PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// Brings the streaming pipeline up, choosing the encoder from evidence.
///
/// Tries the candidates in order, hardware before software, and accepts the
/// first one that actually produces frames within [`ENCODER_PROBE`]. A static
/// driver blocklist would age: a driver that hangs while encoding in one
/// release works in the next.
pub(super) async fn start_pipeline(
    cfg: &WfdCastConfig,
    Format { mode, sound }: Format,
    sink_rtp_port: u16,
    status: &SinkStatus,
) -> Result<pipeline::MonitoredPipeline> {
    let transport = WfdTransport {
        shared_radio: cfg.shared_radio,
        sound,
        ..WfdTransport::new(cfg.sink_ip, sink_rtp_port)
    };
    let driver = nd_core::pipeline::GpuDriver::detect();

    let candidates = pipeline::encoder_candidates(driver, pipeline::Acceleration::preferred());
    if candidates.is_empty() {
        return Err(NdError::Unsupported(
            "no H.264 encoder available: install gst-plugins-ugly (x264), \
             gst-plugins-bad (openh264) or gst-plugin-va (VA-API)"
                .into(),
        ));
    }
    status.set_link(StreamLink {
        width: mode.width,
        height: mode.height,
        fps: mode.fps,
        // No endpoint: in Miracast we are the RTSP server and the sink
        // listens on nothing we may rely on, so there is no address to
        // measure a round trip against. The sink's IP on our own port
        // would read as "the receiver is not answering" all through a
        // healthy session.
        endpoint: None,
        receivers: None,
        without_sound: !sound
            && !matches!(
                cfg.audio,
                AudioSource::Silence | AudioSource::MediaFile { track: None }
            ),
    });

    let mut failure = None;
    for encoder in candidates {
        // Encoding must match the mode already advertised in M4.
        let stream_cfg = StreamConfig {
            width: mode.width,
            height: mode.height,
            fps: mode.fps,
            encoder,
            audio: cfg.audio,
            ..Default::default()
        };
        let desc = pipeline::wfd_pipeline_description(&stream_cfg, &cfg.video, &transport);
        match probe_encoder(&desc, &stream_cfg, cfg.media.as_ref()).await {
            Ok(monitored) => return Ok(monitored),
            Err(err) => {
                tracing::warn!(?encoder, %err, "encoder unusable; trying the next one");
                failure = Some(err);
            }
        }
    }
    Err(failure.unwrap_or_else(|| NdError::Gst("no usable encoder".into())))
}

/// Notified once a picture reaches the encoder of `pipeline`.
fn first_picture(pipeline: &gst::Pipeline) -> Option<Arc<tokio::sync::Notify>> {
    let input = pipeline
        .by_name(pipeline::ENCODER_NAME)?
        .static_pad("sink")?;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let arrives = arrived.clone();
    input.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        arrives.notify_one();
        gst::PadProbeReturn::Remove
    });
    Some(arrived)
}

async fn wait_for_picture(
    arrived: &tokio::sync::Notify,
    events: &mut pipeline::PipelineEvents,
) -> Result<()> {
    tokio::select! {
        biased;
        () = arrived.notified() => Ok(()),
        event = futures::StreamExt::next(events) => {
            Err(NdError::Gst(match event {
                Some(pipeline::PipelineEvent::Error { message, .. }) => message,
                _ => "the file ended without a picture".into(),
            }))
        }
        () = tokio::time::sleep(FIRST_PICTURE_TIMEOUT) => {
            Err(NdError::Gst("the file showed no picture in time".into()))
        }
    }
}

/// Starts the pipeline described by `desc` and keeps it only if its encoder
/// produces frames within [`ENCODER_PROBE`], counted for a file from its first
/// picture.
async fn probe_encoder(
    desc: &str,
    stream_cfg: &StreamConfig,
    media: Option<&nd_core::capture::MediaPlayback>,
) -> Result<pipeline::MonitoredPipeline> {
    let encoder = stream_cfg.encoder;
    let mut monitored = pipeline::build_monitored(desc, stream_cfg.latency_ms(), encoder)?;
    let startup_guard = pipeline::PipelineGuard::new(monitored.pipeline.clone());
    pipeline::pace_rtp(&monitored.pipeline)?;
    if let Some(media) = media
        && let Some(control) = media.control.clone()
    {
        control.attach_held(&monitored.pipeline);
        if let Some(start) = media.start {
            tokio::task::spawn_blocking(move || control.prepare(start))
                .await
                .map_err(|err| NdError::Gst(err.to_string()))??;
        }
    }
    let first_picture = media.and_then(|_| first_picture(&monitored.pipeline));
    if let Err(err) = pipeline::play(&monitored.pipeline).await {
        return Err(NdError::Gst(format!(
            "the {encoder:?} encoder refused to start: {err}"
        )));
    }
    if let Some(first_picture) = first_picture {
        wait_for_picture(&first_picture, &mut monitored.events).await?;
    }
    tokio::time::sleep(ENCODER_PROBE).await;
    let frames = monitored.frames_encoded();
    if frames == 0 {
        return Err(NdError::Gst(format!(
            "the {encoder:?} encoder produced no frames"
        )));
    }
    tracing::info!(?encoder, frames, "encoder in use");
    pipeline::log_min_latency(&monitored.pipeline);
    if let Some(control) = media.and_then(|media| media.control.as_ref()) {
        control.release_hold().await?;
    }
    startup_guard.disarm();
    Ok(monitored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use nd_core::capture::MediaPlayback;
    use nd_core::media::{
        FilePlaybackControl, MediaCommand, MediaKind, MediaSource, PlaybackStart, TrackChoice,
    };
    use nd_core::pipeline::VideoSource;

    use crate::rtsp::negotiation::tests::MODE;

    /// A 30 s film with sound, written for a test.
    fn test_film(name: &str) -> std::path::PathBuf {
        pipeline::init().unwrap();
        let path = std::env::temp_dir().join(format!("nd-wfd-{name}-{}.webm", std::process::id()));
        let film = gst::parse::launch(&format!(
            "webmmux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=900 ! video/x-raw,width=160,height=90,framerate=30/1 \
             ! vp8enc deadline=1 ! mux. \
             audiotestsrc num-buffers=1407 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
            path.display()
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _writing = pipeline::PipelineGuard::new(film.clone());
        film.set_state(gst::State::Playing).unwrap();
        let end = film.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        assert_eq!(end.unwrap().type_(), gst::MessageType::Eos);
        path
    }

    fn film_from_the_middle(source: &MediaSource, control: &FilePlaybackControl) -> WfdCastConfig {
        let video = VideoSource::Media {
            source: source.clone(),
            kind: MediaKind::Video,
            title: "test".into(),
            subtitle: None,
        };
        let here = [127, 0, 0, 1].into();
        let mut cfg = WfdCastConfig::new(here, here, video)
            .with_audio(pipeline::AudioSource::MediaFile { track: Some(0) });
        cfg.media = Some(MediaPlayback {
            control: Some(control.clone()),
            start: Some(PlaybackStart {
                seconds: 15.0,
                paused: false,
                volume: 0.5,
                muted: false,
                height: 0,
            }),
            source: source.clone(),
            kind: MediaKind::Video,
            title: "test".into(),
            tracks: TrackChoice::default(),
        });
        cfg
    }

    /// A pause takes no picture from the encoder on trial.
    #[tokio::test(flavor = "multi_thread")]
    async fn early_pause_outlives_the_trial() {
        let path = test_film("paused");
        let rtp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let control = FilePlaybackControl::default();
        let cfg = film_from_the_middle(&MediaSource::File(path.clone()), &control);
        let format = Format {
            mode: MODE,
            sound: true,
        };
        let port = rtp.local_addr().unwrap().port();
        let status = SinkStatus::new();
        let person = async {
            loop {
                let _ = control.command(&MediaCommand::SetPaused(true));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let playing = tokio::select! {
            playing = start_pipeline(&cfg, format, port, &status) => playing.unwrap(),
            () = person => unreachable!(),
        };
        let _playing = pipeline::PipelineGuard::new(playing.pipeline);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let held = control.state();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let later = control.state();
        std::fs::remove_file(path).unwrap();
        assert!(held.paused && later.paused);
        assert_eq!(held.seconds, later.seconds, "the film went on");
    }

    /// A seek on a receiver that only shows frames starts the film again from
    /// there, with the volume the person had set.
    #[tokio::test]
    async fn film_starts_where_asked() {
        let path = test_film("start");
        let source = MediaSource::File(path.clone());
        let rtp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for sound in [true, false] {
            let control = FilePlaybackControl::default();
            let cfg = film_from_the_middle(&source, &control);
            let format = Format { mode: MODE, sound };
            let port = rtp.local_addr().unwrap().port();
            let status = SinkStatus::new();
            let playing = start_pipeline(&cfg, format, port, &status).await.unwrap();
            let _playing = pipeline::PipelineGuard::new(playing.pipeline);
            let state = control.state();
            assert!(state.seconds >= 15.0, "sound {sound}: {state:?}");
            assert_eq!(state.volume, sound.then_some(0.5));
            assert_eq!(status.link().unwrap().without_sound, !sound);
        }
        std::fs::remove_file(path).unwrap();
    }

    /// A film sought far from a key frame shows its first picture only after
    /// decoding up to there, which says nothing of the encoder.
    #[tokio::test]
    async fn encoder_timed_from_first_picture() {
        pipeline::init().unwrap();
        let film = MediaPlayback {
            control: None,
            start: None,
            source: MediaSource::File("film.mkv".into()),
            kind: MediaKind::Video,
            title: "test".into(),
            tracks: TrackChoice::default(),
        };
        let cfg = StreamConfig::default();
        let playing = |encoder: &str| {
            format!(
                "videotestsrc ! identity sleep-time=1500000 ! {encoder} name={} \
                 ! fakesink name=rtpsink",
                pipeline::ENCODER_NAME
            )
        };
        let working = probe_encoder(&playing("identity"), &cfg, Some(&film)).await;
        let _working = pipeline::PipelineGuard::new(working.unwrap().pipeline);
        let silent = playing("identity drop-probability=1");
        assert!(probe_encoder(&silent, &cfg, Some(&film)).await.is_err());

        let broken =
            playing("identity").replace("identity sleep-time", "identity error-after=1 sleep-time");
        let asked = Instant::now();
        assert!(probe_encoder(&broken, &cfg, Some(&film)).await.is_err());
        assert!(asked.elapsed() < FIRST_PICTURE_TIMEOUT / 2);
    }
}
