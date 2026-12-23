//! A hand-written RTSP/WFD (Miracast) source.
//!
//! Once the Wi-Fi Direct group forms, the sink (TV/projector) connects to
//! our RTSP server (port 7236). We, in the source role, drive the WFD
//! negotiation over a single TCP connection where both sides exchange
//! requests and responses:
//!
//! - M1 us→sink: `OPTIONS` (Require: org.wfa.wfd1.0)
//! - M2 sink→us: `OPTIONS` → we answer with the methods we support
//! - M3 us→sink: `GET_PARAMETER` asking for the capabilities
//! - M4 us→sink: `SET_PARAMETER` with the format chosen from the sink's
//!   capabilities and the presentation URL
//! - M5 us→sink: `SET_PARAMETER wfd_trigger_method: SETUP`
//! - M6/M7 sink→us: `SETUP`/`PLAY` → streaming begins
//! - M13 sink→us: `SET_PARAMETER wfd_idr_request` → we force a key frame
//! - M16 us→sink: an empty periodic `GET_PARAMETER` (keepalive)
//!
//! Capabilities and the mode chosen from them live in `capabilities`; the
//! byte-level framing in `message`.

mod capabilities;
mod message;

pub use capabilities::{
    MAX_SOURCE_SIZE, ResolutionTable, SinkCaps, WfdMode, mode_from_native, parse_video_formats,
};
use capabilities::{m4_video_formats, parse_caps};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;

use nd_core::pipeline::{self, StreamConfig, VideoSource, WfdTransport};
use nd_core::sink::{SinkState, SinkStatus, StreamLink};
use nd_core::{NdError, Result};

use message::{RtspMessage, read_message, send};

/// The WFD RTSP server's port, the one the firewall lease opens.
pub use nd_net::firewall::RTSP_PORT;

const WFD_URL: &str = "rtsp://localhost/wfd1.0";
const WFD_METHODS: &str =
    "org.wfa.wfd1.0, OPTIONS, GET_PARAMETER, SET_PARAMETER, SETUP, PLAY, TEARDOWN";

/// How long to go without hearing from the sink before calling the session dead.
const IDLE_TIMEOUT: Duration = Duration::from_secs(70);
/// The interval between the M16 keepalives we send (below the 60 s `timeout=`
/// we announce in SETUP).
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);
/// How long the whole negotiation gets to reach PLAY.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(30);
/// The window in which an encoder must prove it produces frames.
///
/// Short enough not to delay the picture noticeably, long enough for a
/// hardware encoder to initialise its driver.
const ENCODER_PROBE: Duration = Duration::from_millis(1200);
/// How long a file gets to show its first picture: one started far from a key
/// frame decodes everything from there on first.
const FIRST_PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// How soon after a forced key frame an M13 is answered without another.
///
/// A sink that keeps losing packets repeats its request before the key frame
/// it asked for has arrived, and each answer is the largest burst a session
/// sends. This bounds them to about three a second.
const MIN_KEY_FRAME_SPACING: Duration = Duration::from_millis(300);

/// What we are waiting for on each `CSeq` we sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Awaiting {
    Options,
    GetParameter,
    SetFormat,
    TriggerSetup,
    Keepalive,
}

/// What a request from the sink leads to, once answered.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Continue,
    /// PLAY: stream to the sink's RTP port.
    Stream(Format, u16),
    /// M13: the sink lost part of the picture and needs an IDR with SPS and
    /// PPS to recover (Miracast v2.3, 4.10.5).
    KeyFrame,
    /// TEARDOWN.
    End,
}

/// What M4 told the sink to expect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    mode: WfdMode,
    /// Off for a sink that plays no sound.
    sound: bool,
}

/// The source side of one RTSP connection: what we asked and what was agreed.
///
/// Protocol state only. The caller owns the socket, the timers and the
/// pipeline: every message it reads goes through [`Self::on_response`] or
/// [`Self::on_request`], and whatever those queue in `outbox` is sent, in
/// order, before the next read.
#[derive(Default)]
struct Negotiation {
    cseq: u32,
    pending: HashMap<u32, Awaiting>,
    outbox: Vec<String>,
    caps_requested: bool,
    format: Option<Format>,
    sink_rtp_port: u16,
    streaming: bool,
    /// When the last M13 was turned into [`Next::KeyFrame`].
    last_key_frame: Option<Instant>,
}

impl Negotiation {
    fn request(&mut self, awaiting: Awaiting, message: impl FnOnce(u32) -> String) {
        self.cseq += 1;
        self.pending.insert(self.cseq, awaiting);
        self.outbox.push(message(self.cseq));
    }

    /// M1, which opens the negotiation.
    fn begin(&mut self) {
        self.request(Awaiting::Options, |cseq| {
            format!("OPTIONS * RTSP/1.0\r\nCSeq: {cseq}\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
        });
    }

    /// M16. Fails while the previous one is unanswered: the sink is gone.
    fn keepalive(&mut self) -> Result<()> {
        if self.pending.values().any(|a| *a == Awaiting::Keepalive) {
            return Err(NdError::Protocol(
                "RTSP keepalive was not acknowledged".into(),
            ));
        }
        self.request(Awaiting::Keepalive, |cseq| {
            format!("GET_PARAMETER {WFD_URL} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: 1\r\n\r\n")
        });
        Ok(())
    }

    /// The request `response` answers, or `None` when it answers nothing we
    /// are waiting for. A refusal ends the session, except for a keepalive.
    fn answered(&mut self, response: &RtspMessage) -> Result<Option<Awaiting>> {
        let Some(awaiting) = self.pending.remove(&response.cseq()) else {
            tracing::debug!(cseq = response.cseq(), "response with no matching request");
            return Ok(None);
        };
        if response.is_success() {
            return Ok(Some(awaiting));
        }
        if awaiting == Awaiting::Keepalive {
            tracing::warn!(status = ?response.status(), "keepalive refused");
            return Ok(None);
        }
        Err(NdError::Protocol(format!(
            "the sink refused {awaiting:?}: {}",
            response.start_line
        )))
    }

    fn on_response(&mut self, response: &RtspMessage, cfg: &WfdCastConfig) -> Result<()> {
        match self.answered(response)? {
            Some(Awaiting::GetParameter) => {
                let format = self.choose_format(&parse_caps(&response.body), cfg)?;
                self.request(Awaiting::SetFormat, |cseq| set_parameter(cseq, &format));
            }
            Some(Awaiting::SetFormat) => self.request(Awaiting::TriggerSetup, |cseq| {
                set_parameter(cseq, "wfd_trigger_method: SETUP\r\n")
            }),
            Some(Awaiting::TriggerSetup) => tracing::debug!("waiting for the sink's SETUP"),
            Some(Awaiting::Options | Awaiting::Keepalive) | None => {}
        }
        Ok(())
    }

    /// Picks the mode from what the sink accepts and returns M4's body.
    fn choose_format(&mut self, caps: &SinkCaps, cfg: &WfdCastConfig) -> Result<String> {
        if caps.rtp_port != 0 {
            self.sink_rtp_port = caps.rtp_port;
        }
        let codecs = caps.audio_codecs.as_deref().unwrap_or("none");
        let sound = codecs != "none";
        // The pipeline sends AAC stereo at 48 kHz, bit 0 of the AAC modes.
        let aac = codecs.split(',').any(|codec| {
            let mut fields = codec.split_whitespace();
            fields.next() == Some("AAC")
                && fields
                    .next()
                    .and_then(|v| u32::from_str_radix(v, 16).ok())
                    .is_some_and(|bits| bits & 1 != 0)
        });
        if sound && !aac {
            return Err(NdError::Unsupported(
                "receiver does not support AAC stereo at 48 kHz".into(),
            ));
        }
        let fps = nd_core::settings::current().fps;
        let limit = StreamConfig::capped_by_preference(cfg.max_resolution);
        let mode = caps
            .preferred_mode(cfg.source_size, limit, fps)
            .ok_or_else(|| {
                NdError::Protocol(format!(
                    "receiver has no compatible video mode within {}x{} at {} FPS; choose a larger resolution or frame rate limit",
                    limit.0, limit.1, fps
                ))
            })?;
        tracing::info!(
            w = mode.width, h = mode.height, fps = mode.fps,
            table = ?mode.table, sink_formats = caps.video_formats.as_deref(),
            "video mode negotiated"
        );
        self.format = Some(Format { mode, sound });

        let audio = if sound {
            "wfd_audio_codecs: AAC 00000001 00\r\n"
        } else {
            ""
        };
        let url = format!("rtsp://{}:{RTSP_PORT}/wfd1.0/streamid=0", cfg.our_ip);
        Ok(format!(
            "wfd_video_formats: {}\r\n\
             {audio}\
             wfd_presentation_URL: {url} none\r\n\
             wfd_client_rtp_ports: RTP/AVP/UDP;unicast {} 0 mode=play\r\n\
             wfd_content_protection: none\r\n",
            m4_video_formats(&mode, caps.profile, caps.level),
            self.sink_rtp_port,
        ))
    }

    fn on_request(&mut self, request: &RtspMessage) -> Result<Next> {
        let cseq = request.cseq_str();
        match request.method() {
            Some("OPTIONS") => {
                self.outbox.push(format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: {WFD_METHODS}\r\n\r\n"
                ));
                // That was M2; M3 follows it, once.
                if !std::mem::replace(&mut self.caps_requested, true) {
                    self.request(Awaiting::GetParameter, m3_request);
                }
            }
            Some("SETUP") => {
                if let Some(port) = request
                    .headers
                    .get("transport")
                    .and_then(|t| parse_client_port(t))
                {
                    self.sink_rtp_port = port;
                }
                if self.sink_rtp_port == 0 || self.sink_rtp_port == u16::MAX {
                    return Err(NdError::Protocol(
                        "the sink reported no RTP port, neither in M3 nor in SETUP".into(),
                    ));
                }
                let (sink, local) = (self.sink_rtp_port, pipeline::LOCAL_RTP_PORT);
                self.outbox.push(format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 1;timeout=60\r\n\
                     Transport: RTP/AVP/UDP;unicast;client_port={sink}-{};server_port={local}-{};mode=play\r\n\r\n",
                    sink + 1,
                    local + 1
                ));
            }
            Some("PLAY") => {
                // `udpsink port=0` is accepted silently, and the picture
                // simply never appears.
                if self.sink_rtp_port == 0 || self.sink_rtp_port == u16::MAX {
                    return Err(NdError::Protocol(
                        "PLAY received with no negotiated RTP port".into(),
                    ));
                }
                let format = self.format.ok_or_else(|| {
                    NdError::Protocol("PLAY received before the format was negotiated".into())
                })?;
                self.outbox.push(format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 1\r\n\r\n"
                ));
                // PAUSE leaves the stream running, so a later PLAY has
                // nothing to start.
                if !std::mem::replace(&mut self.streaming, true) {
                    return Ok(Next::Stream(format, self.sink_rtp_port));
                }
            }
            Some("TEARDOWN") => {
                self.outbox
                    .push(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"));
                return Ok(Next::End);
            }
            Some("SET_PARAMETER")
                if request
                    .body
                    .lines()
                    .any(|line| line.trim() == "wfd_idr_request") =>
            {
                self.outbox
                    .push(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"));
                let now = Instant::now();
                if self
                    .last_key_frame
                    .is_some_and(|last| now.duration_since(last) < MIN_KEY_FRAME_SPACING)
                {
                    return Ok(Next::Continue);
                }
                self.last_key_frame = Some(now);
                return Ok(Next::KeyFrame);
            }
            // The sink's keepalive and any other method.
            _ => self
                .outbox
                .push(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n")),
        }
        Ok(Next::Continue)
    }
}

/// Sends what the negotiation queued, in order.
async fn flush(writer: &mut OwnedWriteHalf, outbox: &mut Vec<String>) -> Result<()> {
    for message in outbox.drain(..) {
        send(writer, &message).await?;
    }
    Ok(())
}

/// Performs the WFD M1–M3 handshake and returns the sink's advertised
/// capabilities.
///
/// Used by the diagnostic example; the full session is [`cast_to_sink`].
///
/// # Errors
///
/// [`NdError::Protocol`] when the sink does not finish in time or breaks the
/// handshake, and the connection's failures.
pub async fn negotiate_caps(stream: TcpStream) -> Result<SinkCaps> {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut session = Negotiation::default();
    session.begin();
    let deadline = tokio::time::Instant::now() + NEGOTIATION_TIMEOUT;
    loop {
        flush(&mut writer, &mut session.outbox).await?;
        let message = tokio::time::timeout_at(deadline, read_message(&mut reader))
            .await
            .map_err(|_| {
                NdError::Protocol("the sink did not finish the negotiation in time".into())
            })??;
        if !message.is_response() {
            session.on_request(&message)?;
        } else if session.answered(&message)? == Some(Awaiting::GetParameter) {
            return Ok(parse_caps(&message.body));
        }
    }
}

fn m3_request(cseq: u32) -> String {
    let query = "wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_client_rtp_ports\r\n";
    format!(
        "GET_PARAMETER {WFD_URL} RTSP/1.0\r\nCSeq: {cseq}\r\n\
         Content-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{query}",
        query.len()
    )
}

fn set_parameter(cseq: u32, body: &str) -> String {
    format!(
        "SET_PARAMETER {WFD_URL} RTSP/1.0\r\nCSeq: {cseq}\r\n\
         Content-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Parameters of the WFD cast session.
pub struct WfdCastConfig {
    /// The file being played, whose control and start the pipeline takes.
    pub media: Option<nd_core::capture::MediaPlayback>,
    /// Our IP on the P2P link (goes into `wfd_presentation_URL`).
    pub our_ip: IpAddr,
    /// The sink's IP (RTP destination).
    pub sink_ip: IpAddr,
    /// The video source (a real capture, a media file, or a test pattern).
    pub video: VideoSource,
    /// Where the sound comes from.
    ///
    /// Carried with the configuration rather than decided when the pipeline is
    /// built: a file brings its own sound, and mixing the computer's system
    /// audio over a film is not what anybody meant.
    pub audio: nd_core::pipeline::AudioSource,
    /// The captured screen's resolution (it sets the target aspect ratio).
    pub source_size: (u32, u32),
    /// A resolution cap (bounds the chosen mode; useful on weak machines).
    pub max_resolution: (u32, u32),
    /// Whether the Wi-Fi radio also serves another network (see
    /// [`WfdTransport::shared_radio`]).
    pub shared_radio: bool,
}

impl WfdCastConfig {
    /// The encoder is chosen once PLAY arrives, by trying the candidates
    /// (see `start_pipeline`).
    pub fn new(our_ip: IpAddr, sink_ip: IpAddr, video: VideoSource) -> Self {
        Self {
            media: None,
            our_ip,
            sink_ip,
            video,
            audio: nd_core::pipeline::AudioSource::detect(),
            source_size: (1920, 1080),
            max_resolution: (1920, 1080),
            shared_radio: false,
        }
    }

    /// Takes the sound from somewhere other than this computer's output.
    pub fn with_audio(mut self, audio: nd_core::pipeline::AudioSource) -> Self {
        self.audio = audio;
        self
    }

    /// Supplies the capture's real resolution, so the mode choice respects the
    /// user's screen aspect.
    pub fn with_source_size(mut self, size: (u32, u32)) -> Self {
        self.source_size = size;
        self
    }
}

/// Drives the entire WFD session (M1–M7) and, on PLAY, starts the MPEG-TS/RTP
/// streaming to the sink. Returns when the session ends.
///
/// `status` is reported from here because the resolution and frame rate are
/// settled inside this negotiation; the caller only knows what was asked for.
///
/// # Errors
///
/// [`NdError::Protocol`] when the sink stops answering or breaks the
/// negotiation, [`NdError::Gst`] when the pipeline fails, and the connection's
/// failures.
pub async fn cast_to_sink(
    stream: TcpStream,
    cfg: WfdCastConfig,
    status: &SinkStatus,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut session = Negotiation::default();
    session.begin();
    // Ending through an error, a TEARDOWN or the Stop button all have to take
    // the pipeline through `NULL` just the same.
    let mut playing: Option<pipeline::PipelineGuard> = None;
    let mut pipeline_events: Option<pipeline::PipelineEvents> = None;

    let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await; // the first tick completes at once

    let negotiation_deadline = tokio::time::Instant::now() + NEGOTIATION_TIMEOUT;
    let result = 'session: loop {
        if let Err(err) = flush(&mut writer, &mut session.outbox).await {
            break Err(err);
        }
        // One read future for the whole wait: dropping it on a keepalive tick
        // would lose whatever part of a message it had already consumed.
        let msg = {
            let incoming = tokio::time::timeout(IDLE_TIMEOUT, read_message(&mut reader));
            tokio::pin!(incoming);
            loop {
                tokio::select! {
                    incoming = &mut incoming => match incoming {
                        Ok(Ok(msg)) => break msg,
                        Ok(Err(err)) => break 'session Err(err),
                        Err(_) => break 'session Err(NdError::Protocol("RTSP receiver timed out".into())),
                    },
                    event = async {
                        match pipeline_events.as_mut() {
                            Some(events) => futures::StreamExt::next(events).await,
                            None => std::future::pending().await,
                        }
                    } => match event {
                        Some(pipeline::PipelineEvent::Eos) => break 'session Ok(()),
                        Some(pipeline::PipelineEvent::Error { message, .. }) => break 'session Err(NdError::Gst(message)),
                        None => pipeline_events = None,
                    },
                    _ = tokio::time::sleep_until(negotiation_deadline), if playing.is_none() => {
                        break 'session Err(NdError::Protocol("RTSP negotiation timed out".into()));
                    }
                    _ = keepalive.tick(), if playing.is_some() => {
                        let sent = match session.keepalive() {
                            Ok(()) => flush(&mut writer, &mut session.outbox).await,
                            Err(err) => Err(err),
                        };
                        if let Err(err) = sent {
                            break 'session Err(err);
                        }
                    }
                }
            }
        };

        let next = if msg.is_response() {
            session.on_response(&msg, &cfg).map(|()| Next::Continue)
        } else {
            session.on_request(&msg)
        };
        // The answer goes out first: TEARDOWN's before closing, PLAY's
        // before the encoder probe delays it.
        let next = match next {
            Ok(next) => flush(&mut writer, &mut session.outbox).await.map(|()| next),
            Err(err) => Err(err),
        };
        match next {
            Ok(Next::Continue) => {}
            Ok(Next::End) => break Ok(()),
            Ok(Next::KeyFrame) => {
                // Before PLAY there is no encoder, and its first frame is an IDR.
                if let Some(encoder) = playing
                    .as_ref()
                    .and_then(|guard| guard.pipeline().by_name(pipeline::ENCODER_NAME))
                {
                    encoder.send_event(pipeline::force_key_unit());
                }
            }
            Ok(Next::Stream(format, port)) => {
                tracing::info!(sink = %cfg.sink_ip, port, "PLAY — starting the stream");
                let monitored = match start_pipeline(&cfg, format, port, status).await {
                    Ok(monitored) => monitored,
                    Err(err) => break Err(err),
                };
                playing = Some(pipeline::PipelineGuard::new(monitored.pipeline));
                pipeline_events = Some(monitored.events);
                status.set(SinkState::Streaming);
            }
            Err(err) => break Err(err),
        }
    };

    drop(playing);
    // If the pipeline reported an error, it is more informative than the protocol's.
    if let Some(mut events) = pipeline_events
        && let Ok(pipeline::PipelineEvent::Error { message, .. }) = events.try_recv()
    {
        return Err(NdError::Gst(message));
    }

    result
}

/// Extracts the RTP port from SETUP's `Transport` header.
pub fn parse_client_port(transport: &str) -> Option<u16> {
    transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("client_port="))
        .and_then(|range| range.split('-').next())
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|port| *port != 0 && *port != u16::MAX)
}

/// Brings the streaming pipeline up, choosing the encoder from evidence.
///
/// Tries the candidates in order, hardware before software, and accepts the
/// first one that actually produces frames within [`ENCODER_PROBE`]. A static
/// driver blocklist would age: a driver that hangs while encoding in one
/// release works in the next.
async fn start_pipeline(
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
        control.attach(&monitored.pipeline);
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
        tokio::select! {
            biased;
            () = first_picture.notified() => {}
            event = futures::StreamExt::next(&mut monitored.events) => {
                return Err(NdError::Gst(match event {
                    Some(pipeline::PipelineEvent::Error { message, .. }) => message,
                    _ => "the file ended without a picture".into(),
                }));
            }
            () = tokio::time::sleep(FIRST_PICTURE_TIMEOUT) => {
                return Err(NdError::Gst("the file showed no picture in time".into()));
            }
        }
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
    startup_guard.disarm();
    Ok(monitored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_port_rejects_unusable_ports() {
        assert_eq!(
            parse_client_port("RTP/AVP/UDP;unicast;client_port=19000-19001"),
            Some(19000)
        );
        assert_eq!(
            parse_client_port("RTP/AVP/UDP;unicast;client_port=0-1"),
            None
        );
        assert_eq!(parse_client_port("RTP/AVP;client_port=65535"), None);
        assert_eq!(parse_client_port("RTP/AVP/UDP;unicast"), None);
    }

    fn message(start_line: &str, cseq: u32) -> RtspMessage {
        RtspMessage {
            start_line: start_line.into(),
            headers: HashMap::from([("cseq".to_string(), cseq.to_string())]),
            body: String::new(),
        }
    }

    const MODE: WfdMode = WfdMode {
        width: 1280,
        height: 720,
        fps: 60,
        interlaced: false,
        table: ResolutionTable::Cea,
        index: 6,
    };
    const FORMAT: Format = Format {
        mode: MODE,
        sound: true,
    };

    #[test]
    fn sink_without_sound_gets_the_picture() {
        let cfg = WfdCastConfig::new(
            [192, 0, 2, 1].into(),
            [192, 0, 2, 2].into(),
            VideoSource::Test,
        );
        let m4 = |codecs: &str| {
            let caps = parse_caps(&format!(
                "wfd_audio_codecs: {codecs}\r\n\
                 wfd_video_formats: 40 00 01 10 0001ffff 00000000 00000000 00 0000 0000 00 none none\r\n\
                 wfd_client_rtp_ports: RTP/AVP/UDP;unicast 19002 0 mode=play\r\n"
            ));
            let mut session = Negotiation::default();
            let body = session.choose_format(&caps, &cfg)?;
            Ok::<_, NdError>((body, session.format.unwrap().sound))
        };
        let (body, sound) = m4("none").unwrap();
        assert!(!sound && !body.contains("wfd_audio_codecs"), "{body}");
        let (body, sound) = m4("LPCM 00000003 00, AAC 00000001 00").unwrap();
        assert!(sound && body.contains("wfd_audio_codecs: AAC 00000001 00\r\n"));
        // A sink that plays sound, but none of ours, would show a silent picture.
        for refused in ["LPCM 00000003 00", "AAC 00000002 00"] {
            assert!(m4(refused).is_err(), "accepted {refused}");
        }
    }

    /// A sink that plays no sound negotiates, plays and gets a picture alone.
    #[tokio::test]
    async fn silent_sink_streams_picture_alone() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rtp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = rtp.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sink, source) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (mut sink, (source, _)) = (sink.unwrap(), source.unwrap());
        let status = SinkStatus::new();
        let cfg = WfdCastConfig {
            media: None,
            our_ip: address.ip(),
            sink_ip: address.ip(),
            video: VideoSource::Test,
            audio: pipeline::AudioSource::Silence,
            source_size: (1280, 720),
            max_resolution: (1280, 720),
            shared_radio: false,
        };
        let watching = async {
            let caps = format!(
                "wfd_video_formats: 40 00 01 10 000001e3 0f3fffff 00000fff 00 0000 0000 00 none none\r\n\
                 wfd_audio_codecs: none\r\n\
                 wfd_client_rtp_ports: RTP/AVP/UDP;unicast {port} 0 mode=play\r\n"
            );
            let mut heard = String::new();
            let mut hear = async |sink: &mut TcpStream, wanted: &str| {
                let mut chunk = [0; 4096];
                while !heard.contains(wanted) {
                    let read = sink.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "closed before {wanted}: {heard}");
                    heard.push_str(std::str::from_utf8(&chunk[..read]).unwrap());
                }
                heard.clear();
            };
            let ok = |cseq: u32, body: &str| {
                let length = body.len();
                format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: {length}\r\n\r\n{body}")
            };
            let ask = |line: &str, cseq: u32| format!("{line} RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
            let url = "rtsp://127.0.0.1/wfd1.0/streamid=0";
            for (wanted, answer) in [
                ("OPTIONS *", ok(1, "") + &ask("OPTIONS *", 1)),
                ("GET_PARAMETER", ok(2, &caps)),
                ("wfd_content_protection: none\r\n", ok(3, "")),
                ("SETUP\r\n", ok(4, "") + &ask(&format!("SETUP {url}"), 2)),
                ("Transport:", ask(&format!("PLAY {url}"), 3)),
            ] {
                hear(&mut sink, wanted).await;
                sink.write_all(answer.as_bytes()).await.unwrap();
            }
            while status.state() != SinkState::Streaming {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut pids = std::collections::BTreeSet::new();
            let mut datagram = [0; 2048];
            for _ in 0..200 {
                let length = rtp.recv(&mut datagram).await.unwrap();
                // RTP's fixed header, then whole transport stream packets.
                for packet in datagram[12..length].as_chunks::<188>().0 {
                    pids.insert(u16::from_be_bytes([packet[1], packet[2]]) & 0x1fff);
                }
            }
            assert!(pids.contains(&pipeline::WFD_VIDEO_PID), "{pids:x?}");
            assert!(!pids.contains(&pipeline::WFD_AUDIO_PID), "{pids:x?}");
            sink.write_all(ask("TEARDOWN *", 4).as_bytes())
                .await
                .unwrap();
            Ok(())
        };
        let session = async { tokio::try_join!(cast_to_sink(source, cfg, &status), watching) };
        tokio::time::timeout(Duration::from_secs(30), session)
            .await
            .expect("the negotiation ends")
            .unwrap();
    }

    /// A seek on a receiver that only shows frames starts the film again from
    /// there, with the volume the person had set.
    #[tokio::test]
    async fn film_starts_where_asked() {
        use nd_core::capture::MediaPlayback;
        use nd_core::media::{
            FilePlaybackControl, MediaKind, MediaSource, PlaybackStart, TrackChoice,
        };

        pipeline::init().unwrap();
        let path = std::env::temp_dir().join(format!("nd-wfd-start-{}.webm", std::process::id()));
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
        let writing = pipeline::PipelineGuard::new(film.clone());
        film.set_state(gst::State::Playing).unwrap();
        let end = film.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        assert_eq!(end.unwrap().type_(), gst::MessageType::Eos);
        drop(writing);

        let rtp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for sound in [true, false] {
            let control = FilePlaybackControl::default();
            let source = MediaSource::File(path.clone());
            let mut cfg = WfdCastConfig::new(
                [127, 0, 0, 1].into(),
                [127, 0, 0, 1].into(),
                VideoSource::Media {
                    source: source.clone(),
                    kind: MediaKind::Video,
                    title: "test".into(),
                    subtitle: None,
                },
            )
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
                source,
                kind: MediaKind::Video,
                title: "test".into(),
                tracks: TrackChoice::default(),
            });
            let format = Format { mode: MODE, sound };
            let port = rtp.local_addr().unwrap().port();
            let playing = start_pipeline(&cfg, format, port, &SinkStatus::new())
                .await
                .unwrap();
            let _playing = pipeline::PipelineGuard::new(playing.pipeline);
            let state = control.state();
            assert!(state.seconds >= 15.0, "sound {sound}: {state:?}");
            assert_eq!(state.volume, sound.then_some(0.5));
        }
        std::fs::remove_file(path).unwrap();
    }

    /// A film sought far from a key frame shows its first picture only after
    /// decoding up to there, which says nothing of the encoder.
    #[tokio::test]
    async fn encoder_is_timed_from_its_first_picture() {
        use nd_core::capture::MediaPlayback;
        use nd_core::media::{MediaKind, MediaSource, TrackChoice};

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

    #[test]
    fn stream_needs_port_and_format() {
        let setup = message("SETUP rtsp://192.0.2.1/wfd1.0/streamid=0 RTSP/1.0", 5);
        let play = message("PLAY rtsp://localhost/wfd1.0 RTSP/1.0", 6);
        for port in [0, u16::MAX] {
            let mut session = Negotiation {
                format: Some(FORMAT),
                sink_rtp_port: port,
                ..Default::default()
            };
            assert!(
                session.on_request(&setup).is_err(),
                "SETUP with port {port}"
            );
            assert!(session.on_request(&play).is_err(), "PLAY with port {port}");
        }
        let mut session = Negotiation {
            sink_rtp_port: 19000,
            ..Default::default()
        };
        assert!(session.on_request(&play).is_err(), "PLAY before M4");
    }

    #[test]
    fn capabilities_are_asked_once() {
        let mut session = Negotiation::default();
        session.begin();
        assert!(
            session
                .outbox
                .remove(0)
                .starts_with("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n")
        );
        for cseq in [1, 2] {
            let next = session.on_request(&message("OPTIONS * RTSP/1.0", cseq));
            assert_eq!(next.unwrap(), Next::Continue);
        }
        let sent: Vec<_> = session
            .outbox
            .iter()
            .map(|m| m.lines().next().unwrap())
            .collect();
        assert_eq!(
            sent,
            [
                "RTSP/1.0 200 OK",
                "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0",
                "RTSP/1.0 200 OK"
            ]
        );
        assert_eq!(session.pending.get(&2), Some(&Awaiting::GetParameter));
    }

    #[test]
    fn repeated_play_keeps_stream() {
        // A sink that pauses (M9) and plays again (M7) must not get a second
        // pipeline: it would find the local RTP port taken and end the session.
        let mut session = Negotiation {
            format: Some(FORMAT),
            sink_rtp_port: 19000,
            ..Default::default()
        };
        let play = message("PLAY rtsp://localhost/wfd1.0 RTSP/1.0", 6);
        assert_eq!(
            session.on_request(&play).unwrap(),
            Next::Stream(FORMAT, 19000)
        );
        let pause = message("PAUSE rtsp://localhost/wfd1.0 RTSP/1.0", 7);
        assert_eq!(session.on_request(&pause).unwrap(), Next::Continue);
        assert_eq!(session.on_request(&play).unwrap(), Next::Continue);
        assert_eq!(session.outbox.len(), 3, "every request is answered");
    }

    #[test]
    fn unanswered_keepalive_ends_session() {
        let mut session = Negotiation::default();
        session.keepalive().unwrap();
        assert!(session.keepalive().is_err());
        let refused = message("RTSP/1.0 404 Not Found", 1);
        assert_eq!(session.answered(&refused).unwrap(), None);
        session.keepalive().unwrap();
        let refused_setup = {
            session.request(Awaiting::SetFormat, |_| String::new());
            message("RTSP/1.0 400 Bad Request", session.cseq)
        };
        assert!(session.answered(&refused_setup).is_err());
    }

    #[test]
    fn idr_request_asks_for_key_frame() {
        let mut session = Negotiation::default();
        let request = RtspMessage {
            body: "wfd_idr_request\r\n".into(),
            ..message("SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0", 8)
        };
        assert_eq!(session.on_request(&request).unwrap(), Next::KeyFrame);
        assert!(session.outbox[0].starts_with("RTSP/1.0 200 OK\r\nCSeq: 8\r\n"));
        let other = message("SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0", 9);
        assert_eq!(session.on_request(&other).unwrap(), Next::Continue);
    }

    #[test]
    fn repeated_idr_request_is_throttled() {
        let mut session = Negotiation::default();
        let request = |cseq| RtspMessage {
            body: "wfd_idr_request\r\n".into(),
            ..message("SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0", cseq)
        };
        assert_eq!(session.on_request(&request(8)).unwrap(), Next::KeyFrame);
        assert_eq!(session.on_request(&request(9)).unwrap(), Next::Continue);
        assert!(session.outbox[1].starts_with("RTSP/1.0 200 OK\r\nCSeq: 9\r\n"));
        session.last_key_frame = Instant::now().checked_sub(MIN_KEY_FRAME_SPACING);
        assert_eq!(session.on_request(&request(10)).unwrap(), Next::KeyFrame);
    }
}
