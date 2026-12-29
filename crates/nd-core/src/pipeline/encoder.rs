//! The H.264 encoder element and the properties each one needs.
//!
//! Every encoder is told the same things (no lookahead, no B-frames, CBR, an
//! access-unit delimiter) by its own property names and units: `x264enc`,
//! `vah264enc`, `vaapih264enc` and `nvh264enc` take `bitrate` in kbit/s and
//! `openh264enc` in bit/s. `encoder_selection` decides which one a machine
//! runs.

use gst::prelude::*;
use gstreamer as gst;

use super::StreamConfig;

/// Changes a running encoder's bitrate, given in kbit/s and converted to the
/// encoder's own unit.
///
/// `false` when the encoder cannot be retuned while it runs: `v4l2h264enc`
/// carries its bitrate inside `extra-controls`, which is not a property to set
/// on a playing pipeline, so the session keeps the rate it started with.
pub fn set_encoder_bitrate(pipeline: &gst::Pipeline, encoder: H264Encoder, kbps: u32) -> bool {
    let Some(element) = pipeline.by_name(ENCODER_NAME) else {
        return false;
    };
    match encoder {
        H264Encoder::X264 | H264Encoder::VaH264 | H264Encoder::VaapiH264 | H264Encoder::NvH264 => {
            element.set_property_from_str("bitrate", &kbps.to_string());
            true
        }
        H264Encoder::OpenH264 => {
            element.set_property_from_str("bitrate", &(u64::from(kbps) * 1000).to_string());
            true
        }
        H264Encoder::V4l2H264 => false,
    }
}

/// Automatic latency: the pipeline uses the minimum it reports itself.
///
/// A fixed value below that minimum does not make the picture faster: the sink
/// drops every buffer as late and shows nothing.
pub const PIPELINE_LATENCY_AUTO: u64 = 0;

/// Fixed headroom for `openh264enc`, whose `usage-type=screen` mode has
/// latency spikes after scene changes.
pub const OPENH264_PIPELINE_LATENCY_MS: u64 = 500;

/// The H.264 feature set a path's receiver is known to decode. It sets both the
/// profile in the caps and whether the encoder may use CABAC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum H264Profile {
    /// No CABAC, no 8x8 transform. Required by the Wi-Fi Display profile, and
    /// the safe assumption for a receiver that declared nothing.
    #[default]
    ConstrainedBaseline,
    /// CABAC and the 8x8 transform: about an eighth fewer bits for the same
    /// picture, on screen content and on dense detail alike.
    High,
}

impl H264Profile {
    /// The name `video/x-h264,profile=…` expects.
    pub fn caps_name(self) -> &'static str {
        match self {
            H264Profile::ConstrainedBaseline => "constrained-baseline",
            H264Profile::High => "high",
        }
    }

    /// May the encoder use CABAC? Constrained baseline forbids it.
    pub fn cabac(self) -> bool {
        matches!(self, H264Profile::High)
    }
}

/// The H.264 encoders a session may run, hardware first. `vulkanh264enc`
/// (GStreamer 1.28) is left out: it holds four frames before emitting one, and
/// `vulkancolorconvert`, which it needs, crashed the process, which
/// `working_encoder` cannot step past.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum H264Encoder {
    /// `vah264enc`, from the `va` plugin: the first choice on Intel and AMD.
    VaH264,
    /// `vaapih264enc`, from the older `vaapi` plugin.
    VaapiH264,
    /// `nvh264enc`: NVENC on NVIDIA cards.
    NvH264,
    /// `v4l2h264enc`: stateful V4L2 encoders (Raspberry Pi, Rockchip, Amlogic).
    V4l2H264,
    /// `x264enc` software, `tune=zerolatency`.
    X264,
    /// `openh264enc` in software (a last resort; permissive license).
    OpenH264,
}

impl H264Encoder {
    /// Every known encoder, for scanning the registry.
    pub const ALL: [H264Encoder; 6] = [
        H264Encoder::VaH264,
        H264Encoder::VaapiH264,
        H264Encoder::NvH264,
        H264Encoder::V4l2H264,
        H264Encoder::X264,
        H264Encoder::OpenH264,
    ];

    /// The GStreamer element name.
    pub fn element(self) -> &'static str {
        match self {
            H264Encoder::VaH264 => "vah264enc",
            H264Encoder::VaapiH264 => "vaapih264enc",
            H264Encoder::NvH264 => "nvh264enc",
            H264Encoder::V4l2H264 => "v4l2h264enc",
            H264Encoder::X264 => "x264enc",
            H264Encoder::OpenH264 => "openh264enc",
        }
    }

    /// Preference weight; higher is tried first.
    pub fn priority(self) -> u32 {
        match self {
            H264Encoder::VaH264 => 100,
            H264Encoder::NvH264 => 95,
            H264Encoder::VaapiH264 => 90,
            H264Encoder::V4l2H264 => 80,
            H264Encoder::X264 => 50,
            H264Encoder::OpenH264 => 40,
        }
    }

    /// Whether the encoder runs on the graphics card or another device.
    pub fn is_hardware(self) -> bool {
        !matches!(self, H264Encoder::X264 | H264Encoder::OpenH264)
    }

    /// Whether the encoder is on the VA-API stack, where `vapostproc` can
    /// convert and scale on the card.
    pub fn is_va(self) -> bool {
        matches!(self, H264Encoder::VaH264 | H264Encoder::VaapiH264)
    }

    /// The raw video format this encoder prefers on its input.
    ///
    /// Hardware encoders consume NV12 natively; handing them I420 forces an
    /// extra conversion inside the driver.
    pub fn preferred_format(self) -> &'static str {
        if self.is_hardware() { "NV12" } else { "I420" }
    }

    /// Every raw format this encoder takes, as a caps list, so the converter
    /// can pass the capture's own through: NVENC converts BGRA on the card.
    /// Only NVENC's list is verified; the others keep one format, since with a
    /// wrong list the receiver gets nothing.
    pub fn accepted_formats(self) -> &'static str {
        match self {
            H264Encoder::NvH264 => "{ BGRA, BGRx, RGBA, RGBx, NV12 }",
            _ => self.preferred_format(),
        }
    }

    /// The pipeline latency suited to this encoder.
    pub fn pipeline_latency_ms(self) -> u64 {
        match self {
            H264Encoder::OpenH264 => OPENH264_PIPELINE_LATENCY_MS,
            _ => PIPELINE_LATENCY_AUTO,
        }
    }

    /// The encoder element's description, with every low-latency property and
    /// the bitrate in this encoder's own unit.
    pub fn encoder_description(self, cfg: &StreamConfig) -> String {
        let kbps = cfg.scaled_bitrate_kbps();
        // A GOP of `0` asks for no schedule: key frames come when the receiver
        // asks. Only NVENC and x264 were verified; the rest keep a ten-second
        // distance, because a driver that reads `0` as "every frame is an
        // I-frame" would ruin the session.
        let gop = match (cfg.gop(), self) {
            (0, H264Encoder::NvH264) => "-1".to_string(),
            (0, H264Encoder::X264) => "0".to_string(),
            (0, _) => (cfg.fps.max(1) * 10).to_string(),
            (frames, _) => frames.to_string(),
        };
        let cabac = cfg.profile.cabac();
        match self {
            H264Encoder::X264 => {
                let intra = if cfg.intra_refresh { "true" } else { "false" };
                // x264 takes the buffer in milliseconds; without a path's own
                // limit it gets 50 ms, a little under two frames at 30 Hz.
                let vbv = match cfg.vbv_ms() {
                    0 => 50,
                    ms => ms,
                };
                format!(
                    // `threads` is also the number of slices per frame (see
                    // `software_encode_threads`). `sliced-threads=false` would
                    // give one slice but puts x264 back on frame threading,
                    // which declares hundreds of milliseconds of latency.
                    "x264enc name=enc tune=zerolatency speed-preset=ultrafast \
                     rc-lookahead=0 sync-lookahead=0 bframes=0 b-adapt=false \
                     threads={threads} aud=true cabac={cabac} ref=1 \
                     pass=cbr vbv-buf-capacity={vbv} intra-refresh={intra} \
                     key-int-max={gop} bitrate={kbps}",
                    threads = software_encode_threads()
                )
            }
            // The VA-API defaults (VBR and B-frames) reorder frames and add
            // more latency than x264, so both are overridden.
            H264Encoder::VaH264 => {
                let min_qp = match cfg.min_qp {
                    0 => String::new(),
                    qp => format!(" min-qp={qp}"),
                };
                format!(
                    "vah264enc name=enc rate-control=cbr bitrate={kbps} key-int-max={gop} \
                     b-frames=0 ref-frames=1 num-slices=1 target-usage=6 \
                     aud=true cabac={cabac}{min_qp}"
                )
            }
            H264Encoder::VaapiH264 => format!(
                "vaapih264enc name=enc rate-control=cbr bitrate={kbps} keyframe-period={gop} \
                 max-bframes=0 refs=1 num-slices=1 quality-level=7 cabac={cabac} aud=true"
            ),
            // NVENC takes the buffer in kbit, and its default holds a whole
            // second (see `StreamConfig::vbv_frames`). A GPU without this
            // "conditionally available" property would fail to build, so it is
            // written only for a path that asks for it.
            H264Encoder::NvH264 => {
                let vbv = match cfg.vbv_frames {
                    0 => String::new(),
                    frames => format!(
                        "vbv-buffer-size={} ",
                        (u64::from(kbps) * u64::from(frames) / u64::from(cfg.fps.max(1))).max(1)
                    ),
                };
                format!(
                    "nvh264enc name=enc preset=low-latency-hq rc-mode=cbr bitrate={kbps} \
                     {vbv}gop-size={gop} bframes=0 zerolatency=true aud=true"
                )
            }
            // Stateful V4L2 encoders take their settings as `extra-controls`.
            H264Encoder::V4l2H264 => format!(
                "v4l2h264enc name=enc extra-controls=\"controls,h264_profile={v4l2_profile},\
                 h264_i_frame_period={gop},video_bitrate={bps},\
                 repeat_sequence_header=1\"",
                bps = u64::from(kbps) * 1000,
                v4l2_profile = match cfg.profile {
                    // V4L2_MPEG_VIDEO_H264_PROFILE_BASELINE and _HIGH.
                    H264Profile::ConstrainedBaseline => 0,
                    H264Profile::High => 4,
                },
            ),
            // `openh264enc` takes `bitrate` in bit/s.
            H264Encoder::OpenH264 => format!(
                "openh264enc name=enc usage-type=screen rate-control=bitrate \
                 complexity=low scene-change-detection=false \
                 enable-frame-skip=true multi-thread=0 \
                 gop-size={gop} bitrate={bps} max-bitrate={maxbps}",
                bps = u64::from(kbps) * 1000,
                maxbps = u64::from(kbps) * 1200,
            ),
        }
    }
}

/// How many threads the software encoder gets, four at most: x264 cuts a frame
/// into one slice per thread, each slice costs bits, and throughput stops
/// improving after about three.
pub fn software_encode_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(2)
        .clamp(1, 4)
}

/// The name given to the encoder element in every description.
pub const ENCODER_NAME: &str = "enc";

/// The upstream event that makes the encoder's next frame an IDR, with SPS
/// and PPS in front of it, so a receiver can start decoding there.
pub fn force_key_unit() -> gst::Event {
    gst::event::CustomUpstream::new(
        gst::Structure::builder("GstForceKeyUnit")
            .field("all-headers", true)
            .field("running-time", gst::ClockTime::NONE)
            .field("count", 0u32)
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PACED_VBV_FRAMES;

    #[test]
    fn vbv_limit_only_when_asked() {
        // The limit is per path: Miracast, NDI and the browser path ask for
        // none, and their encoder line must not name the property.
        let untouched = StreamConfig {
            encoder: H264Encoder::NvH264,
            ..Default::default()
        };
        let desc = untouched.encoder.encoder_description(&untouched);
        assert!(!desc.contains("vbv-buffer-size"), "{desc}");
        // Not even as an explicit zero: the property is conditionally
        // available, and naming it can cost a GPU its hardware encoder.
        assert!(
            desc.contains("rc-mode=cbr bitrate=10000 gop-size=30"),
            "{desc}"
        );

        let x264 = StreamConfig::default();
        assert!(
            x264.encoder
                .encoder_description(&x264)
                .contains("vbv-buf-capacity=50"),
            "x264 keeps the buffer it has always used"
        );
    }

    #[test]
    fn quantizer_floor_only_when_asked() {
        let mut cfg = StreamConfig {
            encoder: H264Encoder::VaH264,
            ..Default::default()
        };
        assert!(!cfg.encoder.encoder_description(&cfg).contains("min-qp"));
        cfg.min_qp = 32;
        assert!(
            cfg.encoder
                .encoder_description(&cfg)
                .ends_with(" min-qp=32")
        );
    }

    #[test]
    fn key_frames_on_request_only() {
        // A periodic IDR bounds recovery where the receiver cannot ask for one,
        // as on MPEG-TS over HTTP. A Cast receiver asks, and each scheduled
        // IDR, a whole picture in a budget a few frames wide, is softer than
        // its neighbors, so the picture would pulse.
        let direct = StreamConfig {
            fps: 60,
            ..Default::default()
        };
        assert_eq!(direct.gop(), 60, "the default is one second");

        // Nought means no schedule: the encoder decides, and a key frame is
        // produced when the receiver asks. Each encoder spells it its own way,
        // and only the two that could be checked here are told directly.
        let cast = StreamConfig {
            fps: 60,
            gop_seconds: 0,
            encoder: H264Encoder::NvH264,
            ..Default::default()
        };
        assert_eq!(cast.gop(), 0);
        assert!(
            cast.encoder
                .encoder_description(&cast)
                .contains("gop-size=-1"),
            "{}",
            cast.encoder.encoder_description(&cast)
        );
        let x264 = StreamConfig {
            encoder: H264Encoder::X264,
            ..cast
        };
        assert!(
            x264.encoder
                .encoder_description(&x264)
                .contains("key-int-max=0"),
            "{}",
            x264.encoder.encoder_description(&x264)
        );
        // An encoder nobody here can test keeps a finite distance rather than
        // a value a driver might read as "every frame is an I-frame".
        let va = StreamConfig {
            encoder: H264Encoder::VaH264,
            ..cast
        };
        assert!(
            va.encoder
                .encoder_description(&va)
                .contains("key-int-max=600"),
            "{}",
            va.encoder.encoder_description(&va)
        );
    }

    #[test]
    fn rate_control_buffer_is_optional() {
        // The arithmetic is pinned because it crosses two units and getting it
        // wrong shows up only as a picture that takes too long to change.
        let cfg = StreamConfig {
            fps: 30,
            bitrate_kbps: 10_000,
            encoder: H264Encoder::NvH264,
            vbv_frames: PACED_VBV_FRAMES,
            ..Default::default()
        };
        assert_eq!(cfg.vbv_ms(), 100);
        assert!(
            cfg.encoder
                .encoder_description(&cfg)
                .contains("vbv-buffer-size=1000"),
            "{}",
            cfg.encoder.encoder_description(&cfg)
        );

        // And at 60 fps it is still three frames, not twice as much buffer.
        let fast = StreamConfig { fps: 60, ..cfg };
        assert_eq!(fast.vbv_ms(), 50);
        assert!(
            fast.encoder
                .encoder_description(&fast)
                .contains("vbv-buffer-size=500"),
            "{}",
            fast.encoder.encoder_description(&fast)
        );

        // Nought is the default and means the property is never written,
        // which is what every path that hands its frames to a muxer gets.
        const _: () = assert!(
            PACED_VBV_FRAMES >= 2,
            "a one-frame buffer overshoots worse than no limit"
        );
        let untouched = StreamConfig {
            encoder: H264Encoder::NvH264,
            ..Default::default()
        };
        assert_eq!(untouched.vbv_frames, 0);
        assert!(
            !untouched
                .encoder
                .encoder_description(&untouched)
                .contains("vbv-buffer-size"),
            "{}",
            untouched.encoder.encoder_description(&untouched)
        );
    }

    /// The settings of `encoder`'s line, those of V4L2 one by one too.
    fn settings_of(encoder: H264Encoder) -> Vec<String> {
        let cfg = StreamConfig {
            encoder,
            ..Default::default()
        };
        encoder
            .encoder_description(&cfg)
            .split([' ', ','])
            .map(str::to_string)
            .collect()
    }

    /// The bitrate's unit is each element's own: a wrong one sends a thousandth
    /// of the picture, or a thousand times what the network takes.
    #[test]
    fn every_encoder_is_told_ten_megabits() {
        for (encoder, bitrate) in [
            (H264Encoder::X264, "bitrate=10000"),
            (H264Encoder::VaH264, "bitrate=10000"),
            (H264Encoder::VaapiH264, "bitrate=10000"),
            (H264Encoder::NvH264, "bitrate=10000"),
            (H264Encoder::V4l2H264, "video_bitrate=10000000"),
            (H264Encoder::OpenH264, "bitrate=10000000"),
        ] {
            let settings = settings_of(encoder);
            assert!(settings.iter().any(|set| set == bitrate), "{settings:?}");
        }
    }

    #[test]
    fn constant_rate_and_no_b_frames() {
        for (encoder, rate, b_frames) in [
            (H264Encoder::X264, "pass=cbr", "bframes=0"),
            (H264Encoder::VaH264, "rate-control=cbr", "b-frames=0"),
            (H264Encoder::VaapiH264, "rate-control=cbr", "max-bframes=0"),
            (H264Encoder::NvH264, "rc-mode=cbr", "bframes=0"),
        ] {
            let settings = settings_of(encoder);
            for wanted in [rate, b_frames] {
                assert!(settings.iter().any(|set| set == wanted), "{settings:?}");
            }
        }
    }

    #[test]
    fn every_encoder_is_findable_for_monitoring() {
        // The probe that counts frames locates the encoder by name; without
        // the name in the description, the evidence-based fallback could not
        // work.
        for enc in H264Encoder::ALL {
            let cfg = StreamConfig {
                encoder: enc,
                ..Default::default()
            };
            assert!(
                cfg.encoder
                    .encoder_description(&cfg)
                    .contains(&format!("name={ENCODER_NAME}")),
                "{enc:?}"
            );
        }
    }

    #[test]
    fn low_latency_uses_automatic_minimum() {
        // A fixed latency below the pipeline's own minimum leaves the sink
        // receiving data and showing black, so automatic is the default.
        for enc in [
            H264Encoder::X264,
            H264Encoder::VaH264,
            H264Encoder::VaapiH264,
            H264Encoder::NvH264,
        ] {
            assert_eq!(
                enc.pipeline_latency_ms(),
                PIPELINE_LATENCY_AUTO,
                "{enc:?} should use automatic latency"
            );
        }
        // Only openh264 has spikes that justify fixed headroom.
        assert_eq!(
            H264Encoder::OpenH264.pipeline_latency_ms(),
            OPENH264_PIPELINE_LATENCY_MS
        );
        const { assert!(OPENH264_PIPELINE_LATENCY_MS > 0) };
    }

    #[test]
    fn x264_slice_count_is_bounded() {
        // `threads` is also the slice count, and `0` means one per core: on a
        // large machine, a dozen slices a frame that cost bits and buy no
        // throughput.
        let cfg = StreamConfig {
            encoder: H264Encoder::X264,
            ..Default::default()
        };
        let desc = cfg.encoder.encoder_description(&cfg);
        let threads: u32 = desc
            .split("threads=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no thread count in {desc}"));
        assert!(
            (1..=4).contains(&threads),
            "{threads} threads means {threads} slices a frame"
        );

        // The tempting fix for the slice count returns x264 to frame
        // threading, which declares hundreds of milliseconds of latency.
        assert!(
            !desc.contains("sliced-threads"),
            "sliced-threads=false puts x264 on frame threading: {desc}"
        );
    }

    #[test]
    fn hardware_encoders_emit_one_slice() {
        // These take an explicit slice count, so here the interoperability
        // requirement is something we can actually ask for.
        for enc in [H264Encoder::VaH264, H264Encoder::VaapiH264] {
            let cfg = StreamConfig {
                encoder: enc,
                ..Default::default()
            };
            assert!(
                cfg.encoder
                    .encoder_description(&cfg)
                    .contains("num-slices=1"),
                "{enc:?}"
            );
        }
    }

    #[test]
    fn v4l2_high_profile_is_opt_in() {
        let cfg = StreamConfig {
            profile: H264Profile::High,
            ..Default::default()
        };
        assert!(
            H264Encoder::V4l2H264
                .encoder_description(&cfg)
                .contains("h264_profile=4,")
        );
        assert!(
            H264Encoder::V4l2H264
                .encoder_description(&StreamConfig::default())
                .contains("h264_profile=0,")
        );
    }
}
