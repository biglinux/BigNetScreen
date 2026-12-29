//! Streaming the negotiated tracks: their shared socket, a thread for each,
//! and the wait for the first of them, or of the pipeline, to end.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime};

use gst::prelude::*;
use gstreamer as gst;

use nd_core::latency::{self, Profile};
use nd_core::media::FilePlaybackControl;
use nd_core::pacing::BurstPacer;
use nd_core::pipeline::{self, MIRROR_AUDIO_SINK, MIRROR_VIDEO_SINK, StreamConfig};
use nd_core::sink::{SinkState, SinkStatus};
use nd_core::{NdError, Result};

use super::feedback::{self, FeedbackRoutes, NackBatch};
use super::sender::StreamSender;
use super::timestamps;
use super::worker::{SessionSignals, VideoControl, Worker};
use crate::mirror::{self, Negotiated};
use crate::playout::PlayoutControl;
use crate::session::pipeline_end;

/// Stops the pipeline before joining the session's threads, including on a
/// failed startup.
pub(super) struct StreamWorkers {
    pub(super) pipeline: gst::Pipeline,
    pub(super) events: pipeline::PipelineEvents,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl StreamWorkers {
    pub(super) fn new(pipeline: gst::Pipeline, events: pipeline::PipelineEvents) -> Self {
        Self {
            pipeline,
            events,
            stop: Arc::default(),
            threads: Vec::new(),
        }
    }
}

impl Drop for StreamWorkers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        pipeline::stop(&self.pipeline);
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                tracing::error!("a Cast worker panicked during shutdown");
            }
        }
    }
}

/// The UDP socket every track of the session sends from. The receiver ties the
/// session to the address of the first packet it gets, and would take another
/// port for another session.
fn session_socket(target: SocketAddr) -> Result<UdpSocket> {
    let net = |e: std::io::Error| NdError::Network(e.to_string());
    let bind = if target.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = UdpSocket::bind(bind).map_err(net)?;
    socket.connect(target).map_err(net)?;
    socket
        .set_write_timeout(Some(Duration::from_millis(50)))
        .map_err(net)?;
    // Bounds how long the feedback reader takes to notice the stop.
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(net)?;
    Ok(socket)
}

/// The sink of each track, and whether the receiver takes it.
pub(super) fn accepted_tracks(session: &Negotiated) -> [(&'static str, bool); 2] {
    [
        (MIRROR_VIDEO_SINK, session.video().is_some()),
        (MIRROR_AUDIO_SINK, session.audio().is_some()),
    ]
}

/// A sender for each accepted track. Video and its repairs share one pacer and
/// audio has its own: a video frame fills a burst window by itself, and an Opus
/// packet queued behind it would drift behind the picture.
fn track_senders(
    cfg: &StreamConfig,
    gst_pipeline: &gst::Pipeline,
    session: &Negotiated,
    socket: &Arc<UdpSocket>,
    stop: &Arc<AtomicBool>,
    playout_delay_ms: &Arc<AtomicU32>,
) -> Result<Vec<StreamSender>> {
    let mut senders = Vec::new();
    if let Some(stream) = session.video() {
        let pacer = BurstPacer::new(stop.clone());
        senders.push(StreamSender::new(
            gst_pipeline,
            stream,
            socket.clone(),
            cfg.fps,
            pacer,
            playout_delay_ms.clone(),
        )?);
    }
    if let Some(stream) = session.audio() {
        let pacer = BurstPacer::new(stop.clone());
        match StreamSender::new(
            gst_pipeline,
            stream,
            socket.clone(),
            cfg.fps,
            pacer,
            playout_delay_ms.clone(),
        ) {
            Ok(sender) => senders.push(sender),
            // Video is what matters here, and the receiver accepted the
            // streams individually.
            Err(err) => tracing::warn!(%err, "no audio track in this session"),
        }
    }
    if senders.is_empty() {
        return Err(NdError::Unsupported(
            "the receiver accepted no usable stream".into(),
        ));
    }
    // An appsink nobody drains must not stall the pipeline.
    for (name, accepted) in accepted_tracks(session) {
        if !accepted && let Some(element) = gst_pipeline.by_name(name) {
            element.set_property("drop", true);
            element.set_property("max-buffers", 1u32);
            element.set_property("wait-on-eos", false);
        }
    }
    Ok(senders)
}

/// Where each sender's feedback goes, and the inbox its retransmission
/// requests arrive in.
fn route_feedback(
    session: &Negotiated,
    senders: &[StreamSender],
) -> (FeedbackRoutes, Vec<Receiver<NackBatch>>) {
    let mut routes = FeedbackRoutes::new(session);
    let inboxes = senders
        .iter()
        .map(|sender| {
            routes.add_track(
                sender.ssrc(),
                sender.checkpoint.clone(),
                sender.link.clone(),
            )
        })
        .collect();
    (routes, inboxes)
}

/// The wall clock at running time zero, and the running time now. Sender
/// reports pair NTP with RTP for the same instant: NTP is that clock plus the
/// running time.
fn clock_origin(gst_pipeline: &gst::Pipeline) -> (SystemTime, gst::ClockTime) {
    let now = SystemTime::now();
    let running = gst_pipeline
        .current_running_time()
        .unwrap_or(gst::ClockTime::ZERO);
    let origin = now
        .checked_sub(Duration::from_nanos(running.nseconds()))
        .unwrap_or(now);
    (origin, running)
}

/// The low-latency profile on Chromium, whose clock the picture is moved
/// against (see [`timestamps::LOW_LATENCY_TIMESTAMP_SLIP`]).
fn keep_low_latency(
    sender: &mut StreamSender,
    session: &Negotiated,
    playback: mirror::Playback,
    profile: Profile,
) {
    if playback != mirror::Playback::Chromium || profile != Profile::Low {
        return;
    }
    sender.report_every_frame = true;
    if session.audio().is_none() {
        sender.slip.target = timestamps::LOW_LATENCY_TIMESTAMP_SLIP;
    }
}

/// What the video thread keeps to: the agreed bitrate and, on Chromium, the
/// playout delay the receiver holds.
fn video_control(
    cfg: &StreamConfig,
    gst_pipeline: &gst::Pipeline,
    session: &Negotiated,
    playback: mirror::Playback,
    playout_delay_ms: &Arc<AtomicU32>,
) -> VideoControl {
    let adapts = playback == mirror::Playback::Chromium && mirror::adapts_playout_delay();
    let playout = adapts.then(|| {
        PlayoutControl::new(
            session.offer.target_delay_ms,
            session.max_delay_ms(),
            Instant::now(),
        )
    });
    VideoControl::new(
        gst_pipeline,
        cfg.encoder,
        cfg.bitrate_kbps,
        playout,
        playout_delay_ms.clone(),
    )
}

/// Starts the thread of each track, on the clock of the playing pipeline.
fn start_workers(
    cfg: &StreamConfig,
    workers: &mut StreamWorkers,
    session: &Negotiated,
    playback: mirror::Playback,
    tracks: impl Iterator<Item = (StreamSender, Receiver<NackBatch>)>,
    signals: &SessionSignals,
    playout_delay_ms: &Arc<AtomicU32>,
) -> Result<()> {
    let gst_pipeline = workers.pipeline.clone();
    let (clock_origin, running) = clock_origin(&gst_pipeline);
    for (mut sender, nacks) in tracks {
        sender.clock_origin = clock_origin;
        sender.base_origin = gst_pipeline.base_time().unwrap_or(gst::ClockTime::ZERO);
        // A file waits in its own decoder; a capture went on while the
        // receiver negotiated.
        if !matches!(cfg.audio, pipeline::AudioSource::MediaFile { .. }) {
            sender.capture_start = Some(running);
        }
        let video = sender.is_video().then(|| {
            keep_low_latency(&mut sender, session, playback, latency::current());
            video_control(cfg, &gst_pipeline, session, playback, playout_delay_ms)
        });
        let name = format!("cast-{}", sender.label());
        let worker = Worker::new(sender, nacks, signals.clone(), video);
        let thread = std::thread::Builder::new()
            .name(name)
            .spawn(move || worker.run())
            .map_err(|e| NdError::Gst(e.to_string()))?;
        workers.threads.push(thread);
    }
    Ok(())
}

/// Streams the negotiated tracks until cancellation, the end of the stream, or
/// a failure in any thread; the threads stay in `workers`. The pipeline arrives
/// running, since the OFFER was written from its size, and a file paused
/// meanwhile stays on its first picture.
pub(super) async fn stream(
    cfg: &StreamConfig,
    workers: &mut StreamWorkers,
    session: &Negotiated,
    playback: mirror::Playback,
    controls: Option<&FilePlaybackControl>,
    status: &SinkStatus,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if *cancel.borrow() {
        return Ok(());
    }
    status.set(SinkState::WaitStreaming);

    let gst_pipeline = workers.pipeline.clone();
    let (ip, port) = session.target();
    let target = SocketAddr::new(ip, port);
    let socket = Arc::new(session_socket(target)?);
    tracing::debug!(source = ?socket.local_addr().ok(), %target, "mirroring session socket");

    let playout_delay_ms = Arc::new(AtomicU32::new(session.offer.target_delay_ms));
    let senders = track_senders(
        cfg,
        &gst_pipeline,
        session,
        &socket,
        &workers.stop,
        &playout_delay_ms,
    )?;
    let (signals, finished) = SessionSignals::new(workers.stop.clone(), senders.len());
    let (routes, inboxes) = route_feedback(session, &senders);
    workers
        .threads
        .push(feedback::spawn_reader(socket, routes, signals.clone())?);

    tracing::info!(%target, streams = senders.len(), "starting Cast mirroring");
    pipeline::play(&gst_pipeline).await?;
    let tracks = senders.into_iter().zip(inboxes);
    start_workers(
        cfg,
        workers,
        session,
        playback,
        tracks,
        &signals,
        &playout_delay_ms,
    )?;

    follow(
        signals.picture_shown.subscribe(),
        finished,
        &mut workers.events,
        controls,
        status,
        cancel,
    )
    .await
}

/// Lets the pauses in once the receiver shows the picture, and gives the
/// session's [`outcome`].
async fn follow(
    mut picture_shown: tokio::sync::watch::Receiver<bool>,
    finished: tokio::sync::oneshot::Receiver<Result<()>>,
    events: &mut pipeline::PipelineEvents,
    controls: Option<&FilePlaybackControl>,
    status: &SinkStatus,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let outcome = outcome(finished, events, cancel);
    tokio::pin!(outcome);
    tokio::select! {
        ended = &mut outcome => return ended,
        _ = picture_shown.wait_for(|shown| *shown) => status.set(SinkState::Streaming),
    }
    if let Some(controls) = controls {
        controls.release_hold().await?;
    }
    outcome.await
}

/// Waits for the first of: a thread's outcome, a pipeline error, or
/// cancellation. At the end of the stream the threads still have the receiver
/// to wait for.
async fn outcome(
    mut finished: tokio::sync::oneshot::Receiver<Result<()>>,
    events: &mut pipeline::PipelineEvents,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    loop {
        tokio::select! {
            result = &mut finished => return result.unwrap_or_else(|_| {
                Err(NdError::Gst("Cast workers exited without a completion status".into()))
            }),
            ended = pipeline_end(events) => ended?,
            _ = cancel.changed() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::receiver_tests;
    use super::*;
    use crate::mirror::MirrorConfig;

    /// Sound the receiver refused still leaves the encoder, and nobody takes
    /// it: the film must reach its end all the same.
    #[test]
    fn refused_sound_stalls_nothing() {
        gst::init().unwrap();
        let gst_pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=1 ! appsink name={MIRROR_VIDEO_SINK} wait-on-eos=false \
             audiotestsrc num-buffers=50 \
             ! appsink name={MIRROR_AUDIO_SINK} sync=false max-buffers=8 drop=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _guard = pipeline::PipelineGuard::new(gst_pipeline.clone());
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        let session = Negotiated::accepting(&MirrorConfig::default(), target, &[100_002]);
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let senders = track_senders(
            &StreamConfig::default(),
            &gst_pipeline,
            &session,
            &socket,
            &Arc::default(),
            &Arc::default(),
        );
        assert_eq!(senders.unwrap().len(), 1);
        gst_pipeline.set_state(gst::State::Playing).unwrap();
        let ended = gst_pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(5), &[gst::MessageType::Eos]);
        assert!(ended.is_some(), "the sound stalled the pipeline");
    }

    /// The slip would move the picture ahead of a sound that is sent.
    #[test]
    fn low_latency_moves_a_silent_picture_on_chromium() {
        use super::super::sender::tests::track_sender;
        use crate::mirror::Playback::{Chromium, Scheduled};
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        let slip = timestamps::LOW_LATENCY_TIMESTAMP_SLIP;
        for (playback, profile, sound, reports, slips) in [
            (Chromium, Profile::Low, false, true, slip),
            (Chromium, Profile::Low, true, true, Duration::ZERO),
            (Chromium, Profile::Responsive, false, false, Duration::ZERO),
            (Scheduled, Profile::Low, false, false, Duration::ZERO),
        ] {
            let accepted: &[u32] = if sound { &[2, 4] } else { &[2] };
            let session = Negotiated::accepting(&MirrorConfig::default(), target, accepted);
            let (mut sender, ..) = track_sender(true);
            keep_low_latency(&mut sender, &session, playback, profile);
            assert_eq!(
                (sender.report_every_frame, sender.slip.target),
                (reports, slips),
                "{playback:?}, {profile:?}, sound: {sound}"
            );
        }
    }

    /// The pipeline ends before the receiver has shown all of it.
    #[tokio::test]
    async fn end_of_stream_awaits_tracks() {
        let (signals, finished) = tokio::sync::oneshot::channel();
        let (mut bus, mut events) = futures::channel::mpsc::channel(1);
        let (_stop, mut cancel) = tokio::sync::watch::channel(false);
        bus.try_send(pipeline::PipelineEvent::Eos).unwrap();
        let ended = outcome(finished, &mut events, &mut cancel);
        tokio::pin!(ended);
        let early = tokio::time::timeout(Duration::from_millis(50), &mut ended).await;
        assert!(early.is_err(), "{early:?}");
        signals.send(Ok(())).unwrap();
        ended.await.unwrap();
    }

    fn rx_threads() -> usize {
        std::fs::read_dir("/proc/self/task")
            .expect("procfs lists the threads of this process")
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                std::fs::read_to_string(e.path().join("comm"))
                    .unwrap_or_default()
                    .trim()
                    == "cast-rtcp-rx"
            })
            .count()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rtcp_thread_is_joined_on_stop() {
        nd_core::test_support::use_plain_settings();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let cfg = StreamConfig {
            width: 320,
            height: 240,
            fps: 30,
            encoder: pipeline::H264Encoder::X264,
            audio: pipeline::AudioSource::Silence,
            ..Default::default()
        };
        let offered = MirrorConfig {
            width: 320,
            height: 240,
            ..Default::default()
        };
        let target = peer.local_addr().unwrap();
        let negotiated = Negotiated::accepting(&offered, target, &[100_002, 100_004]);
        let _alone = receiver_tests::ONE_SESSION.lock().await;
        let before = rx_threads();
        // The session builds and starts the pipeline before negotiating, so
        // the test hands `stream` a running pipeline too.
        let desc = pipeline::mirror_pipeline_description(
            &cfg,
            &pipeline::VideoSource::Test,
            pipeline::CHROMECAST_MAX_RESOLUTION,
        );
        let (gst_pipeline, events) = pipeline::build_pipeline(&desc, cfg.latency_ms()).unwrap();
        gst_pipeline.set_state(gst::State::Playing).unwrap();
        let mut workers = StreamWorkers::new(gst_pipeline, events);
        // Armed only now: a cold plugin registry can make the build above slower
        // than the deadline, and `stream` would then return before starting.
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.send(true).unwrap();
        });
        stream(
            &cfg,
            &mut workers,
            &negotiated,
            mirror::Playback::Chromium,
            None,
            &SinkStatus::new(),
            &mut rx,
        )
        .await
        .unwrap();
        assert!(rx_threads() > before);
        drop(workers);
        // The kernel lists a joined thread a moment longer.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while rx_threads() > before && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(rx_threads(), before);
    }
}
