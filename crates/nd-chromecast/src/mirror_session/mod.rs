//! A Cast mirroring session: negotiate, encode and stream.
//!
//! Capture feeds a pipeline ending in an appsink with no container; each
//! H.264 or Opus frame is encrypted with AES-CTR-128, packetised into Cast RTP
//! and sent over UDP to the receiver.
//!
//! No muxer, no HTTP and no media player on the other end: the delay is the
//! negotiated `targetDelay` (the receiver's jitter buffer) rather than the
//! Default Media Receiver's seconds of pre-buffering ([`crate::session`]).
//!
//! Retransmission is not optional. The transport is UDP with no error
//! correction; the receiver declares what it lost and waits for the resend,
//! and without it one lost datagram freezes the picture while the receiver
//! keeps sending healthy-looking feedback.
//!
//! `streaming` starts the threads of the negotiated tracks and waits for their
//! end. `sender` puts one track on the wire and `repairs` resends what it lost,
//! `worker` drives both on the track's own thread, `feedback` routes what the
//! receiver sends back, and `pacing` bounds the bursts every send goes
//! through. `timestamps` and `flow_watch` are the track's RTP clock and its
//! diagnostics.

mod feedback;
mod flow_watch;
mod pacing;
#[cfg(test)]
mod receiver_tests;
mod repairs;
mod sender;
mod streaming;
mod timestamps;
mod worker;

pub(crate) use pacing::MAX_VIDEO_BITRATE_KBPS;

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;

use nd_core::media::FilePlaybackControl;
use nd_core::pipeline::{self, StreamConfig};
use nd_core::sink::{SinkState, SinkStatus};
use nd_core::{NdError, Result};

use crate::cast::{CastChannel, Held, LaunchedApp};
use crate::mirror::{self, MIRRORING_APP_ID, MirrorConfig, Negotiated};
use crate::session::{pipeline_end, prepare_file, show_link};
use streaming::{StreamWorkers, accepted_tracks, stream};

/// Does the receiver lack mirroring support, so that the HTTP path is worth
/// a try?
///
/// Only that case justifies falling back to the Default Media Receiver:
/// restarting over HTTP after the stream broke midway trades one failure for
/// another at many times the delay. The error type carries the distinction;
/// message text does not.
pub fn is_unsupported(err: &NdError) -> bool {
    matches!(err, NdError::Unsupported(_))
}

/// Runs a mirroring session until cancellation or end of stream.
///
/// # Errors
///
/// The receiver cannot be reached, refuses the session or stops answering, or
/// the pipeline fails. Ending through `cancel` is not an error.
#[expect(
    clippy::too_many_arguments,
    reason = "the session's own inputs, passed through once"
)]
pub async fn run(
    receiver_ip: IpAddr,
    // The control port the receiver announced over mDNS.
    receiver_port: u16,
    // The discovery identity its device key is remembered under.
    receiver: &str,
    video: pipeline::VideoSource,
    // A file played in place of the screen: its controls and where it starts.
    media: Option<&nd_core::capture::MediaPlayback>,
    size: (u32, u32),
    status: &SinkStatus,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    status.set(SinkState::Connecting);

    // Silence Wi-Fi Direct scanning for as long as this lasts: it uses the
    // same antenna and interrupts the link to the receiver (see
    // `nd_core::radio`).
    let _radio = nd_core::radio::quiet();

    if *cancel.borrow() {
        return Ok(());
    }
    // Read while the channel connects and the app launches, which take longer.
    let mut playback = tokio::spawn(mirror::Playback::of_receiver(receiver_ip));
    let control = SocketAddr::new(receiver_ip, receiver_port);
    let Some((channel, app)) =
        CastChannel::open_app(control, receiver, MIRRORING_APP_ID, &mut cancel).await?
    else {
        return Ok(());
    };
    if !*cancel.borrow() {
        status.set(SinkState::WaitSocket);
    }
    let playback = tokio::select! {
        biased;
        _ = cancel.wait_for(|stop| *stop) => None,
        playback = &mut playback => Some(playback.unwrap_or(mirror::Playback::Chromium)),
    };
    let result = match playback {
        None => Ok(()),
        Some(playback) => {
            mirror(
                &channel,
                &app,
                receiver_ip,
                receiver_port,
                playback,
                &video,
                media,
                size,
                status,
                &mut cancel,
            )
            .await
        }
    };
    channel.finish_app(&app, result.map(|()| Held::Ours)).await
}

/// Starts the capture, negotiates the mode with the receiver and streams it.
#[expect(
    clippy::too_many_arguments,
    reason = "the session's own inputs, passed through once"
)]
async fn mirror(
    channel: &CastChannel,
    app: &LaunchedApp,
    receiver_ip: IpAddr,
    receiver_port: u16,
    playback: mirror::Playback,
    video: &pipeline::VideoSource,
    media: Option<&nd_core::capture::MediaPlayback>,
    size: (u32, u32),
    status: &SinkStatus,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let audio = media.map_or_else(
        pipeline::AudioSource::detect,
        nd_core::capture::MediaPlayback::audio_source,
    );
    let mut cfg = mirror_config(video, audio, size).await?;
    if *cancel.borrow() {
        return Ok(());
    }

    let (events, mut workers) = start_capture(&cfg, video, size).await?;
    let result = mirror_capture(
        channel,
        app,
        SocketAddr::new(receiver_ip, receiver_port),
        playback,
        media,
        &mut cfg,
        events,
        &mut workers,
        status,
        cancel,
    )
    .await;
    end_workers(workers).await?;
    result
}

/// Drops `workers` off the async runtime: stopping the pipeline and joining
/// the threads block.
async fn end_workers(workers: StreamWorkers) -> Result<()> {
    tokio::task::spawn_blocking(move || drop(workers))
        .await
        .map_err(|e| NdError::Gst(format!("Cast worker shutdown failed: {e}")))
}

/// Negotiates the running capture with the receiver at `control` and streams
/// it, leaving its threads in `workers`.
#[expect(
    clippy::too_many_arguments,
    reason = "the session's own inputs, passed through once"
)]
async fn mirror_capture(
    channel: &CastChannel,
    app: &LaunchedApp,
    control: SocketAddr,
    playback: mirror::Playback,
    media: Option<&nd_core::capture::MediaPlayback>,
    cfg: &mut StreamConfig,
    mut events: pipeline::PipelineEvents,
    workers: &mut StreamWorkers,
    status: &SinkStatus,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let gst_pipeline = workers.pipeline.clone();
    if !open_capture(media, cfg, &gst_pipeline, &mut events, cancel).await? {
        return Ok(());
    }
    let controls = media.and_then(|media| media.control.as_ref());
    let has_sound = has_sound(cfg.audio, &gst_pipeline);
    let Some(session) = negotiate_mode(
        channel,
        app,
        control.ip(),
        playback,
        media.is_some() && has_sound,
        cfg,
        &gst_pipeline,
        cancel,
    )
    .await?
    else {
        return Ok(());
    };
    if let Some(controls) = controls {
        ignore_refused_tracks(controls, &session);
    }
    // What goes on the wall is what the receiver agreed to.
    let without_sound = has_sound && session.audio().is_none();
    show_link(status, cfg, control, without_sound);

    let (stop, mut stopped) = tokio::sync::watch::channel(*cancel.borrow());
    let streaming = stream(
        cfg,
        workers,
        events,
        &session,
        playback,
        controls,
        status,
        &mut stopped,
    );
    while_app_runs(channel, app, streaming, stop, cancel).await
}

/// Starts a file where the player left it and waits for the size of the
/// picture. False when cancelled or over before that.
async fn open_capture(
    media: Option<&nd_core::capture::MediaPlayback>,
    cfg: &mut StreamConfig,
    gst_pipeline: &gst::Pipeline,
    events: &mut pipeline::PipelineEvents,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<bool> {
    if !prepare_file(media, gst_pipeline, cancel).await? {
        return Ok(false);
    }
    if let Some(controls) = media.and_then(|media| media.control.as_ref()) {
        controls.keep_timeline();
    }
    // A capture that fails here has no size, and must not reach the OFFER.
    tokio::select! {
        () = adopt_capture_size(cfg, gst_pipeline) => Ok(true),
        ended = pipeline_end(events) => ended.map(|()| false),
        _ = cancel.changed() => Ok(false),
    }
}

/// Whether `audio` is more than silence. A file's is linked once its picture
/// has a size, since the decoder shows all its tracks at once.
fn has_sound(audio: pipeline::AudioSource, gst_pipeline: &gst::Pipeline) -> bool {
    match audio {
        pipeline::AudioSource::Silence => false,
        pipeline::AudioSource::MediaFile { .. } => gst_pipeline
            .by_name(pipeline::FILE_AUDIO_QUEUE_NAME)
            .and_then(|queue| queue.static_pad("sink"))
            .is_some_and(|sink| sink.is_linked()),
        _ => true,
    }
}

/// Counts the file as played once the tracks the receiver takes have.
fn ignore_refused_tracks(controls: &FilePlaybackControl, session: &Negotiated) {
    for (sink, accepted) in accepted_tracks(session) {
        if !accepted {
            controls.ignore_end_of(sink);
        }
    }
}

/// Follows `streaming` to its end, told through `stop` once the session is
/// cancelled or the receiver's app goes away.
async fn while_app_runs(
    channel: &CastChannel,
    app: &LaunchedApp,
    streaming: impl Future<Output = Result<()>>,
    stop: tokio::sync::watch::Sender<bool>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    tokio::pin!(streaming);
    loop {
        tokio::select! {
            result = &mut streaming => return result,
            _ = cancel.changed() => {
                let _ = stop.send(true);
                return streaming.await;
            }
            event = channel.next_event() => {
                let outcome = match event {
                    None => Err(NdError::Protocol("Cast control channel closed".into())),
                    Some(event) if event.closes(app) => Ok(()),
                    Some(_) => continue,
                };
                let _ = stop.send(true);
                let stopped = streaming.await;
                return outcome.and(stopped);
            }
        }
    }
}

/// The mode of `cfg` as the OFFER states it, at the bitrate it needs.
fn offered_mode(cfg: &mut StreamConfig, playback: mirror::Playback) -> MirrorConfig {
    // Offer the bitrate this mode needs: a bigger, faster picture sent at
    // 1080p30's bitrate arrives smeared. The receiver's own `maxBitRate`
    // still caps it in `constrain`.
    cfg.bitrate_kbps = 0;
    let wanted = cfg.scaled_bitrate_kbps();
    cfg.bitrate_kbps = mirror::cast_bitrate_kbps(cfg);
    if cfg.bitrate_kbps < wanted {
        tracing::info!(
            wanted_kbps = wanted,
            sending_kbps = cfg.bitrate_kbps,
            "this mode wants more bitrate than the sender can push; a lower \
             frame rate would spend the same bits on fewer, sharper frames"
        );
    }
    MirrorConfig {
        width: cfg.width,
        height: cfg.height,
        fps: cfg.fps,
        max_bitrate: cfg.bitrate_kbps * 1000,
        // No sound to send, no audio track for Chromium, which plays to the
        // audio clock and holds the picture to it. A receiver with its own
        // player gets a silent track, with which it shows the picture soonest.
        with_audio: playback == mirror::Playback::Scheduled
            || !matches!(cfg.audio, pipeline::AudioSource::Silence),
        ..Default::default()
    }
}

/// Offers the captured mode at the bitrate it needs and applies the
/// receiver's answer to `cfg`, rescaling the capture if it asked for less.
/// `None` when cancelled.
///
/// A receiver that has no room for the sound gets a screen's picture alone; a
/// file with sound is [`NdError::Unsupported`] here, since the HTTP path plays
/// it whole.
#[expect(
    clippy::too_many_arguments,
    reason = "the session's own inputs, passed through once"
)]
async fn negotiate_mode(
    channel: &CastChannel,
    app: &LaunchedApp,
    receiver_ip: IpAddr,
    playback: mirror::Playback,
    film_with_sound: bool,
    cfg: &mut StreamConfig,
    gst_pipeline: &gst::Pipeline,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<Negotiated>> {
    let mut mirror_cfg = offered_mode(cfg, playback);
    let mut seq_num = 1;
    let session = loop {
        let session = tokio::select! {
            result = mirror::negotiate(channel, app, receiver_ip, &mirror_cfg, seq_num) => result?,
            _ = cancel.changed() => return Ok(None),
        };
        if mirror_cfg.with_audio && !session.takes_audio() {
            if film_with_sound {
                return Err(NdError::Unsupported(
                    "the receiver cannot take the file's sound while mirroring".into(),
                ));
            }
            // Still mirrored, before the HTTP path's seconds of delay.
            tracing::warn!(
                "the receiver cannot take the offered sound; offering the picture alone"
            );
            mirror_cfg.with_audio = false;
            seq_num += 1;
            continue;
        }
        break session;
    };

    let offered = (cfg.width, cfg.height, cfg.fps);
    session.answer.constrain(cfg, mirror_cfg.target_delay_ms)?;
    apply_mode(gst_pipeline, cfg, offered)?;
    Ok(Some(session))
}

/// Brings the running capture to the agreed mode, from the `offered` size and
/// frame rate and the bitrate of the portal's guess.
fn apply_mode(
    gst_pipeline: &gst::Pipeline,
    cfg: &StreamConfig,
    offered: (u32, u32, u32),
) -> Result<()> {
    let narrowed = (cfg.width, cfg.height, cfg.fps) != offered;
    // Only a receiver that asked for something smaller makes the scaler work.
    if narrowed {
        pipeline::pin_video_size(gst_pipeline, cfg)?;
    }
    let retuned = pipeline::set_encoder_bitrate(gst_pipeline, cfg.encoder, cfg.bitrate_kbps);
    tracing::info!(
        width = cfg.width,
        height = cfg.height,
        fps = cfg.fps,
        bitrate_kbps = cfg.bitrate_kbps,
        retuned,
        narrowed,
        "Cast transmission mode after receiver constraints"
    );
    Ok(())
}

/// The mode to offer before the receiver has spoken, with an encoder proven
/// to start at it.
async fn mirror_config(
    video: &pipeline::VideoSource,
    audio: pipeline::AudioSource,
    size: (u32, u32),
) -> Result<StreamConfig> {
    let (width, height) = StreamConfig::fit_within(
        size,
        StreamConfig::preferred_or(pipeline::CHROMECAST_MAX_RESOLUTION),
    );
    let mut cfg = StreamConfig {
        width,
        height,
        // No frame rate to negotiate against: the preference is the whole
        // answer, capped at what H.264 mirroring receivers accept.
        fps: StreamConfig::fps_for(video, 60).await,
        // A whole-screen change, such as switching a browser tab, otherwise
        // becomes one enormous frame: hundreds of datagrams the pacer lets out
        // a burst at a time, and the update shows only when the last arrives.
        // The encoder cannot know a frame is a burst on a paced link.
        vbv_frames: pipeline::PACED_VBV_FRAMES,
        // The receiver asks for a key frame when it needs one, and NACK
        // repairs loss before that; a scheduled one only makes the picture
        // pulse.
        gop_seconds: 0,
        // Google documents H.264 High for Cast playback; mirroring
        // interoperability across receivers still needs validation.
        profile: pipeline::H264Profile::High,
        // A file's sound comes from its own decoder; the computer's would be
        // silent, or another application.
        audio,
        ..Default::default()
    };
    // Chosen before the receiver has spoken, because the pipeline has to exist
    // before there is a size to offer. A GPU that encodes the portal's guess
    // encodes the real size: they differ by the compositor's scale factor.
    cfg.encoder = pipeline::working_encoder(
        pipeline::GpuDriver::detect(),
        pipeline::Acceleration::preferred(),
        cfg,
    )
    .await
    .map_err(|err| match err {
        // `Unsupported` is the receiver's; the HTTP path needs an encoder too.
        NdError::Unsupported(missing) => NdError::Encoder(missing),
        other => other,
    })?;
    // The thread count is also the slice count for software encoding.
    tracing::info!(
        encoder = ?cfg.encoder,
        threads = (!cfg.encoder.is_hardware()).then(pipeline::software_encode_threads),
        "encoder in use"
    );
    Ok(cfg)
}

/// Builds and starts the capture.
async fn start_capture(
    cfg: &StreamConfig,
    video: &pipeline::VideoSource,
    size: (u32, u32),
) -> Result<(pipeline::PipelineEvents, StreamWorkers)> {
    let ceiling = StreamConfig::preferred_or(pipeline::CHROMECAST_MAX_RESOLUTION);
    // The GPU path cannot scale, so it is only eligible while the screen fits
    // inside the ceiling, which the portal's size is accurate enough to decide.
    let gpu = pipeline::gpu_path_requested()
        && cfg.encoder == pipeline::H264Encoder::NvH264
        && size.0 <= ceiling.0
        && size.1 <= ceiling.1;
    tracing::info!(gpu, "mirroring capture path");
    let desc = pipeline::mirror_pipeline_description(cfg, video, ceiling, gpu);
    let (gst_pipeline, events) = pipeline::build_pipeline(&desc, cfg.latency_ms())?;
    let workers = StreamWorkers::new(&gst_pipeline);
    // Frames produced before the senders exist are dropped by the leaky
    // video queue; nothing reaches the network until the ANSWER arrives.
    if let Err(err) = pipeline::play(&gst_pipeline).await {
        end_workers(workers).await?;
        return Err(err);
    }
    Ok((events, workers))
}

/// Waits for the capture to negotiate and takes its size into `cfg`. Until
/// then every size in play is the portal's compositor-space guess (`size_or`
/// documents why that is not pixels), and the OFFER must not carry a guess.
async fn adopt_capture_size(cfg: &mut StreamConfig, gst_pipeline: &gst::Pipeline) {
    let portal = (cfg.width, cfg.height);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(negotiated) = pipeline::negotiated_video_size(gst_pipeline) {
            (cfg.width, cfg.height) = negotiated;
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::info!("the capture did not negotiate a size in time");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    log_capture(gst_pipeline, cfg, portal);
}

/// One line on what the capture delivered against what is encoded, so the
/// log says whether the scaler is doing anything. `portal` is the size the
/// portal claimed.
fn log_capture(gst_pipeline: &gst::Pipeline, cfg: &StreamConfig, portal: (u32, u32)) {
    let delivered = pipeline::delivered_capture_size(gst_pipeline);
    let (caps, dmabuf) = pipeline::capture_memory(gst_pipeline)
        .unwrap_or_else(|| ("unknown".into(), "unknown".into()));
    tracing::info!(
        delivered = ?delivered.map(|(w, h)| format!("{w}x{h}")),
        encoding = format!("{}x{}", cfg.width, cfg.height),
        portal = format!("{}x{}", portal.0, portal.1),
        rescaled = delivered.is_some_and(|size| size != (cfg.width, cfg.height)),
        // Whether the frame is still on the GPU when it arrives, and whether
        // it could have been. See `pipeline::capture_memory`.
        %caps,
        %dmabuf,
        "capture negotiated"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encoder runs from before the ANSWER, at the bitrate of a guess.
    #[test]
    fn agreed_mode_reaches_the_encoder() {
        gst::init().unwrap();
        let mut cfg = StreamConfig {
            width: 1280,
            height: 720,
            fps: 60,
            encoder: pipeline::H264Encoder::X264,
            ..Default::default()
        };
        let desc = pipeline::mirror_pipeline_description(
            &cfg,
            &pipeline::VideoSource::Test,
            pipeline::CHROMECAST_MAX_RESOLUTION,
            false,
        );
        let (gst_pipeline, _events) = pipeline::build_pipeline(&desc, cfg.latency_ms()).unwrap();
        let _guard = pipeline::PipelineGuard::new(gst_pipeline.clone());
        cfg.fps = 30;
        cfg.bitrate_kbps = 2_000;
        apply_mode(&gst_pipeline, &cfg, (1280, 720, 60)).unwrap();

        let encoder = gst_pipeline.by_name(pipeline::ENCODER_NAME).unwrap();
        assert_eq!(encoder.property::<u32>("bitrate"), 2_000);
        let filter = gst_pipeline.by_name(pipeline::SCALE_CAPS).unwrap();
        let caps = filter.property::<gst::Caps>("caps");
        let rate = caps.structure(0).unwrap().get::<gst::Fraction>("framerate");
        assert_eq!(rate, Ok(gst::Fraction::new(30, 1)));
    }

    /// The paused clock passes the encoders' limit before one gives a frame,
    /// as on a computer where none works.
    #[tokio::test(start_paused = true)]
    async fn missing_encoder_keeps_the_error() {
        pipeline::init().unwrap();
        let video = pipeline::VideoSource::Test;
        let config = mirror_config(&video, pipeline::AudioSource::Silence, (1920, 1080)).await;
        // Neither `Unsupported`, which starts the HTTP path, nor `Gst`, which
        // a queue takes for the file's own fault.
        assert!(matches!(config, Err(NdError::Encoder(_))), "{config:?}");
    }

    #[test]
    fn http_fallback_on_negotiation_failure_only() {
        // The HTTP path costs seconds of delay: it is only worth taking when
        // the device genuinely has no mirroring support.
        assert!(is_unsupported(&NdError::Unsupported(
            "the receiver refused to start app 0F5096E8: NOT_FOUND".into()
        )));
        assert!(is_unsupported(&NdError::Unsupported(
            "the receiver refused the mirroring offer: {}".into()
        )));
        assert!(is_unsupported(&NdError::Unsupported(
            "the receiver accepted no usable stream".into()
        )));

        // A network or pipeline failure mid-session must not restart over
        // HTTP: that would trade one problem for another, at twice the delay.
        assert!(!is_unsupported(&NdError::Network(
            "connection dropped".into()
        )));
        assert!(!is_unsupported(&NdError::Gst("the encoder failed".into())));
        assert!(!is_unsupported(&NdError::Protocol(
            "the receiver stopped responding".into()
        )));
        assert!(!is_unsupported(&NdError::Cancelled));
    }
}
