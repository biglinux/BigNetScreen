//! The Miracast (Wi-Fi Display) pipeline: H.264 and AAC in MPEG-TS over RTP.
//!
//! `nd-wfd` negotiates the mode and the sink's RTP port over RTSP and builds
//! this description. Everything WFD-specific stays here: the fixed PES PIDs,
//! constrained baseline, `rtpbin`'s sender reports and the pacing of the RTP
//! sink.

use std::net::IpAddr;
use std::sync::Arc;

use gst::prelude::*;
use gstreamer as gst;

use super::{H264Profile, MUX_NAME, PACED_VBV_FRAMES, StreamConfig, VideoSource, VideoTarget};
use crate::pacing::BurstPacer;
use crate::{NdError, Result};

/// Local RTP port used as the source of the WFD stream.
pub const LOCAL_RTP_PORT: u16 = 16384;

/// The video PES PID the Wi-Fi Display specification requires (0x1011).
///
/// Through the generic `mux.` pad `mpegtsmux` picks PIDs itself, and a WFD
/// sink that finds no video on this one receives data and shows black.
pub const WFD_VIDEO_PID: u16 = 0x1011;

/// The audio PES PID the specification requires (0x1100).
pub const WFD_AUDIO_PID: u16 = 0x1100;

/// Whether the RTP `udpsink` holds each packet until its running time plus
/// the pipeline latency.
///
/// A screen capture is already paced by the screen, so for it the wait is
/// pure delay unless the film profile asked for exactly that buffering: a
/// send-only `rtpbin` has no jitter buffer, so this sink is the only place it
/// can happen. A file is decoded as fast as it can be read and is always
/// paced. `BIGNETSCREEN_RTP_SYNC=1` forces the wait, for comparison.
fn rtp_sink_syncs_to_clock(source: &VideoSource) -> bool {
    source.is_media()
        || crate::latency::is_film()
        || std::env::var("BIGNETSCREEN_RTP_SYNC")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// The quantizer floor for `vah264enc` on this path (see
/// [`StreamConfig::min_qp`]).
///
/// The sink loses part of a large key frame, paced or not. Without a floor
/// `vah264enc` makes a key frame of about 500 KB from a 1080p desktop; at 32
/// it stays under 100 KB. Each step of 4 cuts a key frame to about two thirds,
/// at a visible cost in sharpness.
pub const WFD_MIN_QP: u32 = 32;

/// The ceiling on this path's video bitrate when the radio is shared (see
/// [`WfdTransport::shared_radio`]), in kbit/s.
///
/// A laptop's one radio often serves the home network on another channel at
/// the same time and leaves the sink's channel for up to 200 ms at once. The
/// stream must leave room to catch up after each absence: at 15 Mbit/s the
/// send queue fills and the sink freezes. Other Wi-Fi Display sources send 4
/// to 8 Mbit/s.
pub const SHARED_RADIO_MAX_BITRATE_KBPS: u32 = 10_000;

/// Seconds between scheduled key frames on this path.
///
/// Each key frame is the largest burst a session sends, and on a shared radio
/// one a second costs frames and breaks up the picture. A sink that loses data
/// can ask for a key frame with M13, which the session answers with one.
/// GNOME Network Displays spaces key frames ten seconds apart for sinks that
/// declare they ask; this path does so for every sink.
pub const WFD_GOP_SECONDS: u32 = 10;

/// The RTP `udpsink`'s name, where [`pace_rtp`] holds each packet.
const RTP_SINK_NAME: &str = "rtpsink";

/// Holds each RTP packet until it fits the burst budget of [`crate::pacing`],
/// the one Cast mirroring sends by.
///
/// A send-only `udpsink` hands every packet to the socket as it comes, so a
/// key frame leaves as one burst, and the sink loses part of a large one.
///
/// On a capture the wait backs up into the multiplexer, where the leaky video
/// and audio queues drop a frame or a little sound rather than delay them; a
/// file's decoder waits instead. Each frame must stay small:
/// [`PACED_VBV_FRAMES`] holds NVENC and x264 to three frames, [`WFD_MIN_QP`]
/// bounds `vah264enc`, and the other encoders take neither.
///
/// # Errors
///
/// [`NdError::Gst`] when `pipeline` has no RTP sink by this module's name.
pub fn pace_rtp(pipeline: &gst::Pipeline) -> Result<()> {
    let pad = pipeline
        .by_name(RTP_SINK_NAME)
        .and_then(|sink| sink.static_pad("sink"))
        .ok_or_else(|| NdError::Gst(format!("no `{RTP_SINK_NAME}` to pace")))?;
    let pacer = BurstPacer::new(Arc::default());
    // Buffers only: `rtpmp2tpay` pushes one packet at a time, and a buffer
    // list reaches the socket in one call however long the probe waits.
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
            && let Err(err) = pacer.wait_for_room(buffer.size())
        {
            tracing::warn!(%err, bytes = buffer.size(), "an RTP packet left unpaced");
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

/// A WFD session's RTP destination and the link that carries it.
#[derive(Clone, Copy, Debug)]
pub struct WfdTransport {
    /// The sink's address on the Wi-Fi Direct or LAN link.
    pub sink_ip: IpAddr,
    /// The RTP port the sink asked for (`wfd_client_rtp_ports` / `client_port=`).
    pub rtp_port: u16,
    /// Local source RTP port.
    pub local_rtp_port: u16,
    /// Whether the radio carrying the link also serves another network, which
    /// holds the bitrate to [`SHARED_RADIO_MAX_BITRATE_KBPS`].
    pub shared_radio: bool,
    /// Whether the sink plays sound: a sink that agreed to none gets a
    /// programme with the picture alone.
    pub sound: bool,
}

impl WfdTransport {
    pub fn new(sink_ip: IpAddr, rtp_port: u16) -> Self {
        Self {
            sink_ip,
            rtp_port,
            local_rtp_port: LOCAL_RTP_PORT,
            shared_radio: false,
            sound: true,
        }
    }
}

/// Builds the WFD (Miracast) pipeline description.
///
/// `source ! convert_scale ! encoder ! h264parse ! mpegtsmux ! rtpmp2tpay !
/// rtpbin ! udpsink`, with an AAC branch into the same multiplex. What a WFD
/// sink requires of it:
/// - audio and video in one programme: a sink that declared both discards a
///   programme missing either;
/// - video on PID 0x1011 and audio on 0x1100;
/// - `perfect-rtptime=false`, so RTP timestamps follow the send clock rather
///   than the buffer count; the sink schedules display by them;
/// - constrained baseline, required by the WFD profile;
/// - SPS and PPS at every IDR (`config-interval=-1`), so the sink can join at
///   any moment;
/// - RTCP sender reports from `rtpbin`, which the sink synchronises by;
/// - a short, non-leaky queue before the payloader: dropping part of a TS
///   packet corrupts the stream.
pub fn wfd_pipeline_description(
    cfg: &StreamConfig,
    source: &VideoSource,
    transport: &WfdTransport,
) -> String {
    let bitrate_kbps = if transport.shared_radio {
        cfg.scaled_bitrate_kbps().min(SHARED_RADIO_MAX_BITRATE_KBPS)
    } else {
        cfg.scaled_bitrate_kbps()
    };
    // The caps below pin the profile, so the encoder must not be told
    // otherwise: CABAC under constrained baseline is a stream the sink refuses.
    let cfg = &StreamConfig {
        profile: H264Profile::ConstrainedBaseline,
        bitrate_kbps,
        gop_seconds: WFD_GOP_SECONDS,
        vbv_frames: PACED_VBV_FRAMES,
        min_qp: WFD_MIN_QP,
        ..*cfg
    };
    let rtcp_port = transport.rtp_port.wrapping_add(1);
    let local_rtcp = transport.local_rtp_port.wrapping_add(1);
    format!(
        "rtpbin name=rtpbin rtp-profile=avp \
         {src} ! {convert} ! {vqueue} ! \
         {enc} ! video/x-h264,profile=constrained-baseline ! \
         h264parse config-interval=-1 ! {MUX_NAME}.sink_{video_pid} \
         mpegtsmux name={MUX_NAME} alignment=7 ! \
         queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 silent=true ! \
         rtpmp2tpay ssrc=1 perfect-rtptime=false timestamp-offset=0 seqnum-offset=0 ! \
         rtpbin.send_rtp_sink_0 \
         rtpbin.send_rtp_src_0 ! \
         udpsink name={RTP_SINK_NAME} host={ip} port={port} bind-port={local} sync={sync} async=false \
         rtpbin.send_rtcp_src_0 ! \
         udpsink host={ip} port={rtcp_port} bind-port={local_rtcp} sync=false async=false \
         {audio}",
        src = source.description(),
        // The sink agreed to one mode in M3/M4 and accepts no other size.
        convert = cfg.convert_scale(VideoTarget::Exact((cfg.width, cfg.height))),
        vqueue = cfg.video_queue(source),
        enc = cfg.encoder_stage(false),
        video_pid = WFD_VIDEO_PID,
        sync = rtp_sink_syncs_to_clock(source),
        ip = transport.sink_ip,
        port = transport.rtp_port,
        local = transport.local_rtp_port,
        audio = if transport.sound {
            cfg.audio_branch(source, &format!("{MUX_NAME}.sink_{WFD_AUDIO_PID}"))
        } else {
            String::new()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::H264Encoder;
    use std::net::Ipv4Addr;

    fn wfd_desc(cfg: &StreamConfig) -> String {
        let transport = WfdTransport::new(IpAddr::V4(Ipv4Addr::new(192, 168, 49, 1)), 19000);
        wfd_desc_over(cfg, &transport)
    }

    fn wfd_desc_over(cfg: &StreamConfig, transport: &WfdTransport) -> String {
        let src = VideoSource::PipeWire {
            fd: Some(7),
            node_id: 42,
            serial: None,
            min_buffers: None,
        };
        wfd_pipeline_description(cfg, &src, transport)
    }

    #[test]
    fn pipewire_source_carries_fd_and_node() {
        // Without `fd=` and `path=`, pipewiresrc captures an arbitrary node
        // from the daemon instead of the stream the portal opened.
        let desc = wfd_desc(&StreamConfig::default());
        assert!(
            desc.contains("pipewiresrc name=capture fd=7 path=42"),
            "{desc}"
        );
    }

    #[test]
    fn vah264enc_gets_the_quantizer_floor() {
        let cfg = StreamConfig {
            encoder: H264Encoder::VaH264,
            ..Default::default()
        };
        assert!(wfd_desc(&cfg).contains(&format!("min-qp={WFD_MIN_QP} ")));
    }

    #[test]
    fn key_frames_every_ten_seconds() {
        let cfg = StreamConfig {
            fps: 60,
            encoder: H264Encoder::VaH264,
            ..Default::default()
        };
        assert!(wfd_desc(&cfg).contains("key-int-max=600 "));
    }

    #[test]
    fn shared_radio_caps_the_bitrate() {
        let shared = WfdTransport {
            shared_radio: true,
            ..WfdTransport::new(IpAddr::V4(Ipv4Addr::new(192, 168, 49, 1)), 19000)
        };
        let full_hd_60 = StreamConfig {
            fps: 60,
            ..Default::default()
        };
        assert!(wfd_desc(&full_hd_60).contains("bitrate=15000 "));
        assert!(wfd_desc_over(&full_hd_60, &shared).contains("bitrate=10000 "));
        let hd_30 = StreamConfig {
            width: 1280,
            height: 720,
            ..Default::default()
        };
        assert!(wfd_desc_over(&hd_30, &shared).contains("bitrate=9000 "));
    }

    #[test]
    fn wfd_has_audio_and_baseline() {
        let desc = wfd_desc(&StreamConfig::default());
        assert!(
            desc.contains("avenc_aac"),
            "audio is mandatory on WFD: {desc}"
        );
        assert!(desc.contains("profile=constrained-baseline"), "{desc}");
        assert!(desc.contains("mux."), "{desc}");

        let silent = WfdTransport {
            sound: false,
            ..WfdTransport::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19000)
        };
        let desc = wfd_desc_over(&StreamConfig::default(), &silent);
        assert!(
            !desc.contains("avenc_aac"),
            "sound nobody agreed to: {desc}"
        );
    }

    #[test]
    fn wfd_pipeline_targets_the_negotiated_port() {
        let desc = wfd_desc(&StreamConfig::default());
        assert!(desc.contains("host=192.168.49.1 port=19000"), "{desc}");
        // RTCP goes to port+1.
        assert!(desc.contains("port=19001"), "{desc}");
    }

    #[test]
    fn wfd_pipeline_pins_the_spec_pids() {
        // Without fixed PIDs mpegtsmux chooses on its own and the sink cannot
        // find the video: it receives data and shows a black screen.
        let desc = wfd_desc(&StreamConfig::default());
        assert!(desc.contains("mux.sink_4113"), "video on 0x1011: {desc}");
        assert!(desc.contains("mux.sink_4352"), "audio on 0x1100: {desc}");
    }

    #[test]
    fn wfd_payloader_uses_the_send_clock() {
        // `perfect-rtptime=true` (the default) derives the RTP timestamp from
        // the buffer count; the sink uses that timestamp to schedule display.
        let desc = wfd_desc(&StreamConfig::default());
        assert!(desc.contains("perfect-rtptime=false"), "{desc}");
        assert!(desc.contains("ssrc=1"), "{desc}");
    }

    #[test]
    fn pacer_finds_the_rtp_sink() {
        assert!(
            wfd_desc(&StreamConfig::default()).contains(&format!("udpsink name={RTP_SINK_NAME} ")),
        );
        crate::pipeline::init().unwrap();
        let paced = gst::parse::launch(&format!("fakesrc ! fakesink name={RTP_SINK_NAME}"))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        assert!(pace_rtp(&paced).is_ok());
        let unnamed = gst::parse::launch("fakesrc ! fakesink")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        assert!(pace_rtp(&unnamed).is_err());
    }

    #[test]
    fn largest_mode_fits_the_pacer() {
        // 1920x1200 at 60 Hz is the largest WFD mode. Framed in MPEG-TS (188
        // bytes per 184) and RTP (12 per 1316), with the AAC track, it must
        // stay below what the pacer drains, or the backlog grows all session.
        use crate::pacing::{BURST_BUDGET_BYTES, BURST_INTERVAL};
        let cfg = StreamConfig {
            width: 1920,
            height: 1200,
            fps: 60,
            ..Default::default()
        };
        let payload_bps = u64::from(cfg.scaled_bitrate_kbps()) * 1000 + 128_000;
        let sent_bps = payload_bps * 188 / 184 * 1328 / 1316;
        let drained_bps =
            (BURST_BUDGET_BYTES * 8) as u64 * 1000 / BURST_INTERVAL.as_millis() as u64;
        assert!(sent_bps < drained_bps, "{sent_bps} against {drained_bps}");
    }

    #[test]
    fn film_mode_holds_pipeline_latency() {
        // A send-only `rtpbin` has no jitter buffer, so the only place the
        // film profile's buffering can happen on this side is a sink that
        // waits for the pipeline latency before sending.
        let _lock = crate::settings::tests::exclusive();
        crate::settings::tests::choose_latency(crate::latency::Profile::Film);
        let film = wfd_desc(&StreamConfig::default());
        crate::settings::tests::choose_latency(crate::latency::Profile::Responsive);
        let responsive = wfd_desc(&StreamConfig::default());
        let rtp_sink = format!("port=19000 bind-port={LOCAL_RTP_PORT} sync=");
        assert!(film.contains(&format!("{rtp_sink}true")), "{film}");
        assert!(
            responsive.contains(&format!("{rtp_sink}false")),
            "{responsive}"
        );
    }
}
