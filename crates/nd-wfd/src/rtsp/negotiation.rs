//! The WFD negotiation: what each side asked, what was agreed, and what a
//! request from the sink leads to. Protocol state only, no socket.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nd_core::pipeline::{LOCAL_RTP_PORT, StreamConfig};
use nd_core::{NdError, Result};

use super::capabilities::{SinkCaps, WfdMode, m4_video_formats, parse_caps};
use super::message::RtspMessage;
use super::{RTSP_PORT, WfdCastConfig};

const WFD_URL: &str = "rtsp://localhost/wfd1.0";
const WFD_METHODS: &str =
    "org.wfa.wfd1.0, OPTIONS, GET_PARAMETER, SET_PARAMETER, SETUP, PLAY, TEARDOWN";

/// RTCP goes with RTP, on the port after it (RFC 3550, 11).
const LOCAL_RTCP_PORT: u16 = LOCAL_RTP_PORT + 1;

/// How soon after a forced key frame an M13 is answered without another. A sink
/// that keeps losing packets repeats its request before the key frame arrives,
/// and each one is the largest burst a session sends.
const MIN_KEY_FRAME_SPACING: Duration = Duration::from_millis(300);

/// What we are waiting for on each `CSeq` we sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Awaiting {
    Options,
    GetParameter,
    SetFormat,
    TriggerSetup,
    Keepalive,
}

/// What a request from the sink leads to, once answered.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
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
pub(super) struct Format {
    pub mode: WfdMode,
    /// Off for a sink that plays no sound.
    pub sound: bool,
}

/// The source side of one RTSP connection: what we asked and what was agreed.
/// The caller owns the socket, the timers and the pipeline, hands every message
/// to [`Self::on_response`] or [`Self::on_request`], and sends `outbox`, in
/// order, before the next read.
#[derive(Default)]
pub(super) struct Negotiation {
    cseq: u32,
    pending: HashMap<u32, Awaiting>,
    pub outbox: Vec<String>,
    caps_requested: bool,
    format: Option<Format>,
    sink_rtp_port: u16,
    streaming: bool,
    /// When the last M13 was turned into [`Next::KeyFrame`].
    last_key_frame: Option<Instant>,
}

impl Negotiation {
    fn request(&mut self, awaiting: Awaiting, message: impl FnOnce(u32) -> String) {
        self.cseq = self.cseq.wrapping_add(1);
        self.pending.insert(self.cseq, awaiting);
        self.outbox.push(message(self.cseq));
    }

    /// M1, which opens the negotiation.
    pub fn begin(&mut self) {
        self.request(Awaiting::Options, |cseq| {
            format!("OPTIONS * RTSP/1.0\r\nCSeq: {cseq}\r\nRequire: org.wfa.wfd1.0\r\n\r\n")
        });
    }

    /// M16. Fails while the previous one is unanswered: the sink is gone.
    pub fn keepalive(&mut self) -> Result<()> {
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
    pub fn answered(&mut self, response: &RtspMessage) -> Result<Option<Awaiting>> {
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

    pub fn on_response(&mut self, response: &RtspMessage, cfg: &WfdCastConfig) -> Result<()> {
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
        if sound && !plays_our_sound(codecs) {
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

    pub fn on_request(&mut self, request: &RtspMessage) -> Result<Next> {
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
                Ok(Next::Continue)
            }
            Some("SETUP") => self.on_setup(request),
            Some("PLAY") => self.on_play(cseq),
            Some("TEARDOWN") => {
                self.acknowledge(cseq);
                Ok(Next::End)
            }
            Some("SET_PARAMETER")
                if request
                    .body
                    .lines()
                    .any(|line| line.trim() == "wfd_idr_request") =>
            {
                self.acknowledge(cseq);
                Ok(self.on_idr_request())
            }
            // The sink's keepalive and any other method.
            _ => {
                self.acknowledge(cseq);
                Ok(Next::Continue)
            }
        }
    }

    fn acknowledge(&mut self, cseq: &str) {
        self.outbox
            .push(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"));
    }

    /// M6.
    fn on_setup(&mut self, request: &RtspMessage) -> Result<Next> {
        if let Some(port) = request
            .headers
            .get("transport")
            .and_then(|t| parse_client_port(t))
        {
            self.sink_rtp_port = port;
        }
        let sink = self.sink_rtp_port;
        let Some(sink_rtcp) = sink.checked_add(1).filter(|_| sink != 0) else {
            return Err(NdError::Protocol(
                "the sink reported no RTP port, neither in M3 nor in SETUP".into(),
            ));
        };
        self.outbox.push(format!(
            "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: 1;timeout=60\r\n\
             Transport: RTP/AVP/UDP;unicast;client_port={sink}-{sink_rtcp};server_port={LOCAL_RTP_PORT}-{LOCAL_RTCP_PORT};mode=play\r\n\r\n",
            request.cseq_str(),
        ));
        Ok(Next::Continue)
    }

    /// M7.
    fn on_play(&mut self, cseq: &str) -> Result<Next> {
        // `udpsink port=0` is accepted silently, and the picture simply never
        // appears.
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
        // PAUSE leaves the stream running, so a later PLAY has nothing to
        // start.
        if std::mem::replace(&mut self.streaming, true) {
            return Ok(Next::Continue);
        }
        Ok(Next::Stream(format, self.sink_rtp_port))
    }

    /// M13, answered with a key frame unless one was just forced.
    fn on_idr_request(&mut self) -> Next {
        let now = Instant::now();
        if self
            .last_key_frame
            .is_some_and(|last| now.duration_since(last) < MIN_KEY_FRAME_SPACING)
        {
            return Next::Continue;
        }
        self.last_key_frame = Some(now);
        Next::KeyFrame
    }
}

/// Whether `wfd_audio_codecs` lists what the pipeline sends: AAC stereo at
/// 48 kHz, bit 0 of the AAC modes.
fn plays_our_sound(codecs: &str) -> bool {
    codecs.split(',').any(|codec| {
        let mut fields = codec.split_whitespace();
        fields.next() == Some("AAC")
            && fields
                .next()
                .and_then(|v| u32::from_str_radix(v, 16).ok())
                .is_some_and(|bits| bits & 1 != 0)
    })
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

/// Extracts the RTP port from SETUP's `Transport` header.
fn parse_client_port(transport: &str) -> Option<u16> {
    transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("client_port="))
        .and_then(|range| range.split('-').next())
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|port| *port != 0 && *port != u16::MAX)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::rtsp::ResolutionTable;
    use nd_core::pipeline::VideoSource;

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

    pub(in crate::rtsp) const MODE: WfdMode = WfdMode {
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

    /// A sink may ask for the stream on another port than it named in M3.
    #[test]
    fn setup_has_the_last_word_on_the_port() {
        let mut session = Negotiation {
            format: Some(FORMAT),
            sink_rtp_port: 19000,
            ..Default::default()
        };
        let mut setup = message("SETUP rtsp://192.0.2.1/wfd1.0/streamid=0 RTSP/1.0", 5);
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/UDP;unicast;client_port=19002-19003".into(),
        );
        assert_eq!(session.on_request(&setup).unwrap(), Next::Continue);
        let answer = &session.outbox[0];
        assert!(
            answer.contains(";client_port=19002-19003;server_port=16384-16385;"),
            "{answer}"
        );
        let play = message("PLAY rtsp://localhost/wfd1.0 RTSP/1.0", 6);
        assert_eq!(
            session.on_request(&play).unwrap(),
            Next::Stream(FORMAT, 19002)
        );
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
