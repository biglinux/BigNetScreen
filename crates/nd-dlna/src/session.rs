//! Running one transmission to a DLNA renderer, in this order:
//!
//! 1. the stream server listens;
//! 2. the pipeline reaches `Ready`: in `Null`, `multisocketsink` refuses `add`
//!    with only a warning and the renderer gets zero bytes;
//! 3. the server accepts while `Stop`, `SetAVTransportURI` and `Play` are sent,
//!    because a Panasonic fetches the URL from inside `SetAVTransportURI`;
//! 4. the renderer opens the `GET` and its socket goes to the sink.
//!
//! A screen's pipeline plays before step 3, so the first connection finds a key
//! frame (`start_picture`); a file's only at step 4, or its opening would play
//! to nobody.

use std::net::IpAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::{Fuse, FusedFuture, FutureExt};
use futures::stream::StreamExt;
use gst::prelude::*;
use gstreamer as gst;
use tokio::time::{Instant, Interval, MissedTickBehavior};

use nd_core::capture::CaptureSource;
use nd_core::media::FilePlaybackControl;
use nd_core::pipeline::{self, PipelineGuard, StreamConfig, TS_HTTP_SINK_NAME};
use nd_core::sink::{SinkState, SinkStatus, StreamLink};
use nd_core::stream_server::{DLNA_FILE_MEDIA, DLNA_MEDIA, StreamServer};
use nd_core::{NdError, Result};

use crate::avtransport::{self, TransportState};
use crate::upnp::Service;

/// How long the renderer gets to open the `GET` after `Play`: a television that
/// was showing something else has to switch input and start its media player
/// first.
const FIRST_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the renderer is asked whether it is still playing.
const STATE_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Consecutive idle answers before the session is called over. Some firmware
/// briefly reports `STOPPED` between loading and playing.
const IDLE_POLLS_BEFORE_ENDING: u32 = 2;
/// A connection held this long means the renderer got past its start. A
/// Panasonic opens two short probes, a connection of about four seconds and
/// then the one it plays from, and can give up two seconds into either of the
/// last two.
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
/// How often its start is judged.
const START_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SIZE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a screen may take to deliver its first frame before the
/// renderer is handed the stream anyway.
const PICTURE_START_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the renderer may take to show what it still holds of a file that
/// ended, and how often it is asked. Measured sets hold up to six seconds.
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
    let transmission = Transmission::new(&server, &gst_pipeline, control, status)?;
    let playback = source
        .media
        .as_ref()
        .and_then(|media| media.control.as_ref());
    let outcome = Box::pin(transmission.run(&mut events, &mut cancel, playback, cfg)).await;

    // Told after an error too: a renderer left with a URL that stopped
    // answering shows a frozen frame or an error until somebody picks up the
    // remote.
    if let Err(err) = avtransport::stop(control).await {
        tracing::warn!(%err, "the renderer did not confirm the transmission ended");
    }
    drop(guard);
    outcome
}

/// The frame, frame rate, sound and encoder `source` is sent with.
async fn encoding(source: &CaptureSource) -> Result<StreamConfig> {
    // A portal's size is in compositor coordinates, so the scaler negotiates
    // from the capture up to the person's preference. A file comes with the
    // frame it is to be sent in (see `nd_core::media::tv_frame`).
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
    // The padding keeps the renderer's byte-counted prebuffer short; see
    // `ts_http_pipeline_description`.
    let mux_bitrate = cfg.scaled_bitrate_kbps().saturating_mul(1_000);
    pipeline::ts_http_pipeline_description(cfg, &source.video_source(), target, Some(mux_bitrate))
}

/// What the parts of a transmission that run side by side tell each other.
struct Flags {
    /// The renderer has read the stream, which sets the pipeline going.
    started: AtomicBool,
    /// The file is paused, by the app or from the renderer's remote.
    paused: AtomicBool,
    /// The app resumed the file since the renderer's state was last asked, so
    /// the next answer, or one in flight, may still tell of the pause.
    resumed: AtomicBool,
    /// The renderer is being handed the stream, or told to pause or play, so
    /// what it says of its state meanwhile counts for nothing.
    commanding: AtomicBool,
}

/// One stream on its way to one renderer.
struct Transmission<'a> {
    server: &'a StreamServer,
    sink: gst::Element,
    pipeline: &'a gst::Pipeline,
    control: &'a Service,
    status: &'a SinkStatus,
    flags: Flags,
}

impl<'a> Transmission<'a> {
    fn new(
        server: &'a StreamServer,
        pipeline: &'a gst::Pipeline,
        control: &'a Service,
        status: &'a SinkStatus,
    ) -> Result<Self> {
        let sink = pipeline
            .by_name(TS_HTTP_SINK_NAME)
            .ok_or_else(|| NdError::Gst(format!("element {TS_HTTP_SINK_NAME} not found")))?;
        Ok(Self {
            server,
            sink,
            pipeline,
            control,
            status,
            flags: Flags {
                started: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                resumed: AtomicBool::new(false),
                commanding: AtomicBool::new(true),
            },
        })
    }

    /// A player pauses a file, and the renderer may too; a screen is never
    /// paused.
    fn is_file(&self) -> bool {
        self.server.media() == DLNA_FILE_MEDIA
    }

    /// Hands the renderer the URL and serves it until the session is over. Both
    /// at once, since a Panasonic fetches the URL from inside
    /// `SetAVTransportURI`, which times out while nobody accepts.
    async fn run(
        &self,
        events: &mut pipeline::PipelineEvents,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
        mut playback: Option<&FilePlaybackControl>,
        cfg: StreamConfig,
    ) -> Result<()> {
        // A file waits for the first read, or its opening would play to nobody.
        if !self.is_file() && !start_picture(self.pipeline, cancel).await? {
            return Ok(());
        }
        let mut serving = pin!(self.serve(cancel.clone()));
        let mut read_in_time = pin!(self.read_in_time().fuse());
        let mut sizing = pin!(self.adopt_negotiated_size(cfg).fuse());
        let mut renderer_done = pin!(self.until_renderer_stops(STATE_POLL_INTERVAL));
        let mut handing_over = pin!(self.hand_over(0).fuse());
        // Beside the server too: a resume may hand the URL over again.
        let mut telling = pin!(Fuse::terminated());

        let mut start = Start::new();
        let mut start_watch = every(START_POLL_INTERVAL);
        let mut pause_watch = every(PAUSE_POLL_INTERVAL);
        loop {
            let handed_over = handing_over.is_terminated();
            tokio::select! {
                result = &mut serving => return result,
                result = &mut read_in_time => result?,
                () = &mut sizing => {}

                // The viewer pressed stop on the remote, or switched the set
                // off: a normal end. Always polled: a request left halfway
                // would keep a set that serves one connection at a time from
                // the next command.
                () = &mut renderer_done => return Ok(()),

                renderer_plays = &mut handing_over => self.handed_over(renderer_plays?, &mut start),

                // The same stream, handed over again, usually survives. Not
                // while the renderer is being told to pause or play: that may
                // hand the stream over itself.
                _ = start_watch.tick(), if handed_over
                    && !start.settled
                    && !self.flags.paused.load(Ordering::SeqCst)
                    && telling.is_terminated() =>
                {
                    if start.was_given_up(self.server) {
                        tracing::warn!(
                            attempts = start.attempts,
                            "the renderer left the stream before the picture started"
                        );
                        self.flags.commanding.store(true, Ordering::SeqCst);
                        handing_over.set(self.hand_over(start.attempts).fuse());
                    }
                }

                result = &mut telling => {
                    self.flags.commanding.store(false, Ordering::SeqCst);
                    start.handed_at = Instant::now();
                    log_unfollowed(result);
                }

                _ = pause_watch.tick(), if handed_over && self.is_file() => {
                    if !self.flags.started.load(Ordering::SeqCst) || !telling.is_terminated() {
                        continue;
                    }
                    if let Some(playback) = playback.take() {
                        playback.release_hold().await?;
                    }
                    if let Some(paused) = self.pause_to_tell(&mut start) {
                        telling.set(self.follow_pause(paused).fuse());
                    }
                }

                event = events.next() => match event {
                    Some(pipeline::PipelineEvent::Error { message, debug: details }) => {
                        tracing::error!(error = %message, %details, "the DLNA pipeline failed");
                        return Err(NdError::Gst(message));
                    }
                    Some(pipeline::PipelineEvent::Eos) => break,
                    None => return Err(NdError::Gst("the DLNA pipeline event stream closed".into())),
                },
            }
        }

        // A file can end before the hand-over that lets its pause in.
        if let Some(playback) = playback {
            playback.release_hold().await?;
        }
        let told_to_play = async {
            if !handing_over.is_terminated() {
                handing_over.await?;
            }
            if !telling.is_terminated() {
                log_unfollowed(telling.await);
            }
            Ok(())
        };
        tokio::select! {
            () = self.play_out(told_to_play) => {}
            _ = cancel.changed() => {}
        }
        Ok(())
    }

    /// Serves the stream; the first client sets the pipeline going.
    async fn serve(&self, cancel: tokio::sync::watch::Receiver<bool>) -> Result<()> {
        let play = || {
            self.flags.started.store(true, Ordering::SeqCst);
            // The renderer is reading, so the picture is on the television.
            self.status.set(SinkState::Streaming);
            self.pipeline
                .set_state(gst::State::Playing)
                .map(|_| ())
                .map_err(|e| NdError::Gst(e.to_string()))
        };
        self.server.serve(self.sink.clone(), play, cancel).await
    }

    /// Fails once [`FIRST_CLIENT_TIMEOUT`] passes with the stream unread.
    async fn read_in_time(&self) -> Result<()> {
        tokio::time::sleep(FIRST_CLIENT_TIMEOUT).await;
        if self.flags.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        Err(NdError::Protocol(format!(
            "the renderer never fetched the stream within {}s",
            FIRST_CLIENT_TIMEOUT.as_secs()
        )))
    }

    /// Tells the renderer to play the stream, which it gave up on `attempts`
    /// times; an error once those are [`START_ATTEMPTS`]. `false` if it did not
    /// give up: it was paused from its remote, which only its state tells apart,
    /// or is back by the time it says its state.
    async fn hand_over(&self, attempts: u32) -> Result<bool> {
        if attempts > 0 {
            let state = avtransport::transport_state(self.control).await;
            if matches!(state, Ok(TransportState::Paused)) || self.server.abandoned_for().is_none()
            {
                return Ok(false);
            }
        }
        if attempts == START_ATTEMPTS {
            return Err(NdError::Protocol(format!(
                "the renderer gave up on the stream {START_ATTEMPTS} times before the picture started"
            )));
        }
        // A renderer already showing something may refuse a new URI. A failure
        // here usually means there was nothing to stop.
        if let Err(err) = avtransport::stop(self.control).await {
            tracing::debug!(%err, "the renderer had nothing to stop, or would not");
        }
        self.set_uri_and_play().await?;
        Ok(true)
    }

    fn handed_over(&self, renderer_plays: bool, start: &mut Start) {
        self.flags.commanding.store(false, Ordering::SeqCst);
        start.handed_at = Instant::now();
        if !renderer_plays {
            return;
        }
        start.attempts += 1;
        if !self.flags.started.load(Ordering::SeqCst) {
            self.status.set(SinkState::WaitStreaming);
        }
        tracing::info!("Play accepted by the renderer");
    }

    async fn set_uri_and_play(&self) -> Result<()> {
        let url = self.server.url();
        avtransport::set_uri(self.control, &url, ITEM_TITLE, self.server.media()).await?;
        avtransport::play(self.control).await
    }

    /// The file's pause (`true`) or resume the renderer has yet to hear of.
    fn pause_to_tell(&self, start: &mut Start) -> Option<bool> {
        let paused = heading_for_pause(self.pipeline);
        // The renderer may close its connection to a paused file.
        if paused {
            start.handed_at = Instant::now();
        }
        if paused == self.flags.paused.swap(paused, Ordering::SeqCst) {
            return None;
        }
        if !paused {
            self.flags.resumed.store(true, Ordering::SeqCst);
        }
        self.flags.commanding.store(true, Ordering::SeqCst);
        Some(paused)
    }

    /// Passes the file's pause or resume on to the renderer, which would give up
    /// on a stream gone silent.
    async fn follow_pause(&self, paused: bool) -> Result<()> {
        if paused {
            return avtransport::pause(self.control).await;
        }
        match avtransport::play(self.control).await {
            // Some give up during a long pause all the same: gmediarender's HTTP
            // source times out after 15 s, retries with a Range this live stream
            // cannot honor, then refuses Play. Handed the URL again, it fetches
            // afresh from the file's current position.
            Err(NdError::Protocol(_)) => self.set_uri_and_play().await,
            answered_or_unreached => answered_or_unreached,
        }
    }

    /// Once the renderer reads and the caps are negotiated, rates the encoder
    /// and multiplex for the real picture size and publishes it. Some
    /// televisions fetch only after a slow handshake.
    async fn adopt_negotiated_size(&self, mut cfg: StreamConfig) {
        let mut ticker = every(SIZE_POLL_INTERVAL);
        let (width, height) = loop {
            ticker.tick().await;
            if self.flags.started.load(Ordering::SeqCst)
                && let Some(size) = pipeline::negotiated_video_size(self.pipeline)
            {
                break size;
            }
        };
        (cfg.width, cfg.height) = (width, height);
        let kbps = cfg.scaled_bitrate_kbps();
        if pipeline::set_encoder_bitrate(self.pipeline, cfg.encoder, kbps)
            && let Some(mux) = self.pipeline.by_name(pipeline::MUX_NAME)
        {
            let mux_bitrate = u64::from(kbps) * 1_000;
            mux.set_property("bitrate", mux_bitrate);
            self.sink
                .set_property("units-max", pipeline::dlna_backlog_bytes(mux_bitrate));
        }
        self.status.set_link(StreamLink {
            width,
            height,
            fps: cfg.fps,
            endpoint: Some(self.control.endpoint.addr),
            receivers: None,
            without_sound: false,
        });
        let delivered = pipeline::delivered_capture_size(self.pipeline);
        tracing::info!(
            delivered = ?delivered.map(|(w, h)| format!("{w}x{h}")),
            encoding = format!("{width}x{height}"),
            rescaled = delivered.is_some_and(|d| d != (width, height)),
            "capture negotiated"
        );
    }

    /// Resolves when the renderer's own state says the session is over, since
    /// its connection can stay open long after a stop from the television's
    /// remote. A pause from there holds the file too, which would otherwise
    /// fill a connection nobody reads until the queue limit ended the session.
    async fn until_renderer_stops(&self, interval: Duration) {
        let mut ticker = every(interval);
        ticker.tick().await;

        let Flags {
            paused,
            resumed,
            commanding,
            ..
        } = &self.flags;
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
            let state = avtransport::transport_state(self.control).await;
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
                        paused.store(false, Ordering::SeqCst);
                        tracing::info!("the renderer resumed; resuming the file");
                        self.set_file_state(gst::State::Playing);
                    }
                }
                Ok(TransportState::Transitioning) => idle_polls = 0,
                // The pause the app asked for, or what is left of it.
                Ok(TransportState::Paused)
                    if paused.load(Ordering::SeqCst)
                        || just_resumed
                        || resumed.load(Ordering::SeqCst) =>
                {
                    idle_polls = 0;
                }
                Ok(TransportState::Paused) if self.is_file() && ever_played => {
                    idle_polls = 0;
                    paused_by_renderer = true;
                    paused.store(true, Ordering::SeqCst);
                    tracing::info!("the renderer paused; holding the file");
                    self.set_file_state(gst::State::Paused);
                }
                // Idle before it ever played means the television has not caught
                // up yet.
                Ok(TransportState::Idle | TransportState::Paused) if !ever_played => {}
                Ok(TransportState::Idle | TransportState::Paused) => {
                    idle_polls += 1;
                    if idle_polls >= IDLE_POLLS_BEFORE_ENDING {
                        tracing::info!("the renderer stopped playing; ending the transmission");
                        return;
                    }
                }
                // A renderer that stopped answering was switched off.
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

    fn set_file_state(&self, state: gst::State) {
        if let Err(err) = self.pipeline.set_state(state) {
            tracing::warn!(%err, ?state, "the file did not follow the renderer");
        }
    }

    /// Waits until the renderer has shown what it still held when the file
    /// ended, since a `Stop` sent at once would cut it. A clip can end before
    /// the renderer was `told_to_play`, and a pause does not count towards
    /// [`PLAY_OUT_LIMIT`].
    async fn play_out(&self, told_to_play: impl Future<Output = Result<()>>) {
        let flushed = AtomicBool::new(false);
        let flush = async {
            self.server.finish(&self.sink).await;
            flushed.store(true, Ordering::SeqCst);
            std::future::pending().await
        };
        let held = AtomicBool::new(self.flags.paused.load(Ordering::SeqCst));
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
            self.until_shown(&flushed, &held).await;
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
    async fn until_shown(&self, flushed: &AtomicBool, held: &AtomicBool) {
        let mut played = false;
        let mut idle_since = None;
        loop {
            tokio::time::sleep(PLAY_OUT_POLL_INTERVAL).await;
            // Before it plays, or while a connection it never reads is not
            // flushed, idle has to last longer than it may between loading
            // and playing.
            let whole = flushed.load(Ordering::SeqCst);
            let paused = heading_for_pause(self.pipeline);
            if paused != self.flags.paused.swap(paused, Ordering::SeqCst) {
                held.store(paused, Ordering::SeqCst);
                log_unfollowed(if paused {
                    avtransport::pause(self.control).await
                } else {
                    avtransport::play(self.control).await
                });
            }
            let state = avtransport::transport_state(self.control).await;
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
            let idle = idle_since.get_or_insert_with(Instant::now);
            if (whole && played) || idle.elapsed() >= STATE_POLL_INTERVAL {
                return;
            }
        }
    }
}

/// How the renderer is getting on with starting the stream.
struct Start {
    /// When it was last handed the stream, or left to hold or resume it.
    handed_at: Instant,
    /// How many times it was handed the stream.
    attempts: u32,
    settled: bool,
}

impl Start {
    fn new() -> Self {
        Self {
            handed_at: Instant::now(),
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

/// Starts a screen's pipeline and waits until its picture flows; `false` if the
/// session was cancelled meanwhile. A renderer's first connection lasts a few
/// tens of milliseconds, less than a capture's first frame takes (about 160 ms
/// for a new virtual screen), and one that finds no key frame there gives up.
async fn start_picture(
    pipeline: &gst::Pipeline,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<bool> {
    pipeline::play(pipeline).await?;
    let measured = pipeline::measured_video_size(pipeline);
    tokio::select! {
        _ = tokio::time::timeout(PICTURE_START_TIMEOUT, measured) => Ok(true),
        _ = cancel.changed() => Ok(false),
    }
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

fn log_unfollowed(told: Result<()>) {
    if let Err(err) = told {
        tracing::warn!(%err, "the renderer did not follow the pause");
    }
}

/// A timer whose first tick is due at once, and that keeps `period` between two
/// ticks however late one is taken.
fn every(period: Duration) -> Interval {
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker
}

#[cfg(test)]
mod tests;
