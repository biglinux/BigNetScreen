//! Cast Streaming: the OFFER/ANSWER negotiation of the Chromecast mirroring
//! path. [`crate::mirror_session`] streams what is negotiated here.
//!
//! Unlike the Default Media Receiver (`CC1AD845` + HTTP), which is a file
//! player and pre-buffers for seconds, here we talk to the mirroring app built
//! into the device:
//!
//! ```text
//!   LAUNCH 0F5096E8 ("Chrome Mirroring")
//!        ↓
//!   OFFER  (urn:x-cast:com.google.cast.webrtc): codecs, SSRCs, AES keys
//!        ↓
//!   ANSWER: the receiver's UDP port and its SSRCs
//!        ↓
//!   RTP/UDP with an AES-CTR-128 encrypted payload
//! ```
//!
//! There is no container, no HTTP server and no media player on the other end,
//! and therefore none of the pre-buffering that costs seconds.
//!
//! The protocol is not proprietary: it is implemented in the
//! [Open Screen Library](https://chromium.googlesource.com/openscreen/+/HEAD/cast/streaming/),
//! Google's own open source, which is the reference used here.

use std::net::IpAddr;
#[cfg(test)]
use std::net::SocketAddr;
use std::time::Duration;

use serde_json::{Value, json};

use nd_core::{NdError, Result};

use crate::cast::ConnectedApp;

mod answer;
mod playback;

use answer::parse_answer;
pub use answer::{Answer, AudioLimits, VideoLimits};
pub use playback::Playback;

/// The mirroring app built into Cast devices ("Chrome Mirroring").
pub const MIRRORING_APP_ID: &str = "0F5096E8";
/// Namespace of the OFFER/ANSWER negotiation.
pub const NS_WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";

/// The RTP payload type of H.264 on Cast (`RtpPayloadType::kVideoH264`).
pub const RTP_PAYLOAD_H264: u8 = 101;
/// The RTP payload type of Opus (`RtpPayloadType::kAudioOpus`).
pub const RTP_PAYLOAD_OPUS: u8 = 96;

/// The video time base: 90 kHz, like all video RTP.
pub const VIDEO_TIME_BASE: u32 = 90_000;
/// The Opus audio time base, which is also its sample rate.
pub const AUDIO_TIME_BASE: u32 = 48_000;
/// The Opus mode the pipeline produces, offered as is.
const OPUS_BITRATE: u32 = 128_000;
const OPUS_CHANNELS: u32 = 2;

/// How long to wait for the receiver's ANSWER.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);

/// The playout delay requested from the receiver, in milliseconds.
///
/// This is the jitter buffer on the other end: the floor of end-to-end
/// latency on this path. Chrome uses ~150 ms for screen mirroring; below that
/// the receiver starts stuttering on any network variation. Adjustable because
/// the sweet spot depends on the network.
pub const DEFAULT_TARGET_DELAY_MS: u32 = 150;

/// Pins the playout delay for a measurement.
const TARGET_DELAY_VARIABLE: &str = "BIGNETSCREEN_CAST_TARGET_DELAY_MS";

/// The playout delay to request, given the latency profile.
///
/// This is the Cast equivalent of the Miracast jitter buffer: the receiver
/// holds frames for this long before showing them, which is what smooths out
/// uneven arrival and delays the pointer by the same amount.
pub fn target_delay_ms() -> u32 {
    pinned_delay_ms(std::env::var(TARGET_DELAY_VARIABLE).ok().as_deref())
        .unwrap_or_else(|| nd_core::latency::cast_playout_delay_ms(DEFAULT_TARGET_DELAY_MS))
}

/// Whether the session moves its playout delay with the link: in the
/// low-latency profile, unless `BIGNETSCREEN_CAST_TARGET_DELAY_MS` pins it
/// for a measurement.
pub(crate) fn adapts_playout_delay() -> bool {
    nd_core::latency::current() == nd_core::latency::Profile::Low
        && pinned_delay_ms(std::env::var(TARGET_DELAY_VARIABLE).ok().as_deref()).is_none()
}

/// The delay the variable pins. No floor: a knob that exists to measure what
/// the receiver will take cannot refuse the values worth measuring, zero
/// included.
fn pinned_delay_ms(value: Option<&str>) -> Option<u32> {
    number_from(TARGET_DELAY_VARIABLE, value).map(|delay| delay.min(1_000))
}

/// The number in a diagnostic variable; one that is not a number is said and
/// left out.
fn number_from(variable: &str, value: Option<&str>) -> Option<u32> {
    let value = value?;
    let number = value.parse().ok();
    if number.is_none() {
        tracing::warn!(variable, value, "not a number; ignored");
    }
    number
}

/// A stream's keys (the receiver decrypts with what we sent in the OFFER).
#[derive(Clone)]
pub struct StreamKeys {
    pub key: [u8; 16],
    pub iv_mask: [u8; 16],
}

impl StreamKeys {
    /// Generates a random key and mask.
    ///
    /// # Errors
    ///
    /// The kernel's random source cannot be read.
    pub fn random() -> Result<Self> {
        Ok(Self {
            key: random_bytes()?,
            iv_mask: random_bytes()?,
        })
    }

    fn key_hex(&self) -> String {
        hex(&self.key)
    }

    fn iv_hex(&self) -> String {
        hex(&self.iv_mask)
    }
}

impl std::fmt::Debug for StreamKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Key material stays out of logs.
        f.write_str("StreamKeys(<hidden>)")
    }
}

pub(crate) fn random_bytes() -> Result<[u8; 16]> {
    let mut bytes = [0u8; 16];
    nd_core::secret::random_bytes(&mut bytes)?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// The parameters of what we are going to offer the receiver.
#[derive(Clone, Debug)]
pub struct MirrorConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_bitrate: u32,
    /// The requested playout delay, in ms.
    pub target_delay_ms: u32,
    /// Include the audio track in the offer.
    pub with_audio: bool,
}

impl Default for MirrorConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 30,
            max_bitrate: 10_000_000,
            target_delay_ms: target_delay_ms(),
            with_audio: true,
        }
    }
}

/// One offered stream.
#[derive(Clone, Debug)]
pub struct OfferedStream {
    pub index: u32,
    pub ssrc: u32,
    pub payload_type: u8,
    pub keys: StreamKeys,
    pub is_video: bool,
}

/// The offer we sent, kept so it can be matched against the ANSWER.
#[derive(Clone, Debug)]
pub struct Offer {
    pub seq_num: i64,
    pub streams: Vec<OfferedStream>,
    /// The playout delay asked for, in ms.
    pub target_delay_ms: u32,
}

/// The bitrate to ask the encoder for.
///
/// What the mode needs, held to what the sender can actually push. The two are
/// decided independently (the table by resolution and frame rate, the pacer by
/// what a Wi-Fi queue tolerates), and above 1440p60 the table asks for more
/// than the pacer delivers. See [`crate::mirror_session::MAX_VIDEO_BITRATE_KBPS`].
pub(crate) fn cast_bitrate_kbps(cfg: &nd_core::pipeline::StreamConfig) -> u32 {
    let ceiling = crate::mirror_session::MAX_VIDEO_BITRATE_KBPS;
    // `BIGNETSCREEN_CAST_BITRATE_KBPS` answers one question the table cannot:
    // whether a receiver that struggles with a mode is struggling with its
    // bitrate or with its pixel rate. Send the same mode with fewer bits and
    // see. Still held to the pacer, which is a physical limit and not a guess.
    const VARIABLE: &str = "BIGNETSCREEN_CAST_BITRATE_KBPS";
    if let Some(kbps) = number_from(VARIABLE, std::env::var(VARIABLE).ok().as_deref()) {
        return kbps.clamp(500, ceiling);
    }
    cfg.scaled_bitrate_kbps().min(ceiling)
}

/// A negotiated session, ready to receive packets.
#[derive(Clone, Debug)]
pub struct Negotiated {
    pub receiver_ip: IpAddr,
    pub answer: Answer,
    pub offer: Offer,
}

impl Negotiated {
    /// The accepted video stream, if any.
    pub fn video(&self) -> Option<&OfferedStream> {
        self.accepted().find(|s| s.is_video)
    }

    /// The accepted audio stream, if any.
    pub fn audio(&self) -> Option<&OfferedStream> {
        self.accepted().find(|s| !s.is_video)
    }

    fn accepted(&self) -> impl Iterator<Item = &OfferedStream> {
        self.offer
            .streams
            .iter()
            .filter(|s| self.answer.send_indexes.contains(&s.index))
    }

    /// Where to send the RTP.
    pub fn target(&self) -> (IpAddr, u16) {
        (self.receiver_ip, self.answer.udp_port)
    }

    /// Whether the receiver's limits leave room for the sound it accepted.
    pub(crate) fn takes_audio(&self) -> bool {
        self.audio().is_none()
            || self
                .answer
                .audio_limits
                .as_ref()
                .is_none_or(|limits| limits.accept(self.offer.target_delay_ms))
    }

    /// The most playout delay the receiver declared it would hold, in ms.
    pub(crate) fn max_delay_ms(&self) -> Option<u32> {
        let audio_accepted = self.audio().is_some();
        let video = self
            .answer
            .video_limits
            .as_ref()
            .and_then(|l| l.max_delay_ms);
        let audio = self
            .answer
            .audio_limits
            .as_ref()
            .and_then(|l| l.max_delay_ms);
        video
            .into_iter()
            .chain(audio.filter(|_| audio_accepted))
            .min()
    }
}

#[cfg(test)]
impl Negotiated {
    /// A session with the receiver at `target`, which accepted the first
    /// tracks of the offer, one for each of its own `ssrcs`.
    pub(crate) fn accepting(cfg: &MirrorConfig, target: SocketAddr, ssrcs: &[u32]) -> Self {
        let (_, offer) = build_offer(cfg, 1).unwrap();
        Self {
            receiver_ip: target.ip(),
            answer: Answer {
                udp_port: target.port(),
                send_indexes: (0..).take(ssrcs.len()).collect(),
                ssrcs: ssrcs.to_vec(),
                video_limits: None,
                audio_limits: None,
            },
            offer,
        }
    }
}

/// Builds the offer's JSON.
///
/// The field names follow what Open Screen serialises; the receiver is picky
/// and silently ignores a malformed offer.
pub(crate) fn build_offer(cfg: &MirrorConfig, seq_num: i64) -> Result<(Value, Offer)> {
    // Match Open Screen's priority ranges without reusing constants between
    // sessions. SSRCs identify streams; unlike AES keys they need no secrecy.
    let [v0, v1, v2, v3, a0, a1, a2, a3, ..] = random_bytes()?;
    let video_ssrc = 50_001 + u32::from_be_bytes([v0, v1, v2, v3]) % 50_000;
    let audio_ssrc = 1 + u32::from_be_bytes([a0, a1, a2, a3]) % 50_000;

    let mut offered = vec![offer_video(cfg, video_ssrc)?];
    if cfg.with_audio {
        offered.push(offer_audio(cfg, audio_ssrc)?);
    }
    let (json_streams, streams): (Vec<Value>, Vec<OfferedStream>) = offered.into_iter().unzip();

    let payload = json!({
        "type": "OFFER",
        "seqNum": seq_num,
        "offer": {
            "castMode": "mirroring",
            "receiverGetStatus": true,
            "supportedStreams": json_streams,
        },
    });

    Ok((
        payload,
        Offer {
            seq_num,
            streams,
            target_delay_ms: cfg.target_delay_ms,
        },
    ))
}

/// The video stream as the offer lists it, and as it is kept.
fn offer_video(cfg: &MirrorConfig, ssrc: u32) -> Result<(Value, OfferedStream)> {
    let keys = StreamKeys::random()?;
    let listed = json!({
        "index": 0,
        "type": "video_source",
        "codecName": "h264",
        "rtpProfile": "cast",
        "rtpPayloadType": RTP_PAYLOAD_H264,
        "ssrc": ssrc,
        "targetDelay": cfg.target_delay_ms,
        "aesKey": keys.key_hex(),
        "aesIvMask": keys.iv_hex(),
        "timeBase": format!("1/{VIDEO_TIME_BASE}"),
        "maxFrameRate": format!("{}/1", cfg.fps),
        "maxBitRate": cfg.max_bitrate,
        "receiverRtcpEventLog": true,
        "resolutions": [{ "width": cfg.width, "height": cfg.height }],
    });
    let kept = OfferedStream {
        index: 0,
        ssrc,
        payload_type: RTP_PAYLOAD_H264,
        keys,
        is_video: true,
    };
    Ok((listed, kept))
}

/// The audio stream, as [`offer_video`].
fn offer_audio(cfg: &MirrorConfig, ssrc: u32) -> Result<(Value, OfferedStream)> {
    let keys = StreamKeys::random()?;
    let listed = json!({
        "index": 1,
        "type": "audio_source",
        "codecName": "opus",
        "rtpProfile": "cast",
        "rtpPayloadType": RTP_PAYLOAD_OPUS,
        "ssrc": ssrc,
        "targetDelay": cfg.target_delay_ms,
        "aesKey": keys.key_hex(),
        "aesIvMask": keys.iv_hex(),
        "timeBase": format!("1/{AUDIO_TIME_BASE}"),
        "receiverRtcpEventLog": true,
        "bitRate": OPUS_BITRATE,
        "channels": OPUS_CHANNELS,
        "sampleRate": AUDIO_TIME_BASE,
    });
    let kept = OfferedStream {
        index: 1,
        ssrc,
        payload_type: RTP_PAYLOAD_OPUS,
        keys,
        is_video: false,
    };
    Ok((listed, kept))
}

/// Runs the full negotiation against an already connected receiver. Each one
/// with the same `app` takes a `seq_num` of its own.
///
/// # Errors
///
/// [`NdError::Unsupported`] when the receiver does not answer in time, refuses
/// the offer or takes none of its picture, and [`NdError::Protocol`] when the channel closes or the
/// answer does not match the offer.
pub async fn negotiate(
    connected: &ConnectedApp,
    cfg: &MirrorConfig,
    seq_num: i64,
) -> Result<Negotiated> {
    let (payload, offer) = build_offer(cfg, seq_num)?;
    tracing::debug!("sending the mirroring OFFER");

    connected
        .channel
        .send_json(NS_WEBRTC, &connected.app.transport_id, &payload)
        .await?;

    let payload = wait_for_answer(connected).await?;
    let answer = parse_answer(&payload, seq_num)?;
    answer.check_against(&offer)?;
    tracing::info!(
        port = answer.udp_port,
        accepted = ?answer.send_indexes,
        // What was asked of the receiver and what it declared it can decode:
        // without both, a mode it imposed cannot be told from our own ceiling.
        // `None` limits mean the receiver claimed none.
        target_delay_ms = cfg.target_delay_ms,
        profile = ?nd_core::latency::current(),
        max_bitrate = cfg.max_bitrate,
        offered = format_args!("{}x{}@{}", cfg.width, cfg.height, cfg.fps),
        video_limits = ?answer.video_limits,
        audio_limits = ?answer.audio_limits,
        "mirroring negotiated"
    );
    Ok(Negotiated {
        receiver_ip: connected.channel.address.ip(),
        answer,
        offer,
    })
}

/// The ANSWER of the mirroring app. It carries no `requestId`, so it arrives
/// as a spontaneous event rather than through the normal request correlation.
async fn wait_for_answer(connected: &ConnectedApp) -> Result<Value> {
    let ConnectedApp { channel, app } = connected;
    let deadline = tokio::time::Instant::now() + ANSWER_TIMEOUT;
    loop {
        let event = tokio::time::timeout_at(deadline, channel.next_event())
            .await
            .map_err(|_| {
                NdError::Unsupported(format!(
                    "the receiver did not answer the offer within {}s",
                    ANSWER_TIMEOUT.as_secs()
                ))
            })?
            .ok_or_else(|| NdError::Protocol("the channel closed during the negotiation".into()))?;

        if event.closes(app) {
            return Err(NdError::Protocol(
                "receiver closed mirroring during negotiation".into(),
            ));
        }
        if event.namespace != NS_WEBRTC || event.source_id != app.transport_id {
            continue;
        }
        match event.payload.get("type").and_then(Value::as_str) {
            Some("ANSWER") => return Ok(event.payload),
            // The receiver reports problems here instead of closing the connection.
            Some("ANSWER_ERROR" | "ERROR" | "INVALID") => {
                return Err(NdError::Unsupported(format!(
                    "the receiver refused the mirroring offer: {}",
                    event.payload
                )));
            }
            other => {
                tracing::debug!(?other, "message from the webrtc namespace");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_advertises_implemented_extensions_only() {
        let (payload, offer) = build_offer(&MirrorConfig::default(), 1).unwrap();
        let audio = offer.streams.iter().find(|s| !s.is_video).unwrap();
        let video = offer.streams.iter().find(|s| s.is_video).unwrap();
        assert!((1..=50_000).contains(&audio.ssrc));
        assert!((50_001..=100_000).contains(&video.ssrc));
        for stream in payload["offer"]["supportedStreams"].as_array().unwrap() {
            assert!(stream.get("rtpExtensions").is_none());
        }
    }

    #[test]
    fn unreadable_delay_pins_nothing() {
        for value in [
            None,
            Some(""),
            Some("invalid"),
            Some("-1"),
            Some("4294967296"),
        ] {
            assert_eq!(pinned_delay_ms(value), None);
        }
    }

    #[test]
    fn pinned_delay_is_bounded() {
        for (value, expected) in [
            // Zero reaches the receiver: a floor would make a test of a
            // shorter buffer report success without testing it.
            ("0", 0),
            ("50", 50),
            ("1000", 1000),
            ("4294967295", 1000),
        ] {
            assert_eq!(pinned_delay_ms(Some(value)), Some(expected));
        }
    }

    #[test]
    fn offer_shares_audio_video_delay() {
        for target_delay_ms in [DEFAULT_TARGET_DELAY_MS, 0, 1_000] {
            let cfg = MirrorConfig {
                target_delay_ms,
                ..Default::default()
            };
            let (payload, _) = build_offer(&cfg, 1).unwrap();
            let streams = payload["offer"]["supportedStreams"].as_array().unwrap();
            assert_eq!(streams.len(), 2);
            for stream in streams {
                assert_eq!(stream["targetDelay"], cfg.target_delay_ms);
            }
        }
    }

    #[test]
    fn offer_has_required_fields() {
        let (payload, offer) = build_offer(&MirrorConfig::default(), 7).unwrap();
        assert_eq!(payload["type"], "OFFER");
        assert_eq!(payload["seqNum"], 7);
        assert_eq!(payload["offer"]["castMode"], "mirroring");

        let streams = payload["offer"]["supportedStreams"].as_array().unwrap();
        assert_eq!(streams.len(), 2, "video + audio");

        let video = &streams[0];
        assert_eq!(video["type"], "video_source");
        assert_eq!(video["codecName"], "h264");
        assert_eq!(video["rtpProfile"], "cast");
        assert_eq!(video["rtpPayloadType"], RTP_PAYLOAD_H264);
        assert_eq!(video["timeBase"], "1/90000");

        let audio = &streams[1];
        assert_eq!(audio["type"], "audio_source");
        assert_eq!(audio["codecName"], "opus");
        assert_eq!(audio["timeBase"], "1/48000");

        assert_eq!(offer.streams.len(), 2);
        assert!(offer.streams[0].is_video);
        assert!(!offer.streams[1].is_video);
    }

    #[test]
    fn offer_can_be_video_only() {
        let cfg = MirrorConfig {
            with_audio: false,
            ..Default::default()
        };
        let (payload, offer) = build_offer(&cfg, 1).unwrap();
        assert_eq!(
            payload["offer"]["supportedStreams"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(offer.streams.len(), 1);
    }

    #[test]
    fn aes_keys_are_unique_hex() {
        let (payload, _) = build_offer(&MirrorConfig::default(), 1).unwrap();
        let streams = payload["offer"]["supportedStreams"].as_array().unwrap();
        for stream in streams {
            for field in ["aesKey", "aesIvMask"] {
                let value = stream[field].as_str().unwrap();
                assert_eq!(value.len(), 32, "{field} must be 16 bytes in hex");
                assert!(value.chars().all(|c| c.is_ascii_hexdigit()), "{value}");
            }
        }
        // Video and audio must not share a key.
        assert_ne!(streams[0]["aesKey"], streams[1]["aesKey"]);
    }

    #[test]
    fn debug_output_hides_keys() {
        let keys = StreamKeys::random().unwrap();
        let printed = format!("{keys:?}");
        assert!(
            !printed.contains(&hex(&keys.key)),
            "the key leaked: {printed}"
        );
    }

    #[test]
    fn refused_sound_sets_no_delay_limit() {
        let limits = json!({
            "video": {
                "maxDimensions": {"width": 1920, "height": 1080, "frameRate": 60},
                "maxBitRate": 5_000_000, "maxDelay": 400,
            },
            "audio": {
                "maxSampleRate": 48_000, "maxChannels": 2, "maxBitRate": 320_000, "maxDelay": 100,
            },
        });
        for (accepted, ssrcs, limit) in [
            (json!([0]), json!([100_002]), 400),
            (json!([0, 1]), json!([100_002, 100_004]), 100),
        ] {
            let answer = json!({"type": "ANSWER", "seqNum": 1, "result": "ok", "answer": {
                "udpPort": 51_810, "sendIndexes": accepted, "ssrcs": ssrcs, "constraints": limits,
            }});
            let negotiated = Negotiated {
                receiver_ip: "192.0.2.2".parse().unwrap(),
                answer: parse_answer(&answer, 1).unwrap(),
                offer: build_offer(&MirrorConfig::default(), 1).unwrap().1,
            };
            assert_eq!(negotiated.max_delay_ms(), Some(limit), "{accepted}");
        }
    }

    #[test]
    fn negotiated_exposes_only_accepted_streams() {
        let target = "192.0.2.2:51810".parse().unwrap();
        let negotiated = Negotiated::accepting(&MirrorConfig::default(), target, &[100_002]);
        assert!(negotiated.video().is_some());
        assert!(negotiated.audio().is_none(), "audio was not accepted");
        assert_eq!(negotiated.target().1, 51810);
    }
}
