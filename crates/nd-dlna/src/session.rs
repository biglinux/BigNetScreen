//! Running one transmission to a DLNA renderer.
//!
//! ## The order matters
//!
//! 1. the stream server listening;
//! 2. the pipeline built and in `Ready`: `multisocketsink` refuses `add`
//!    while the pipeline is in `Null` with only a warning, and the renderer
//!    then gets zero bytes;
//! 3. the server accepting, and only then `Stop`, `SetAVTransportURI` and
//!    `Play`, concurrently with serving, because a Panasonic fetches the URL
//!    from inside `SetAVTransportURI` rather than after `Play`. Handing it over
//!    first and serving afterwards deadlocks against our own accept loop;
//! 4. the renderer opens the `GET`; the socket goes to the sink.
//!
//! A screen's pipeline moves to `Playing` before step 3, so the renderer finds
//! a key frame at its first connection (`start_picture`); a file's only at
//! step 4, or its opening would play to nobody.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;

use nd_core::capture::CaptureSource;
use nd_core::media::FilePlaybackControl;
use nd_core::pipeline::{self, PipelineGuard, StreamConfig, TS_HTTP_SINK_NAME};
use nd_core::sink::{SinkState, SinkStatus, StreamLink};
use nd_core::stream_server::{DLNA_FILE_MEDIA, DLNA_MEDIA, MediaType, StreamServer};
use nd_core::{NdError, Result};

use crate::avtransport::{self, TransportState};
use crate::upnp::Service;

/// How long the renderer gets to open the `GET` after `Play`.
///
/// Generous: a television that was showing something else has to switch input
/// and start its media player first.
const FIRST_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the renderer is asked whether it is still playing.
const STATE_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Consecutive idle answers before the session is called over.
///
/// Two, because a renderer briefly reports `STOPPED` between loading and
/// playing on some firmware, and ending the session there would make it
/// impossible to ever start one.
const IDLE_POLLS_BEFORE_ENDING: u32 = 2;
/// A connection held this long means the renderer got past its start.
///
/// A Panasonic starts in steps: two short probes, a connection of about four
/// seconds, then the one it plays from, for as long as the picture is on. It
/// can give up two seconds into either of the last two and not come back, so
/// only a connection that outlasts the four-second step shows the start held.
const SETTLED_CONNECTION: Duration = Duration::from_secs(6);
/// How long the stream must have gone unread, with nothing ever settled,
/// before the renderer is taken to have given up on its start.
///
/// Its transport state is no help: the Panasonic keeps reporting the stream
/// it abandoned for half a minute or more.
const ABANDONED_START: Duration = Duration::from_secs(2);
/// How long after a hand-over the renderer is left to its probing before
/// that is judged.
const START_GRACE: Duration = Duration::from_secs(5);
/// How many times a renderer that gives up during its start is handed the
/// stream, the first included. Giving up on the last one ends the session.
const START_ATTEMPTS: u32 = 3;
const SIZE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a screen may take to deliver its first frame before the
/// renderer is handed the stream anyway.
const PICTURE_START_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the renderer may take to show what it still holds of a file that
/// ended, and how often it is asked. The sets measured in docs/dlna.md hold up
/// to six seconds.
const PLAY_OUT_LIMIT: Duration = Duration::from_secs(15);
const PLAY_OUT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often a file transmission's pause is checked to pass it on.
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// What the renderer shows as the item's title.
///
/// Not translated: the service runs with whatever environment D-Bus
/// activation gave it, and this string is read off a television.
const ITEM_TITLE: &str = "BigNetScreen";

/// # Errors
///
/// The stream server cannot be bound, no encoder works, the renderer refuses
/// the stream, never fetches it or gives up on every start, or the pipeline
/// fails. Ending through `cancel` is not an error.
pub async fn run(
    receiver: IpAddr,
    control: &Service,
    source: CaptureSource,
    status: &SinkStatus,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let result = Box::pin(stream(receiver, control, &source, status, cancel)).await;
    drop(source);
    result
}

async fn stream(
    receiver: IpAddr,
    control: &Service,
    source: &CaptureSource,
    status: &SinkStatus,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    status.set(SinkState::Connecting);
    let _radio = nd_core::radio::quiet();

    // A file may be paused by the renderer; a screen may not (see
    // `DLNA_FILE_MEDIA`).
    let media = if source.media.is_some() {
        DLNA_FILE_MEDIA
    } else {
        DLNA_MEDIA
    };
    let server = StreamServer::bind(receiver, media).await?;

    let cfg = encoding(source).await?;
    let desc = stream_description(source, &cfg);
    let (built, mut events) = pipeline::build_pipeline(&desc, cfg.latency_ms())?;
    let guard = PipelineGuard::new(built);
    let gst_pipeline = guard.pipeline().clone();
    if let Some(playback) = &source.media
        && let Some(control) = &playback.control
        && !control
            .attach_and_prepare(&gst_pipeline, playback.start, &mut cancel)
            .await?
    {
        return Ok(());
    }

    status.set(SinkState::WaitSocket);
    if *cancel.borrow() {
        return Ok(());
    }

    tracing::info!(%receiver, "handing the renderer the stream URL");
    let outcome = Box::pin(serve_until_over(
        &server,
        &gst_pipeline,
        &mut events,
        &mut cancel,
        control,
        source
            .media
            .as_ref()
            .and_then(|media| media.control.as_ref()),
        status,
        cfg,
    ))
    .await;

    // Always told, even on the way out of an error: a renderer left holding a
    // URL that stopped answering shows a frozen frame or an error card until
    // somebody picks up the remote.
    if let Err(err) = avtransport::stop(control).await {
        tracing::warn!(%err, "the renderer did not confirm the transmission ended");
    }
    drop(guard);
    outcome
}

/// The frame, frame rate, sound and encoder `source` is sent with.
async fn encoding(source: &CaptureSource) -> Result<StreamConfig> {
    // Portal dimensions use compositor coordinates, not necessarily pixels.
    // Let the scaler negotiate from the actual capture up to the preference.
    // A file comes with the frame it is to be sent in (see
    // `nd_core::media::tv_frame`); a screen takes the person's preference.
    let (width, height) = match (&source.media, source.size) {
        (Some(_), Some(frame)) => frame,
        _ => StreamConfig::preferred_or(pipeline::DLNA_MAX_RESOLUTION),
    };
    let mut cfg = StreamConfig {
        width,
        height,
        // An encoding target, not a frame rate negotiated with the TV.
        fps: StreamConfig::fps_for(&source.video_source(), 60).await,
        audio: source.audio_source(),
        ..Default::default()
    };
    let driver = pipeline::GpuDriver::detect();
    cfg.encoder =
        pipeline::working_encoder(driver, pipeline::Acceleration::preferred(), cfg).await?;
    Ok(cfg)
}

fn stream_description(source: &CaptureSource, cfg: &StreamConfig) -> String {
    // A television stretches whatever frame it gets over its whole screen, so
    // a film wider than 16:9 goes inside a 16:9 frame, black bars included.
    let target = if source.media.is_some() {
        pipeline::VideoTarget::Exact((cfg.width, cfg.height))
    } else {
        pipeline::VideoTarget::UpTo((cfg.width, cfg.height))
    };
    // The padding is what keeps the renderer's byte-counted prebuffer short;
    // see `ts_http_pipeline_description` for the measurements behind it.
    let mux_bitrate = cfg.scaled_bitrate_kbps().saturating_mul(1_000);
    pipeline::ts_http_pipeline_description(cfg, &source.video_source(), target, Some(mux_bitrate))
}

/// Hands the renderer the URL and serves it until the session is over.
///
/// The handshake runs while the server is already accepting, which is why this
/// is one function. A Panasonic fetches the URL from inside
/// `SetAVTransportURI` (an unreachable URL answers `500` with UPnP
/// `errorCode 716, Resource not found`). Handshaking first and serving
/// afterwards leaves that connection unaccepted: the SOAP call times out and
/// the session fails with a network error.
#[expect(
    clippy::too_many_arguments,
    reason = "one `select!` loop needs the server, the pipeline and the renderer together"
)]
async fn serve_until_over(
    server: &StreamServer,
    gst_pipeline: &gst::Pipeline,
    events: &mut pipeline::PipelineEvents,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    control: &Service,
    mut playback: Option<&FilePlaybackControl>,
    status: &SinkStatus,
    mut cfg: StreamConfig,
) -> Result<()> {
    let sink = gst_pipeline
        .by_name(TS_HTTP_SINK_NAME)
        .ok_or_else(|| NdError::Gst(format!("element {TS_HTTP_SINK_NAME} not found")))?;
    let url = &server.url();
    if server.media() == DLNA_MEDIA && !start_picture(gst_pipeline, cancel).await? {
        return Ok(());
    }
    let started = AtomicBool::new(false);
    let serve = serve_stream(
        server,
        &sink,
        gst_pipeline,
        &started,
        status,
        cancel.clone(),
    );
    tokio::pin!(serve);

    let deadline = tokio::time::sleep(FIRST_CLIENT_TIMEOUT);
    tokio::pin!(deadline);
    let mut deadline_checked = false;

    // Some TVs fetch only after a slow SetAVTransportURI/Play handshake.
    // Read caps after that fetch, never publish the initial ceiling as fact.
    let mut measure = tokio::time::interval(SIZE_POLL_INTERVAL);
    measure.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut measured = false;

    // A player pauses the file pipeline, which then sends nothing; the
    // renderer has to be told as well, or it gives up on the silent stream.
    // A screen is never paused.
    let pausable = server.media() == DLNA_FILE_MEDIA;
    let paused_here = AtomicBool::new(false);
    let resumed = AtomicBool::new(false);
    // Whether the renderer is being handed the stream, or told to pause or
    // play; the first hand-over starts below.
    let commanding = AtomicBool::new(true);
    let mut pause_watch = tokio::time::interval(PAUSE_POLL_INTERVAL);
    pause_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Run beside the server, like the handshake: a resume may hand the URL
    // over again, and some renderers fetch it from inside that request.
    let telling = futures::FutureExt::fuse(follow_pause(control, url, false, server.media()));
    tokio::pin!(telling);
    telling.set(futures::future::Fuse::terminated());

    let renderer_done = until_renderer_stops(
        control,
        &paused_here,
        &resumed,
        &commanding,
        gst_pipeline,
        pausable,
        STATE_POLL_INTERVAL,
    );
    tokio::pin!(renderer_done);

    let handshake = hand_over(control, server, 0);
    tokio::pin!(handshake);
    let mut handed_over = false;
    let mut start = Start::new();
    let mut start_watch = tokio::time::interval(Duration::from_millis(500));
    start_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            result = &mut serve => return result,

            // Polling a finished future panics, and a `select!` guard *is*
            // re-evaluated on every loop iteration, which is what makes this
            // the right place for the check.
            result = &mut handshake, if !handed_over => {
                let renderer_plays = result?;
                handed_over = true;
                commanding.store(false, Ordering::SeqCst);
                start.handed_at = tokio::time::Instant::now();
                if !renderer_plays {
                    continue;
                }
                start.attempts += 1;
                if !started.load(Ordering::SeqCst) {
                    status.set(SinkState::WaitStreaming);
                }
                tracing::info!("Play accepted by the renderer");
            }

            // The viewer pressed stop on the remote, or switched the set off.
            // A normal end, not an error. Always polled: a request left halfway
            // would keep a set that serves one connection at a time from the
            // next command.
            () = &mut renderer_done => return Ok(()),

            // The same stream, handed over again, usually survives. Not while
            // the renderer is being told to pause or play: that may hand the
            // stream over itself.
            _ = start_watch.tick(), if handed_over
                && !start.settled
                && !paused_here.load(Ordering::SeqCst)
                && futures::future::FusedFuture::is_terminated(&*telling) =>
            {
                if !start.was_given_up(server) {
                    continue;
                }
                tracing::warn!(
                    attempts = start.attempts,
                    "the renderer left the stream before the picture started"
                );
                handed_over = false;
                commanding.store(true, Ordering::SeqCst);
                handshake.set(hand_over(control, server, start.attempts));
            }

            // Not `is_elapsed`: that holds as soon as the timer fires, even when
            // another branch is the one taken.
            _ = &mut deadline, if !deadline_checked => {
                deadline_checked = true;
                if !started.load(Ordering::SeqCst) {
                    return Err(NdError::Protocol(format!(
                        "the renderer never fetched the stream within {}s",
                        FIRST_CLIENT_TIMEOUT.as_secs()
                    )));
                }
            }

            result = &mut telling => {
                commanding.store(false, Ordering::SeqCst);
                start.handed_at = tokio::time::Instant::now();
                if let Err(err) = result {
                    tracing::warn!(%err, "the renderer did not follow the pause");
                }
            }

            _ = pause_watch.tick(), if handed_over && pausable => {
                if !started.load(Ordering::SeqCst)
                    || !futures::future::FusedFuture::is_terminated(&*telling)
                {
                    continue;
                }
                if let Some(playback) = playback.take() {
                    playback.release_hold().await?;
                }
                let paused = heading_for_pause(gst_pipeline);
                // The renderer may close its connection to a paused file.
                if paused {
                    start.handed_at = tokio::time::Instant::now();
                }
                if paused == paused_here.load(Ordering::SeqCst) {
                    continue;
                }
                paused_here.store(paused, Ordering::SeqCst);
                if !paused {
                    resumed.store(true, Ordering::SeqCst);
                }
                commanding.store(true, Ordering::SeqCst);
                telling.set(futures::FutureExt::fuse(follow_pause(control, url, paused, server.media())));
            }

            _ = measure.tick(), if !measured => {
                if !started.load(Ordering::SeqCst) {
                    continue;
                }
                measured = adopt_negotiated_size(gst_pipeline, &mut cfg, control, status);
            }

            event = futures::StreamExt::next(events) => match event {
                Some(pipeline::PipelineEvent::Error { message, debug: details }) => {
                    tracing::error!(error = %message, %details, "the DLNA pipeline failed");
                    return Err(NdError::Gst(message));
                }
                Some(pipeline::PipelineEvent::Eos) => {
                    let told_to_play = async {
                        if !handed_over {
                            (&mut handshake).await?;
                        }
                        if !futures::future::FusedFuture::is_terminated(&*telling)
                            && let Err(err) = (&mut telling).await
                        {
                            tracing::warn!(%err, "the renderer did not follow the pause");
                        }
                        Ok(())
                    };
                    // A file can end before the hand-over that lets its pause in.
                    if let Some(playback) = playback {
                        playback.release_hold().await?;
                    }
                    tokio::select! {
                        () = play_out(server, &sink, control, gst_pipeline, &paused_here, told_to_play) => {}
                        _ = cancel.changed() => {}
                    }
                    return Ok(());
                }
                None => return Err(NdError::Gst("the DLNA pipeline event stream closed".into())),
            },
        }
    }
}

/// Serves the stream; the first client sets `started` and the pipeline going.
async fn serve_stream(
    server: &StreamServer,
    sink: &gst::Element,
    gst_pipeline: &gst::Pipeline,
    started: &AtomicBool,
    status: &SinkStatus,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let play = || {
        started.store(true, Ordering::SeqCst);
        // The renderer is reading: that is the moment the screen is actually
        // on the television, and the moment the interface should stop saying
        // "preparing".
        status.set(SinkState::Streaming);
        gst_pipeline
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|e| NdError::Gst(e.to_string()))
    };
    server.serve(sink.clone(), play, cancel).await
}

/// How the renderer is getting on with starting the stream.
struct Start {
    /// When it was last handed the stream, or left to hold or resume it.
    handed_at: tokio::time::Instant,
    /// How many times it was handed the stream.
    attempts: u32,
    settled: bool,
}

impl Start {
    fn new() -> Self {
        Self {
            handed_at: tokio::time::Instant::now(),
            attempts: 0,
            settled: false,
        }
    }

    /// Whether the renderer gave up before the picture started. Once a
    /// connection has settled the picture has started.
    fn was_given_up(&mut self, server: &StreamServer) -> bool {
        self.settled = server.longest_receiver() >= SETTLED_CONNECTION;
        !self.settled
            && self.handed_at.elapsed() >= START_GRACE
            && server
                .abandoned_for()
                .is_some_and(|gap| gap >= ABANDONED_START)
    }
}

/// Waits until the renderer has shown what it still held when the file ended:
/// a `Stop` sent at once would cut it. A clip can end before the renderer was
/// `told_to_play`; one that refuses it then is passed over. A pause, the app's
/// or the renderer's own, does not count towards [`PLAY_OUT_LIMIT`].
async fn play_out(
    server: &StreamServer,
    sink: &gst::Element,
    control: &Service,
    file_pipeline: &gst::Pipeline,
    paused_here: &AtomicBool,
    told_to_play: impl Future<Output = Result<()>>,
) {
    let flushed = AtomicBool::new(false);
    let flush = async {
        server.finish(sink).await;
        flushed.store(true, Ordering::SeqCst);
        std::future::pending().await
    };
    let held = AtomicBool::new(paused_here.load(Ordering::SeqCst));
    let shown = async {
        match told_to_play.await {
            Ok(()) => {}
            Err(NdError::Network(err)) => {
                tracing::warn!(%err, "the renderer did not confirm a file that had already ended");
            }
            Err(err) => {
                tracing::warn!(%err, "the renderer refused a file that had already ended");
                return;
            }
        }
        until_shown(control, file_pipeline, paused_here, &flushed, &held).await;
    };
    let limit = async {
        let mut left = PLAY_OUT_LIMIT;
        while !left.is_zero() {
            tokio::time::sleep(PLAY_OUT_POLL_INTERVAL).await;
            if !held.load(Ordering::SeqCst) {
                left = left.saturating_sub(PLAY_OUT_POLL_INTERVAL);
            }
        }
    };
    // Together: a renderer may answer only once it has the whole clip.
    tokio::select! {
        () = shown => {}
        () = flush => {}
        () = limit => tracing::debug!("the renderer did not say it had finished the file"),
    }
}

/// Waits until the renderer says it has nothing left to show, and passes the
/// app's pauses on meanwhile. `held` says that it holds the picture, or is
/// being told to.
async fn until_shown(
    control: &Service,
    file_pipeline: &gst::Pipeline,
    paused_here: &AtomicBool,
    flushed: &AtomicBool,
    held: &AtomicBool,
) {
    let mut played = false;
    let mut idle_since = None;
    loop {
        tokio::time::sleep(PLAY_OUT_POLL_INTERVAL).await;
        // Before it plays, or while a connection it never reads is not
        // flushed, idle has to last longer than it may between loading
        // and playing.
        let whole = flushed.load(Ordering::SeqCst);
        let paused = heading_for_pause(file_pipeline);
        if paused != paused_here.swap(paused, Ordering::SeqCst) {
            held.store(paused, Ordering::SeqCst);
            let told = if paused {
                avtransport::pause(control).await
            } else {
                avtransport::play(control).await
            };
            if let Err(err) = told {
                tracing::warn!(%err, "the renderer did not follow the pause");
            }
        }
        let state = avtransport::transport_state(control).await;
        // A set that does not answer may have been switched off.
        held.store(
            matches!(state, Ok(state) if paused || state == TransportState::Paused),
            Ordering::SeqCst,
        );
        match state {
            Ok(TransportState::Idle) => {}
            state => {
                played |= matches!(state, Ok(TransportState::Playing));
                idle_since = None;
                continue;
            }
        }
        let idle = idle_since.get_or_insert_with(tokio::time::Instant::now);
        if (whole && played) || idle.elapsed() >= STATE_POLL_INTERVAL {
            return;
        }
    }
}

/// Starts a screen's pipeline and waits until its picture flows; `false` if
/// the session was cancelled meanwhile.
///
/// A renderer's first connection lasts a few tens of milliseconds, less than
/// a capture takes to deliver its first frame (about 160 ms for a new virtual
/// screen), and a renderer that finds no key frame there gives up; so the
/// renderer is told where the stream is only after that. A file is not
/// started here: it waits for the first read, or its opening would play to
/// nobody.
async fn start_picture(
    pipeline: &gst::Pipeline,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<bool> {
    pipeline::play(pipeline).await?;
    let deadline = tokio::time::Instant::now() + PICTURE_START_TIMEOUT;
    while pipeline::negotiated_video_size(pipeline).is_none()
        && tokio::time::Instant::now() < deadline
    {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
            _ = cancel.changed() => return Ok(false),
        }
    }
    Ok(true)
}

/// Tells the renderer to play the stream, which it gave up on `attempts` times;
/// an error once those are [`START_ATTEMPTS`]. `false` if it did not give up:
/// it was paused from its remote, which only its state tells apart, or is
/// back by the time it says its state.
async fn hand_over(control: &Service, server: &StreamServer, attempts: u32) -> Result<bool> {
    if attempts > 0 {
        let state = avtransport::transport_state(control).await;
        if matches!(state, Ok(TransportState::Paused)) || server.abandoned_for().is_none() {
            return Ok(false);
        }
    }
    if attempts == START_ATTEMPTS {
        return Err(NdError::Protocol(format!(
            "the renderer gave up on the stream {START_ATTEMPTS} times before the picture started"
        )));
    }
    // A renderer already showing something may refuse a new URI, and one
    // request settles it. Failing here is not fatal: most often there was
    // simply nothing to stop.
    if let Err(err) = avtransport::stop(control).await {
        tracing::debug!(%err, "the renderer had nothing to stop, or would not");
    }
    avtransport::set_uri(control, &server.url(), ITEM_TITLE, server.media()).await?;
    avtransport::play(control).await?;
    Ok(true)
}

/// Whether the pipeline is paused or on its way there: the renderer should
/// hear about a pause as soon as it is asked for, not once it is reached.
fn heading_for_pause(pipeline: &gst::Pipeline) -> bool {
    let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
    let target = if pending == gst::State::VoidPending {
        current
    } else {
        pending
    };
    target == gst::State::Paused
}

/// Once caps are negotiated, rates the encoder and multiplex for the real
/// picture size and publishes it. `false` while there is nothing to measure.
fn adopt_negotiated_size(
    gst_pipeline: &gst::Pipeline,
    cfg: &mut StreamConfig,
    control: &Service,
    status: &SinkStatus,
) -> bool {
    let Some((width, height)) = pipeline::negotiated_video_size(gst_pipeline) else {
        return false;
    };
    (cfg.width, cfg.height) = (width, height);
    let kbps = cfg.scaled_bitrate_kbps();
    if pipeline::set_encoder_bitrate(gst_pipeline, cfg.encoder, kbps)
        && let Some(mux) = gst_pipeline.by_name(pipeline::MUX_NAME)
    {
        let mux_bitrate = u64::from(kbps) * 1_000;
        mux.set_property("bitrate", mux_bitrate);
        if let Some(sink) = gst_pipeline.by_name(TS_HTTP_SINK_NAME) {
            sink.set_property("units-max", pipeline::dlna_backlog_bytes(mux_bitrate));
        }
    }
    status.set_link(StreamLink {
        width,
        height,
        fps: cfg.fps,
        endpoint: Some(control.endpoint.addr),
        receivers: None,
        without_sound: false,
    });
    let delivered = pipeline::delivered_capture_size(gst_pipeline);
    tracing::info!(
        delivered = ?delivered.map(|(w, h)| format!("{w}x{h}")),
        encoding = format!("{width}x{height}"),
        rescaled = delivered.is_some_and(|d| d != (width, height)),
        "capture negotiated"
    );
    true
}

/// Passes the file pipeline's pause or resume on to the renderer.
async fn follow_pause(control: &Service, url: &str, paused: bool, media: MediaType) -> Result<()> {
    if paused {
        return avtransport::pause(control).await;
    }
    match avtransport::play(control).await {
        Err(NdError::Protocol(_)) => {}
        answered_or_unreached => return answered_or_unreached,
    }
    // A renderer can give up on a stream that stayed silent through a long
    // pause: gmediarender's HTTP source times out after 15 s, retries with a
    // Range this live stream cannot honour, then refuses Play. Handed the URL
    // again, it fetches afresh from the file's current position.
    avtransport::set_uri(control, url, ITEM_TITLE, media).await?;
    avtransport::play(control).await
}

fn set_file_state(file_pipeline: &gst::Pipeline, state: gst::State) {
    if let Err(err) = file_pipeline.set_state(state) {
        tracing::warn!(%err, ?state, "the file did not follow the renderer");
    }
}

/// Resolves when the renderer's own view of the session says it is over.
///
/// Without this, pressing stop on the television's remote leaves us capturing,
/// encoding and sending to nobody: the TCP connection can stay open long after
/// the renderer stopped reading it, so silence on the socket proves nothing.
///
/// A pause is not an end when `paused_here` says the renderer was told to
/// pause because the file pipeline did. A file the renderer can pause
/// (`follows_pause`) also follows a pause from the remote: the pipeline holds
/// until the renderer plays again. Left producing, it would fill a connection
/// the renderer stopped reading until the queue limit ended the session.
///
/// `resumed` says that the app resumed the file since the last poll. That poll
/// and one in flight meanwhile may still tell of the pause. While
/// `commanding`, the renderer has yet to take a command: no poll starts, and
/// the answer to one in flight is passed over.
async fn until_renderer_stops(
    control: &Service,
    paused_here: &AtomicBool,
    resumed: &AtomicBool,
    commanding: &AtomicBool,
    file_pipeline: &gst::Pipeline,
    follows_pause: bool,
    every: Duration,
) {
    let mut ticker = tokio::time::interval(every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut ever_played = false;
    let mut idle_polls = 0;
    let mut paused_by_renderer = false;
    loop {
        ticker.tick().await;
        if commanding.load(Ordering::SeqCst) {
            continue;
        }
        let just_resumed = resumed.swap(false, Ordering::SeqCst);
        if just_resumed {
            idle_polls = 0;
            paused_by_renderer = false;
        }
        let state = avtransport::transport_state(control).await;
        if commanding.load(Ordering::SeqCst) {
            continue;
        }
        match state {
            Ok(TransportState::Playing) => {
                ever_played = true;
                idle_polls = 0;
                // Flag first, with no await between: the pause watcher must
                // not read the resumed pipeline as a pause to pass back.
                if std::mem::take(&mut paused_by_renderer) {
                    paused_here.store(false, Ordering::SeqCst);
                    tracing::info!("the renderer resumed; resuming the file");
                    set_file_state(file_pipeline, gst::State::Playing);
                }
            }
            Ok(TransportState::Transitioning) => idle_polls = 0,
            Ok(TransportState::Paused)
                if paused_here.load(Ordering::SeqCst)
                    || just_resumed
                    || resumed.load(Ordering::SeqCst) =>
            {
                idle_polls = 0;
            }
            Ok(TransportState::Paused) if follows_pause && ever_played => {
                idle_polls = 0;
                paused_by_renderer = true;
                paused_here.store(true, Ordering::SeqCst);
                tracing::info!("the renderer paused; holding the file");
                set_file_state(file_pipeline, gst::State::Paused);
            }
            // Idle before it ever played just means the television has not
            // caught up yet; only a renderer that started and then stopped is
            // a renderer that finished.
            Ok(TransportState::Idle | TransportState::Paused) if !ever_played => {}
            Ok(TransportState::Idle | TransportState::Paused) => {
                idle_polls += 1;
                if idle_polls >= IDLE_POLLS_BEFORE_ENDING {
                    tracing::info!("the renderer stopped playing; ending the transmission");
                    return;
                }
            }
            // A renderer that stopped answering is a television that was
            // switched off. Same conclusion, reached from the other side.
            Err(err) => {
                idle_polls += 1;
                if idle_polls >= IDLE_POLLS_BEFORE_ENDING {
                    tracing::info!(%err, "the renderer stopped answering; ending the transmission");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
