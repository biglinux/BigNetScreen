//! The source side of RTSP/WFD (Miracast).
//!
//! Once the Wi-Fi Direct group forms, or the sink (a TV or projector) is called
//! over the local network, it connects to this computer's RTSP server (port
//! 7236). The source drives the WFD negotiation over that one TCP connection,
//! where both sides exchange requests and responses:
//!
//! - M1 source→sink: `OPTIONS` (Require: org.wfa.wfd1.0)
//! - M2 sink→source: `OPTIONS`, answered with the methods supported
//! - M3 source→sink: `GET_PARAMETER` asking for the capabilities
//! - M4 source→sink: `SET_PARAMETER` with the format chosen from the sink's
//!   capabilities and the presentation URL
//! - M5 source→sink: `SET_PARAMETER wfd_trigger_method: SETUP`
//! - M6/M7 sink→source: `SETUP`/`PLAY`, and streaming begins
//! - M13 sink→source: `SET_PARAMETER wfd_idr_request`, which forces a key frame
//! - M16 source→sink: an empty periodic `GET_PARAMETER` (keepalive)
//!
//! Capabilities and the mode chosen from them live in `capabilities`, the
//! state of the exchange above in `negotiation`, the byte-level framing in
//! `message`, and the pipeline a PLAY starts in `encoder_probe`.

mod capabilities;
mod encoder_probe;
mod message;
mod negotiation;

pub use capabilities::{
    MAX_SOURCE_SIZE, ResolutionTable, SinkCaps, WfdMode, mode_from_native, parse_video_formats,
};
use std::net::IpAddr;
use std::time::Duration;

use gstreamer::prelude::*;
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use nd_core::pipeline::{self, VideoSource};
use nd_core::sink::{SinkState, SinkStatus};
use nd_core::{NdError, Result};

use capabilities::parse_caps;
use encoder_probe::start_pipeline;
use message::{RtspMessage, read_message, send};
use negotiation::{Awaiting, Negotiation, Next};

/// The WFD RTSP server's port, the one the firewall lease opens.
pub use nd_net::firewall::RTSP_PORT;

/// How long to go without hearing from the sink before calling the session dead.
const IDLE_TIMEOUT: Duration = Duration::from_secs(70);
/// The interval between the M16 keepalives we send (below the 60 s `timeout=`
/// we announce in SETUP).
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);
/// How long the whole negotiation gets to reach PLAY.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(30);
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

/// Parameters of the WFD cast session.
pub struct WfdCastConfig {
    /// The file being played, whose control and start the pipeline takes.
    pub media: Option<nd_core::capture::MediaPlayback>,
    /// Our IP towards the sink (goes into `wfd_presentation_URL`).
    pub our_ip: IpAddr,
    /// The sink's IP (RTP destination).
    pub sink_ip: IpAddr,
    /// The video source (a real capture, a media file, or a test pattern).
    pub video: VideoSource,
    /// Where the sound comes from: a file brings its own, and the computer's
    /// sound is not mixed over it.
    pub audio: nd_core::pipeline::AudioSource,
    /// The captured screen's resolution (it sets the target aspect ratio).
    pub source_size: (u32, u32),
    /// A resolution cap (bounds the chosen mode; useful on weak machines).
    pub max_resolution: (u32, u32),
    /// Whether the Wi-Fi radio also serves another network (see
    /// [`pipeline::WfdTransport::shared_radio`]).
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

/// Drives the entire WFD session (M1–M7) and, on PLAY, the MPEG-TS/RTP stream
/// to the sink, until it ends. `status` receives the resolution and frame rate
/// settled in the negotiation.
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
    let (read_half, writer) = stream.into_split();
    let mut session = WfdSession {
        cfg: &cfg,
        status,
        writer,
        negotiation: Negotiation::default(),
        playing: None,
        pipeline_events: None,
    };
    let result = session.run(BufReader::new(read_half)).await;

    // Ending through an error, a TEARDOWN or the Stop button all have to take
    // the pipeline through `NULL` just the same.
    drop(session.playing);
    // If the pipeline reported an error, it is more informative than the protocol's.
    if let Some(mut events) = session.pipeline_events
        && let Ok(pipeline::PipelineEvent::Error { message, .. }) = events.try_recv()
    {
        return Err(NdError::Gst(message));
    }

    result
}

/// One sink's connection, with what plays on it.
struct WfdSession<'a> {
    cfg: &'a WfdCastConfig,
    status: &'a SinkStatus,
    writer: OwnedWriteHalf,
    negotiation: Negotiation,
    playing: Option<pipeline::PipelineGuard>,
    pipeline_events: Option<pipeline::PipelineEvents>,
}

impl WfdSession<'_> {
    /// Talks to the sink until it or the pipeline ends the session.
    async fn run(&mut self, mut reader: BufReader<OwnedReadHalf>) -> Result<()> {
        let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await; // the first tick completes at once
        let negotiation_deadline = tokio::time::Instant::now() + NEGOTIATION_TIMEOUT;

        self.negotiation.begin();
        loop {
            self.flush().await?;
            let waited = self.next_message(&mut reader, &mut keepalive, negotiation_deadline);
            let Some(message) = waited.await? else {
                return Ok(());
            };
            let next = if message.is_response() {
                self.negotiation.on_response(&message, self.cfg)?;
                Next::Continue
            } else {
                self.negotiation.on_request(&message)?
            };
            // The answer goes out first: TEARDOWN's before closing, PLAY's
            // before the encoder probe delays it.
            self.flush().await?;
            match next {
                Next::Continue => {}
                Next::End => return Ok(()),
                Next::KeyFrame => self.force_key_frame(),
                Next::Stream(format, port) => {
                    tracing::info!(sink = %self.cfg.sink_ip, port, "PLAY: starting the stream");
                    let monitored = start_pipeline(self.cfg, format, port, self.status).await?;
                    self.playing = Some(pipeline::PipelineGuard::new(monitored.pipeline));
                    self.pipeline_events = Some(monitored.events);
                    self.status.set(SinkState::Streaming);
                }
            }
        }
    }

    /// The sink's next message, or `None` once the pipeline has played its
    /// file to the end. Keepalives go out meanwhile.
    async fn next_message(
        &mut self,
        reader: &mut BufReader<OwnedReadHalf>,
        keepalive: &mut tokio::time::Interval,
        negotiation_deadline: tokio::time::Instant,
    ) -> Result<Option<RtspMessage>> {
        // One read future for the whole wait: dropping it on a keepalive tick
        // would lose whatever part of a message it had already consumed.
        let incoming = tokio::time::timeout(IDLE_TIMEOUT, read_message(reader));
        tokio::pin!(incoming);
        loop {
            tokio::select! {
                incoming = &mut incoming => {
                    return incoming
                        .map_err(|_| NdError::Protocol("RTSP receiver timed out".into()))?
                        .map(Some);
                }
                event = async {
                    match self.pipeline_events.as_mut() {
                        Some(events) => futures::StreamExt::next(events).await,
                        None => std::future::pending().await,
                    }
                } => match event {
                    Some(pipeline::PipelineEvent::Eos) => return Ok(None),
                    Some(pipeline::PipelineEvent::Error { message, .. }) => {
                        return Err(NdError::Gst(message));
                    }
                    None => self.pipeline_events = None,
                },
                () = tokio::time::sleep_until(negotiation_deadline), if self.playing.is_none() => {
                    return Err(NdError::Protocol("RTSP negotiation timed out".into()));
                }
                _ = keepalive.tick(), if self.playing.is_some() => {
                    self.negotiation.keepalive()?;
                    self.flush().await?;
                }
            }
        }
    }

    async fn flush(&mut self) -> Result<()> {
        flush(&mut self.writer, &mut self.negotiation.outbox).await
    }

    /// Before PLAY there is no encoder, and its first frame is an IDR.
    fn force_key_frame(&self) {
        if let Some(encoder) = self
            .playing
            .as_ref()
            .and_then(|guard| guard.pipeline().by_name(pipeline::ENCODER_NAME))
        {
            encoder.send_event(pipeline::force_key_unit());
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Reads what the source sends until it says `wanted`.
    async fn hear(sink: &mut TcpStream, wanted: &str) {
        let mut heard = String::new();
        let mut chunk = [0; 4096];
        while !heard.contains(wanted) {
            let read = sink.read(&mut chunk).await.unwrap();
            assert!(read > 0, "closed before {wanted}: {heard}");
            heard.push_str(std::str::from_utf8(&chunk[..read]).unwrap());
        }
    }

    fn request(line: &str, cseq: u32) -> String {
        format!("{line} RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n")
    }

    /// The sink's side of M1 to M7, for one that takes no sound and wants the
    /// picture on `port`.
    async fn negotiate_picture(sink: &mut TcpStream, port: u16) {
        let caps = format!(
            "wfd_video_formats: 40 00 01 10 000001e3 0f3fffff 00000fff 00 0000 0000 00 none none\r\n\
             wfd_audio_codecs: none\r\n\
             wfd_client_rtp_ports: RTP/AVP/UDP;unicast {port} 0 mode=play\r\n"
        );
        let ok = |cseq: u32, body: &str| {
            let length = body.len();
            format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: {length}\r\n\r\n{body}")
        };
        let url = "rtsp://127.0.0.1/wfd1.0/streamid=0";
        for (wanted, answer) in [
            ("OPTIONS *", ok(1, "") + &request("OPTIONS *", 1)),
            ("GET_PARAMETER", ok(2, &caps)),
            ("wfd_content_protection: none\r\n", ok(3, "")),
            (
                "SETUP\r\n",
                ok(4, "") + &request(&format!("SETUP {url}"), 2),
            ),
            ("Transport:", request(&format!("PLAY {url}"), 3)),
        ] {
            hear(sink, wanted).await;
            sink.write_all(answer.as_bytes()).await.unwrap();
        }
    }

    /// The two ends of a connection a sink opened.
    async fn connected() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sink, source) = tokio::join!(TcpStream::connect(address), listener.accept());
        (sink.unwrap(), source.unwrap().0)
    }

    /// A pattern sent to this computer without sound.
    fn silent_pattern() -> WfdCastConfig {
        nd_core::test_support::use_plain_settings();
        let here = [127, 0, 0, 1].into();
        WfdCastConfig {
            source_size: (1280, 720),
            max_resolution: (1280, 720),
            ..WfdCastConfig::new(here, here, VideoSource::Test)
        }
        .with_audio(pipeline::AudioSource::Silence)
    }

    #[tokio::test(start_paused = true)]
    async fn silent_sink_ends_the_negotiation() {
        let (_sink, source) = connected().await;
        let begun = tokio::time::Instant::now();
        let ended = cast_to_sink(source, silent_pattern(), &SinkStatus::new()).await;
        assert!(matches!(ended, Err(NdError::Protocol(_))), "{ended:?}");
        assert_eq!(begun.elapsed().as_secs(), NEGOTIATION_TIMEOUT.as_secs());
    }

    /// While something plays, a keepalive goes out in the middle of a message
    /// from the sink, and the sink that leaves the next ones unanswered is gone.
    #[tokio::test(start_paused = true)]
    async fn keepalives_go_out_while_a_message_comes_in() {
        let (mut sink, source) = connected().await;
        let cfg = silent_pattern();
        let status = SinkStatus::new();
        pipeline::init().unwrap();
        let (read_half, writer) = source.into_split();
        let mut session = WfdSession {
            cfg: &cfg,
            status: &status,
            writer,
            negotiation: Negotiation::default(),
            playing: Some(pipeline::PipelineGuard::new(gstreamer::Pipeline::new())),
            pipeline_events: None,
        };
        let mut reader = BufReader::new(read_half);
        let begun = tokio::time::Instant::now();
        let mut keepalive =
            tokio::time::interval_at(begun + KEEPALIVE_INTERVAL, KEEPALIVE_INTERVAL);
        let slow_sink = async {
            sink.write_all(b"SET_PARAMETER * RTSP/1.0\r\nCSeq: 4")
                .await
                .unwrap();
            hear(&mut sink, "GET_PARAMETER").await;
            sink.write_all(b"2\r\n\r\n").await.unwrap();
        };
        let received = session.next_message(&mut reader, &mut keepalive, begun);
        let both = async { tokio::join!(received, slow_sink) };
        let (message, ()) = tokio::time::timeout(KEEPALIVE_INTERVAL * 3, both)
            .await
            .expect("a keepalive must go out");
        assert_eq!(message.unwrap().unwrap().cseq(), 42);
        let gone = session
            .next_message(&mut reader, &mut keepalive, begun)
            .await;
        assert!(matches!(gone, Err(NdError::Protocol(_))), "{gone:?}");
        assert_eq!(begun.elapsed(), KEEPALIVE_INTERVAL * 2);
    }

    /// The PIDs in the first 200 RTP packets to reach `rtp`.
    async fn received_pids(rtp: &tokio::net::UdpSocket) -> std::collections::BTreeSet<u16> {
        let mut pids = std::collections::BTreeSet::new();
        let mut datagram = [0; 2048];
        for _ in 0..200 {
            let length = rtp.recv(&mut datagram).await.unwrap();
            // RTP's fixed header, then whole transport stream packets.
            for packet in datagram[12..length].as_chunks::<188>().0 {
                pids.insert(u16::from_be_bytes([packet[1], packet[2]]) & 0x1fff);
            }
        }
        pids
    }

    /// A sink that plays no sound negotiates, plays and gets a picture alone.
    #[tokio::test]
    async fn silent_sink_streams_picture_alone() {
        let rtp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = rtp.local_addr().unwrap().port();
        let (mut sink, source) = connected().await;
        let status = SinkStatus::new();
        let cfg = silent_pattern();
        let watching = async {
            negotiate_picture(&mut sink, port).await;
            while status.state() != SinkState::Streaming {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let pids = received_pids(&rtp).await;
            assert!(pids.contains(&pipeline::WFD_VIDEO_PID), "{pids:x?}");
            assert!(!pids.contains(&pipeline::WFD_AUDIO_PID), "{pids:x?}");
            let end = request("TEARDOWN *", 4);
            sink.write_all(end.as_bytes()).await.unwrap();
            Ok(())
        };
        let session = async { tokio::try_join!(cast_to_sink(source, cfg, &status), watching) };
        tokio::time::timeout(Duration::from_secs(30), session)
            .await
            .expect("the negotiation ends")
            .unwrap();
    }
}
