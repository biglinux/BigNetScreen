//! The HTTP path to a Chromecast: the Default Media Receiver fetching an
//! MPEG-TS stream. The sink in `lib.rs` takes it when the receiver has no
//! mirroring app ([`crate::mirror_session`] is the low-latency path).
//!
//! Capture feeds the nd-core pipeline into a `multisocketsink`. The Cast
//! channel ([`crate::cast`]) sends LAUNCH and then LOAD with the URL; the
//! receiver opens the GET, and `nd_core::stream_server` hands that socket to
//! the sink.
//!
//! The order is load-bearing:
//!
//! 1. the HTTP server listens, because the `LOAD` URL has to answer;
//! 2. the pipeline is built and in `Ready`, as `build_pipeline` returns it:
//!    `multisocketsink` refuses `add` in `Null` with only a `WARNING`, and the
//!    receiver then gets zero bytes;
//! 3. `LAUNCH` of the Default Media Receiver and `LOAD` of the URL;
//! 4. the receiver opens the `GET`, the socket goes to the sink, and only then
//!    does the pipeline go to `Playing`.
//!
//! The receiver buffers seconds of a stream it treats as a file; `drain`
//! plays it slightly fast to bring the picture back toward real time.

mod drain;

use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;

use serde_json::Value;

use nd_core::capture::{CaptureSource, MediaPlayback};
use nd_core::media::FilePlaybackControl;
use nd_core::pipeline::{self, PipelineGuard, StreamConfig, TS_HTTP_SINK_NAME};
use nd_core::sink::{SinkState, SinkStatus};
use nd_core::stream_server::{CAST_MEDIA, StreamServer};
use nd_core::{NdError, Result};

use crate::cast::{CastChannel, CastEvent, DEFAULT_MEDIA_RECEIVER, Held, LaunchedApp, NS_MEDIA};
use crate::media::{active_status, idle_reason};
use drain::{BufferDrain, LAG_PROBE_INTERVAL};

/// How long to wait for the receiver to open the `GET` after the `LOAD`.
const FIRST_CLIENT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the receiver may take to play what it still holds of a file that
/// ended.
const PLAY_OUT_LIMIT: Duration = Duration::from_secs(15);

/// A handle for ending a running session.
#[derive(Clone, Debug)]
pub struct SessionHandle {
    cancel: tokio::sync::watch::Sender<bool>,
}

impl SessionHandle {
    /// Requests that the session end.
    pub fn stop(&self) {
        let _ = self.cancel.send(true);
    }
}

/// Runs a cast session from a screen capture or a file played in its place.
///
/// `status` receives the transitions for the UI to follow. The `CaptureSource`
/// is kept alive to the end: the PipeWire descriptor is used by the pipeline
/// for the whole session.
///
/// # Errors
///
/// Those of [`run_with_video`].
pub async fn run(
    receiver_ip: IpAddr,
    // The control port the receiver announced over mDNS.
    receiver_port: u16,
    // The discovery identity its device key is remembered under.
    receiver: &str,
    source: CaptureSource,
    status: &SinkStatus,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let video = source.video_source();
    let size = source.size_or((1920, 1080));
    let result = run_with_video(
        receiver_ip,
        receiver_port,
        receiver,
        video,
        source.media.as_ref(),
        size,
        status,
        cancel,
    )
    .await;
    drop(source);
    result
}

/// Runs a session from an arbitrary video source.
///
/// Kept apart from [`run`] so a test pattern can be streamed during field
/// testing without opening the screen capture dialog. `media` is the file
/// `video` plays: its sound goes out, and its control takes the pipeline.
///
/// # Errors
///
/// The stream server cannot be bound, no encoder works, the receiver cannot be
/// reached or refuses the stream, or the pipeline fails. Ending through
/// `cancel` is not an error.
#[expect(
    clippy::too_many_arguments,
    reason = "the session's own inputs, passed through once"
)]
pub async fn run_with_video(
    receiver_ip: IpAddr,
    receiver_port: u16,
    receiver: &str,
    video: pipeline::VideoSource,
    media: Option<&MediaPlayback>,
    size: (u32, u32),
    status: &SinkStatus,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    status.set(SinkState::Connecting);

    // Silence Wi-Fi Direct scanning for as long as this lasts (see `nd_core::radio`).
    let _radio = nd_core::radio::quiet();

    let server = StreamServer::bind(receiver_ip, CAST_MEDIA).await?;
    let audio = media.map_or_else(pipeline::AudioSource::detect, MediaPlayback::audio_source);
    let cfg = stream_config(size, audio).await?;
    let control = SocketAddr::new(receiver_ip, receiver_port);
    show_link(status, &cfg, control, false);
    let mut stream = TsPipeline::build(&cfg, &video)?;
    if !prepare_file(media, stream.guard.pipeline(), &mut cancel).await? {
        return Ok(());
    }
    stream.control = media.and_then(|media| media.control.clone());

    status.set(SinkState::WaitSocket);
    let Some((channel, app)) =
        CastChannel::open_app(control, receiver, DEFAULT_MEDIA_RECEIVER, &mut cancel).await?
    else {
        return Ok(());
    };
    let result = if *cancel.borrow() {
        Ok(Held::Ours)
    } else {
        // A file has no real time to be brought back to, and its pause would
        // read as a delay.
        let mut drain = media.is_none().then(BufferDrain::new);
        let outcome = serve_receiver(
            &channel,
            &app,
            &server,
            &mut stream,
            drain.as_mut(),
            status,
            cancel,
        )
        .await;
        if let Some(drain) = drain {
            drain.log_summary();
        }
        outcome
    };
    // The app on the TV is stopped before the pipeline goes down, so the
    // receiver is not left showing a media error.
    let result = channel.finish_app(&app, result).await;
    drop(stream);
    result
}

/// Tells the interface what is sent, and where: the control address, which it
/// measures the link against.
pub(crate) fn show_link(
    status: &SinkStatus,
    cfg: &StreamConfig,
    control: SocketAddr,
    without_sound: bool,
) {
    status.set_link(nd_core::sink::StreamLink {
        width: cfg.width,
        height: cfg.height,
        fps: cfg.fps,
        endpoint: Some(control),
        receivers: None,
        without_sound,
    });
}

/// Hands the pipeline of a played file to its control, through which it
/// answers position, pause and seek, and starts it where the player left it.
/// False when cancelled.
pub(crate) async fn prepare_file(
    media: Option<&MediaPlayback>,
    gst_pipeline: &gst::Pipeline,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<bool> {
    let Some(media) = media else { return Ok(true) };
    let Some(control) = &media.control else {
        return Ok(true);
    };
    control
        .attach_and_prepare(gst_pipeline, media.start, cancel)
        .await
}

/// The mode to encode: the capture shrunk to fit the preferred ceiling with
/// its aspect ratio kept, and an encoder proven to start at that mode.
async fn stream_config(size: (u32, u32), audio: pipeline::AudioSource) -> Result<StreamConfig> {
    // Fitting avoids sending 1920x1200 to a 1080p panel, which would rescale
    // it, and avoids stretching the picture.
    let (width, height) = StreamConfig::fit_within(
        size,
        StreamConfig::preferred_or(pipeline::CHROMECAST_MAX_RESOLUTION),
    );
    if (width, height) != size {
        tracing::info!(
            source = format!("{}x{}", size.0, size.1),
            sent = format!("{width}x{height}"),
            "resolution adjusted for the receiver"
        );
    }
    let mut cfg = StreamConfig {
        width,
        height,
        // The Default Media Receiver has no OFFER/ANSWER to negotiate a rate
        // against, so this path stays at a compatibility ceiling.
        fps: StreamConfig::capped_fps(30),
        audio,
        ..Default::default()
    };
    cfg.encoder = pipeline::working_encoder(
        pipeline::GpuDriver::detect(),
        pipeline::Acceleration::preferred(),
        cfg,
    )
    .await?;
    Ok(cfg)
}

/// The MPEG-TS pipeline, in `Ready` until the receiver connects, and taken to
/// `Null` when dropped.
struct TsPipeline {
    guard: PipelineGuard,
    sink: gst::Element,
    events: pipeline::PipelineEvents,
    /// The player's hold on the file it plays, if one.
    control: Option<FilePlaybackControl>,
}

impl TsPipeline {
    fn build(cfg: &StreamConfig, video: &pipeline::VideoSource) -> Result<Self> {
        // Nothing was promised to this receiver, which reads the resolution
        // out of the stream, so encode what was captured rather than the
        // portal's compositor-space guess about it. See `VideoTarget`.
        let ceiling = StreamConfig::preferred_or(pipeline::CHROMECAST_MAX_RESOLUTION);
        let desc = pipeline::ts_http_pipeline_description(
            cfg,
            video,
            pipeline::VideoTarget::UpTo(ceiling),
            None,
        );
        let (built, events) = pipeline::build_pipeline(&desc, cfg.latency_ms())?;
        let guard = PipelineGuard::new(built);
        let sink = guard
            .pipeline()
            .by_name(TS_HTTP_SINK_NAME)
            .ok_or_else(|| NdError::Gst(format!("element {TS_HTTP_SINK_NAME} not found")))?;
        Ok(Self {
            guard,
            sink,
            events,
            control: None,
        })
    }
}

/// LOADs the stream URL and serves the receiver until the session ends.
///
/// The pipeline goes to `Playing` only when the receiver opens the `GET`:
/// started earlier, the encoder runs into the void and burns the first key
/// frame.
async fn serve_receiver(
    channel: &CastChannel,
    app: &LaunchedApp,
    server: &StreamServer,
    stream: &mut TsPipeline,
    drain: Option<&mut BufferDrain>,
    status: &SinkStatus,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<Held> {
    let Some(mut media) = LoadedStream::load(channel, app, server.url()).await? else {
        return Ok(Held::Another);
    };
    tracing::info!("LOAD sent; waiting for the receiver to fetch the stream");
    status.set(SinkState::WaitStreaming);

    // When the receiver opened the connection: the stream's zero from its
    // point of view, and what its delay is measured from.
    let started_at = OnceLock::new();
    let playing = stream.guard.pipeline().clone();
    let serve = server.serve(
        stream.sink.clone(),
        || {
            let _ = started_at.set(Instant::now());
            status.set(SinkState::Streaming);
            playing
                .set_state(gst::State::Playing)
                .map(|_| ())
                .map_err(|e| NdError::Gst(e.to_string()))
        },
        cancel.clone(),
    );

    let followed = tokio::select! {
        result = serve => result.map(|()| Some(Held::Ours)),
        followed = follow_stream(channel, app, &mut stream.events, stream.control.as_ref(), &mut media, drain, &started_at) => {
            followed
        }
        () = first_client_missing(&started_at) => Err(NdError::Protocol(format!(
            "the receiver did not fetch the stream within {}s: the receiver app may have been \
             closed on the TV",
            FIRST_CLIENT_TIMEOUT.as_secs()
        ))),
        _ = cancel.changed() => Ok(Some(Held::Ours)),
    }?;
    if let Some(held) = followed {
        return Ok(held);
    }
    let let_go = tokio::select! {
        let_go = play_out(channel, app, server, &stream.sink, &mut media) => let_go,
        _ = cancel.changed() => return Ok(Held::Ours),
    };
    if let_go.is_some()
        && let Some(control) = &stream.control
    {
        control.cut_short();
    }
    Ok(let_go.unwrap_or(Held::Ours))
}

/// Ends once [`FIRST_CLIENT_TIMEOUT`] passes with the stream not `started`: a
/// receiver that ignores the LOAD would leave the session hanging.
async fn first_client_missing(started: &OnceLock<Instant>) {
    tokio::time::sleep(FIRST_CLIENT_TIMEOUT).await;
    if started.get().is_some() {
        std::future::pending::<()>().await;
    }
}

/// How often a stream said to play is checked for having been fetched.
const FETCH_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Follows the receiver and the pipeline until one of them ends the session.
/// `None` when a file was sent to its end, which the receiver still plays out.
async fn follow_stream(
    channel: &CastChannel,
    app: &LaunchedApp,
    events: &mut pipeline::PipelineEvents,
    mut control: Option<&FilePlaybackControl>,
    media: &mut LoadedStream,
    mut drain: Option<&mut BufferDrain>,
    started: &OnceLock<Instant>,
) -> Result<Option<Held>> {
    // The receiver only sends `MEDIA_STATUS` on a state change; following the
    // delay continuously means asking.
    let mut probe = tokio::time::interval(LAG_PROBE_INTERVAL);
    probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    probe.tick().await;

    loop {
        tokio::select! {
            ended = pipeline_end(events) => {
                return ended.map(|()| drain.is_some().then_some(Held::Ours));
            }
            event = channel.next_event() => {
                media.plays |= event.as_ref().and_then(player_state) == Some("PLAYING");
                if let Some(outcome) = receiver_event(event, app, media, drain.as_deref_mut()) {
                    return outcome.map(Some);
                }
            }
            () = tokio::time::sleep(FETCH_POLL_INTERVAL), if media.plays && control.is_some() => {
                if started.get().is_some() && let Some(control) = control.take() {
                    control.release_hold().await?;
                }
            }
            _ = probe.tick(), if drain.is_some() => {
                if let (Some(drain), Some(started)) = (drain.as_deref_mut(), started.get()) {
                    drain.probe(channel, app, *started).await;
                }
            }
        }
    }
}

/// Waits for the pipeline to fail or reach its end.
pub(crate) async fn pipeline_end(events: &mut pipeline::PipelineEvents) -> Result<()> {
    match futures::StreamExt::next(events).await {
        Some(pipeline::PipelineEvent::Error {
            message,
            debug: details,
        }) => {
            tracing::error!(error = %message, %details, "the Chromecast pipeline failed");
            Err(NdError::Gst(message))
        }
        Some(pipeline::PipelineEvent::Eos) => Ok(()),
        None => Err(NdError::Gst(
            "the Chromecast pipeline event stream closed".into(),
        )),
    }
}

/// Our stream as the receiver loaded it.
struct LoadedStream {
    url: String,
    /// Not every receiver names it in its answer to a live LOAD: it is then
    /// taken from the first status that names the URL.
    session_id: Option<i64>,
    /// It has said that it plays, even before it fetched the stream.
    plays: bool,
}

impl LoadedStream {
    /// LOADs `url`. `None` when another sender took the receiver meanwhile.
    async fn load(channel: &CastChannel, app: &LaunchedApp, url: String) -> Result<Option<Self>> {
        let loaded = channel
            .load_media(app, &url, CAST_MEDIA.content_type)
            .await?;
        Ok(loaded.map(|loaded| Self {
            url,
            session_id: loaded
                .pointer("/status/0/mediaSessionId")
                .and_then(Value::as_i64),
            plays: loaded.pointer("/status/0/playerState") == Some(&"PLAYING".into()),
        }))
    }

    /// How the session ends once `payload` says the receiver dropped our
    /// stream: stopped there, replaced by another sender's, or failed.
    fn dropped(&mut self, payload: &Value) -> Option<Result<Held>> {
        let named = || {
            let entries = payload.get("status")?.as_array()?;
            let ours = |entry: &&Value| {
                entry.pointer("/media/contentId").and_then(Value::as_str) == Some(&self.url)
            };
            entries.iter().find(ours)?.get("mediaSessionId")?.as_i64()
        };
        self.session_id = self.session_id.or_else(named);
        let ours = self
            .session_id
            .and_then(|id| active_status(payload, id, &self.url));
        match ours.and_then(idle_reason) {
            Some("INTERRUPTED") => return Some(Ok(Held::Another)),
            Some("CANCELLED") => return Some(Ok(Held::Ours)),
            _ => {}
        }
        // A receiver need not say whose failure it reports.
        let unnamed = || {
            let entry = payload.pointer("/status/0")?;
            let another = entry
                .pointer("/media/contentId")
                .and_then(Value::as_str)
                .is_some_and(|id| id != self.url);
            let named = self.session_id.is_some() && entry.get("mediaSessionId").is_some();
            (!named && !another).then_some(entry)
        };
        if ours.or_else(unnamed).and_then(idle_reason) == Some("ERROR") {
            tracing::error!("the receiver stopped with a media error");
            return Some(Err(NdError::Protocol(
                "the receiver stopped playback with a media error".into(),
            )));
        }
        None
    }
}

/// Waits until the receiver has played what it still held when the file ended:
/// a STOP sent at once would cut it. `Some` when it let go of the file first,
/// with whose item it holds. A failure it reports is only logged: the whole file
/// was sent, and its last seconds are all that can be missing.
async fn play_out(
    channel: &CastChannel,
    app: &LaunchedApp,
    server: &StreamServer,
    sink: &gst::Element,
    media: &mut LoadedStream,
) -> Option<Held> {
    let played = async {
        server.finish(sink).await;
        while let Some(event) = channel.next_event().await {
            if event.namespace == NS_MEDIA
                && let Some(Ok(held)) = media.dropped(&event.payload)
            {
                return Some(held);
            }
            if event.closes(app) {
                return Some(Held::Ours);
            }
            if player_state(&event) == Some("IDLE") {
                break;
            }
        }
        None
    };
    tokio::time::timeout(PLAY_OUT_LIMIT, played)
        .await
        .unwrap_or_else(|_| {
            tracing::debug!("the receiver did not say it had finished the file");
            None
        })
}

/// What the receiver says its player is doing.
fn player_state(event: &CastEvent) -> Option<&str> {
    let state = event.payload.pointer("/status/0/playerState")?;
    (event.namespace == NS_MEDIA).then(|| state.as_str())?
}

/// What a message from the receiver means for the session: `Some` ends it.
///
/// A receiver that refuses the media says so here and keeps the connection
/// open, parked on its home screen.
fn receiver_event(
    event: Option<CastEvent>,
    app: &LaunchedApp,
    media: &mut LoadedStream,
    drain: Option<&mut BufferDrain>,
) -> Option<Result<Held>> {
    let Some(event) = event else {
        return Some(Err(NdError::Protocol(
            "the receiver closed the control channel".into(),
        )));
    };
    if event.closes(app) {
        return Some(Ok(Held::Ours));
    }
    if event.source_id != app.transport_id || event.namespace != NS_MEDIA {
        return None;
    }
    if let Some(drain) = drain {
        drain.observe(&event.payload);
    }
    if let Some(outcome) = media.dropped(&event.payload) {
        return Some(outcome);
    }
    media_error(&event).map(|err| Err(NdError::Protocol(err)))
}

/// Turns a receiver message into an error when it signals the media was
/// refused.
///
/// The Default Media Receiver does not close the connection when it cannot
/// play something: it answers `LOAD_FAILED`, or reports the stream it dropped
/// ([`LoadedStream::dropped`]). An `INVALID_REQUEST` here is a late answer to
/// another command: the LOAD waits for its own. Without interpreting that, the
/// app would say "streaming" to a TV sitting on its home screen.
fn media_error(event: &CastEvent) -> Option<String> {
    let kind = event.payload.get("type").and_then(Value::as_str)?;
    match kind {
        "LOAD_FAILED" | "LOAD_CANCELLED" | "ERROR" => {
            let detail = event
                .payload
                .get("reason")
                .or_else(|| event.payload.get("detailedErrorCode"))
                .map(|v| v.to_string())
                .unwrap_or_else(|| "no detail".into());
            tracing::error!(%kind, %detail, "the receiver refused the media");
            Some(format!(
                "the receiver refused the media ({kind}: {detail}) — the container or \
                 the codec is not accepted by this device"
            ))
        }
        other => {
            tracing::debug!(kind = %other, "receiver event");
            None
        }
    }
}

/// Creates a session's cancellation pair.
pub fn cancellation() -> (SessionHandle, tokio::sync::watch::Receiver<bool>) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    (SessionHandle { cancel: tx }, rx)
}

#[cfg(test)]
pub(crate) mod tests;
