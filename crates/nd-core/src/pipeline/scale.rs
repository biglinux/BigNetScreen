//! Sizing the picture for the receiver, and reading back the size the pipeline
//! settled on.
//!
//! Every H.264 path runs the same `videorate ! scale ! capsfilter` stage, built
//! by [`StreamConfig::convert_scale`]. The portal announces sizes in the
//! compositor's coordinate space, so where nothing was promised to the receiver
//! the capsfilter takes a range and the true size is known only once caps are
//! negotiated ([`negotiated_video_size`]).

use std::mem::DropGuard;
use std::sync::Arc;

use gst::prelude::*;
use gstreamer as gst;
use tokio::sync::Notify;

use super::{CAPTURE_SOURCE_NAME, StreamConfig};
use crate::{NdError, Result};

/// The video capsfilter's name, so its size can be read back or narrowed after
/// the pipeline has negotiated.
pub const SCALE_CAPS: &str = "scale-caps";

/// What size to encode at: a size the receiver agreed to, or a ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoTarget {
    /// Encode at this size, for a link that agreed on a mode and refuses
    /// anything else: Miracast's negotiated mode, or a Cast receiver whose
    /// ANSWER declares a decoder smaller than the screen.
    Exact((u32, u32)),
    /// Encode at the capture's size, up to this ceiling, for a link that
    /// promised nothing.
    ///
    /// Under fractional scaling the size the portal announces is not the pixel
    /// size delivered; pinning it would resample every frame.
    UpTo((u32, u32)),
}

impl VideoTarget {
    /// The `width`/`height` fields, fixed or as a range.
    pub fn caps_dimensions(self) -> String {
        match self {
            VideoTarget::Exact((w, h)) => format!("width={w},height={h}"),
            VideoTarget::UpTo((w, h)) => {
                // 4:2:0 H.264 needs even dimensions, including odd-sized windows.
                format!(
                    "width=[2,{},2],height=[2,{},2]",
                    w.max(2) & !1,
                    h.max(2) & !1
                )
            }
        }
    }
}

/// The longest input gap `videorate` fills with repeats, in nanoseconds: well
/// above the capture keepalive, to smooth ordinary jitter. Past it the capture
/// has stalled, and each repeat would pay a full-size scale to show nothing
/// new.
const MAX_DUPLICATION_NS: u64 = 500_000_000;

/// The size the encoder is fed, which the Cast OFFER carries; `None` until the
/// caps are negotiated. Nothing earlier knows it: the portal announces a size
/// in the compositor's space.
pub fn negotiated_video_size(pipeline: &gst::Pipeline) -> Option<(u32, u32)> {
    scaled_pad(pipeline)?
        .current_caps()
        .as_deref()
        .and_then(caps_size)
}

/// Waits for [`negotiated_video_size`], however long the capture takes to show
/// its first picture.
pub async fn measured_video_size(pipeline: &gst::Pipeline) -> (u32, u32) {
    let changed = Arc::new(Notify::new());
    // Callers drop this future and start it again at every turn of a loop.
    let _listening = scaled_pad(pipeline).map(|pad| {
        let changed = changed.clone();
        let handler = pad.connect_caps_notify(move |_| changed.notify_one());
        DropGuard::new((pad, handler), |(pad, handler)| pad.disconnect(handler))
    });
    loop {
        if let Some(size) = negotiated_video_size(pipeline) {
            return size;
        }
        changed.notified().await;
    }
}

fn scaled_pad(pipeline: &gst::Pipeline) -> Option<gst::Pad> {
    pipeline.by_name(SCALE_CAPS)?.static_pad("src")
}

/// Narrows the mirroring capsfilter to one exact size and frame rate, keeping
/// formats, memory and square pixels. Only for a receiver whose ANSWER declares
/// a decoder smaller than the screen; otherwise the capture reaches the encoder
/// untouched.
///
/// # Errors
///
/// [`NdError::Gst`] when `pipeline` has no mirroring capsfilter or the mode is
/// beyond what caps hold.
pub fn pin_video_size(pipeline: &gst::Pipeline, cfg: &StreamConfig) -> Result<()> {
    let filter = pipeline
        .by_name(SCALE_CAPS)
        .ok_or_else(|| NdError::Gst("the mirroring capsfilter is missing".into()))?;
    let beyond = |err| NdError::Gst(format!("mirroring caps: {err}"));
    let width = i32::try_from(cfg.width).map_err(beyond)?;
    let height = i32::try_from(cfg.height).map_err(beyond)?;
    let fps = i32::try_from(cfg.fps).map_err(beyond)?;
    let mut caps = filter.property::<gst::Caps>("caps");
    for structure in caps.make_mut().iter_mut() {
        structure.set("width", width);
        structure.set("height", height);
        structure.set("framerate", gst::Fraction::new(fps, 1));
    }
    filter.set_property("caps", &caps);
    Ok(())
}

/// The size PipeWire delivers, from the capture's own pad.
///
/// When it equals [`negotiated_video_size`], the scaler is a passthrough.
pub fn delivered_capture_size(pipeline: &gst::Pipeline) -> Option<(u32, u32)> {
    let caps = pipeline
        .by_name(CAPTURE_SOURCE_NAME)?
        .static_pad("src")?
        .current_caps()?;
    caps_size(&caps)
}

/// The positive `width` and `height` of fixed video caps.
fn caps_size(caps: &gst::CapsRef) -> Option<(u32, u32)> {
    let structure = caps.structure(0)?;
    let width = u32::try_from(structure.get::<i32>("width").ok()?).ok()?;
    let height = u32::try_from(structure.get::<i32>("height").ok()?).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

impl StreamConfig {
    /// The `videorate ! scale ! capsfilter` stage every H.264 path runs, in
    /// that order so that dropped frames pay for no scaling. On VA-API
    /// `vapostproc` scales on the card, which saves copying every frame to
    /// memory and back.
    pub(super) fn convert_scale(&self, target: VideoTarget) -> String {
        let fmt = self.encoder.accepted_formats();
        let fps = self.fps;
        // `videorate` gives the compositor's variable cadence a fixed rate,
        // which the Cast sender needs to map each encoded frame through its
        // segment; without it frames arrive with no valid running time and the
        // receiver shows black. It holds each frame until the next, the largest
        // delay in the path.
        let rate = format!("videorate max-duplication-time={MAX_DUPLICATION_NS}");
        // `add-borders` is off by default on `vapostproc`, unlike `videoscale`;
        // without it a 16:10 screen is stretched on a 16:9 panel.
        let scale = if self.encoder.is_va() {
            "vapostproc add-borders=true".to_string()
        } else {
            // Converted first: in the 10-bit formats an HEVC film decodes to,
            // `videoscale` fills its borders pink.
            "videoconvert n-threads=0 ! videoscale add-borders=true".to_string()
        };
        // Square pixels, or the borders never appear: with the ratio left
        // open the scaler fills the frame and records the stretch as a pixel
        // shape, which receivers ignore.
        let caps = format!(
            "video/x-raw,format={fmt},{dims},pixel-aspect-ratio=1/1,framerate={fps}/1",
            dims = target.caps_dimensions()
        );
        format!("{rate} ! {scale} ! capsfilter name={SCALE_CAPS} caps=\"{caps}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{
        H264Encoder, PipelineGuard, SQUARE_PIXELS, VideoSource, build_pipeline, init,
        mirror_pipeline_description,
    };

    /// The stage a path that agreed on one mode (Miracast) runs.
    fn exact_stage(cfg: &StreamConfig) -> String {
        cfg.convert_scale(VideoTarget::Exact((cfg.width, cfg.height)))
    }

    /// `pipewiresrc` offers every pixel aspect ratio and fixation took the
    /// minimum, which shrank the picture to 2x2 or overflowed; the second run
    /// feeds that minimum unpinned, as a control.
    #[test]
    fn any_pixel_aspect_keeps_size() {
        init().unwrap();
        let cfg = StreamConfig {
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let negotiated = |aspect: &str, pin: &str| -> Option<(i32, i32)> {
            let description = format!(
                "videotestsrc num-buffers=3 \
                 ! video/x-raw,width=640,height=360,framerate=30/1,\
                 pixel-aspect-ratio={aspect} {pin} ! {} ! fakesink sync=false",
                cfg.convert_scale(VideoTarget::UpTo((1920, 1080)))
            );
            let pipeline = gst::parse::launch(&description)
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
            let guard = PipelineGuard::new(pipeline);
            guard.pipeline().set_state(gst::State::Playing).ok()?;
            let message = guard.pipeline().bus().unwrap().timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            )?;
            if message.type_() != gst::MessageType::Eos {
                return None;
            }
            let caps = guard
                .pipeline()
                .by_name(SCALE_CAPS)?
                .static_pad("src")?
                .current_caps()?;
            let s = caps.structure(0)?;
            Some((s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?))
        };
        assert_eq!(
            negotiated("[1/2147483647,2147483647/1]", &format!("! {SQUARE_PIXELS}")),
            Some((640, 360))
        );
        assert_ne!(
            negotiated("1/2147483647", ""),
            Some((640, 360)),
            "the minimum ratio no longer breaks the ranged scaler; the pin may be redundant"
        );
    }

    #[tokio::test]
    async fn picture_size_is_waited_for() {
        init().unwrap();
        let (pipeline, _) = build_pipeline(
            &format!(
                "videotestsrc ! video/x-raw,width=64,height=48 ! capsfilter name={SCALE_CAPS} ! fakesink"
            ),
            0,
        )
        .unwrap();
        let guard = PipelineGuard::new(pipeline);
        let measured = async {
            tokio::join!(measured_video_size(guard.pipeline()), async {
                guard.pipeline().set_state(gst::State::Playing).unwrap();
            })
        };
        let (size, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), measured)
            .await
            .expect("the size arrives");
        assert_eq!(size, (64, 48));
    }

    #[tokio::test]
    async fn abandoned_size_wait_leaves_no_listener() {
        init().unwrap();
        let (pipeline, _) = build_pipeline(
            &format!("videotestsrc ! capsfilter name={SCALE_CAPS} ! fakesink"),
            0,
        )
        .unwrap();
        let guard = PipelineGuard::new(pipeline);
        let pad = scaled_pad(guard.pipeline()).unwrap();
        let listeners = || {
            let notify = gst::glib::subclass::SignalId::lookup("notify", pad.type_()).unwrap();
            gst::glib::signal::signal_has_handler_pending(
                &pad,
                notify,
                Some(gst::glib::Quark::from_str("caps")),
                true,
            )
        };

        let mut wait = Box::pin(measured_video_size(guard.pipeline()));
        assert!(futures::poll!(&mut wait).is_pending());
        assert!(listeners());
        drop(wait);
        assert!(!listeners());
    }

    /// A window's shape may change after its size was pinned: it gets bars.
    #[test]
    fn pinned_size_keeps_the_other_caps() {
        init().unwrap();
        let cfg = StreamConfig {
            width: 800,
            height: 600,
            fps: 30,
            ..Default::default()
        };
        let offered = StreamConfig { fps: 60, ..cfg };
        let stage = offered.convert_scale(VideoTarget::UpTo((1920, 1080)));
        let filter = &stage[stage.find("capsfilter").unwrap()..];
        let pipeline = gst::parse::launch(&format!("{filter} ! fakesink"))
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let caps = |pipeline: &gst::Pipeline| {
            let filter = pipeline.by_name(SCALE_CAPS).unwrap();
            filter.property::<gst::Caps>("caps")
        };
        let mut expected = caps(&pipeline);
        pin_video_size(&pipeline, &cfg).unwrap();
        let pinned = caps(&pipeline);
        assert_eq!(caps_size(&pinned), Some((800, 600)));
        let rate = pinned
            .structure(0)
            .unwrap()
            .get::<gst::Fraction>("framerate");
        assert_eq!(rate, Ok(gst::Fraction::new(30, 1)));
        for field in ["width", "height", "framerate"] {
            let pinned = pinned.structure(0).unwrap().value(field).unwrap();
            let expected = expected.make_mut().structure_mut(0).unwrap();
            expected.set_value(field, pinned.clone());
        }
        assert!(pinned.is_strictly_equal(&expected), "{pinned}");
    }

    #[test]
    fn ten_bit_film_gets_bars() {
        init().unwrap();
        let cfg = StreamConfig::default();
        let description = format!(
            "videotestsrc num-buffers=1 pattern=white \
             ! video/x-raw,format=P010_10LE,width=320,height=134,pixel-aspect-ratio=1/1,framerate=30/1 \
             ! {} ! videoconvert ! video/x-raw,format=RGB ! appsink name=out",
            cfg.convert_scale(VideoTarget::Exact((320, 180)))
        );
        let pipeline = gst::parse::launch(&description)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let guard = PipelineGuard::new(pipeline);
        guard.pipeline().set_state(gst::State::Playing).unwrap();
        let sample = guard
            .pipeline()
            .by_name("out")
            .unwrap()
            .emit_by_name::<Option<gst::Sample>>(
                "try-pull-sample",
                &[&gst::ClockTime::from_seconds(5)],
            )
            .expect("one frame");
        let frame = sample.buffer().unwrap().map_readable().unwrap();
        // Top left is inside the upper bar; the center is the white picture.
        assert!(frame[..3].iter().all(|&c| c < 24), "bar {:?}", &frame[..3]);
        let center = (90 * 320 + 160) * 3;
        assert!(frame[center..center + 3].iter().all(|&c| c > 200));
    }

    #[test]
    fn videorate_precedes_scaling() {
        let desc = exact_stage(&StreamConfig::default());
        let rate = desc.find("videorate").expect("videorate is mandatory");
        let scale = desc.find("videoscale").expect("videoscale");
        assert!(rate < scale, "videorate must precede videoscale: {desc}");
    }

    #[test]
    fn every_encoder_keeps_cadence_element() {
        // Without `videorate` the Cast receiver shows black.
        for encoder in [
            H264Encoder::NvH264,
            H264Encoder::X264,
            H264Encoder::OpenH264,
            H264Encoder::VaH264,
        ] {
            let stage = StreamConfig {
                encoder,
                fps: 60,
                ..Default::default()
            }
            .convert_scale(VideoTarget::Exact((1280, 720)));
            assert!(stage.contains("videorate"), "{encoder:?}: {stage}");
            assert!(stage.contains("framerate=60/1"), "{encoder:?}: {stage}");
        }
    }

    #[test]
    fn scaling_preserves_aspect_with_borders() {
        // Without `add-borders`, a 16:10 screen comes out stretched on a 16:9
        // panel. `vapostproc`'s default is `false`, so it has to be explicit.
        let desc = exact_stage(&StreamConfig::default());
        assert!(desc.contains("videoscale add-borders=true"), "{desc}");

        let cfg = StreamConfig {
            encoder: H264Encoder::VaH264,
            ..Default::default()
        };
        let desc = exact_stage(&cfg);
        assert!(desc.contains("vapostproc add-borders=true"), "{desc}");
    }

    #[test]
    fn va_path_converts_on_the_gpu() {
        let cfg = StreamConfig {
            encoder: H264Encoder::VaH264,
            ..Default::default()
        };
        let desc = exact_stage(&cfg);
        assert!(desc.contains("vapostproc"), "{desc}");
        assert!(!desc.contains("videoscale"), "{desc}");
        assert!(desc.contains("format=NV12"), "{desc}");
    }

    #[test]
    fn software_path_converts_on_the_cpu() {
        let desc = exact_stage(&StreamConfig::default());
        assert!(desc.contains("videoconvert"), "{desc}");
        assert!(desc.contains("format=I420"), "{desc}");
    }

    #[test]
    fn mirroring_requests_a_ceiling() {
        // A 2560x1440 panel at 110% scale is announced by the portal as
        // 2328x1310 and delivered at 2560x1440. A range lets the capture
        // through at its own size and only bites above the person's ceiling.
        let cfg = StreamConfig {
            width: 2326,
            height: 1308,
            fps: 60,
            encoder: H264Encoder::X264,
            ..Default::default()
        };
        let desc = mirror_pipeline_description(&cfg, &VideoSource::Test, (2560, 1440));
        assert!(
            desc.contains("capsfilter name=scale-caps")
                && desc.contains("width=[2,2560,2],height=[2,1440,2]"),
            "{desc}"
        );
        // The portal's size does not reach the scaler.
        assert!(!desc.contains("width=2326"), "{desc}");
        assert!(!desc.contains("height=1308"), "{desc}");
    }

    #[test]
    fn mirroring_keeps_capture_format() {
        // The portal delivers BGRA and NVENC accepts it; asking for NV12 first
        // spends a CPU pass over every frame on a conversion the card does
        // while encoding.
        let nv = StreamConfig {
            encoder: H264Encoder::NvH264,
            ..Default::default()
        };
        let desc = mirror_pipeline_description(&nv, &VideoSource::Test, (2560, 1440));
        assert!(
            desc.contains("format={ BGRA, BGRx, RGBA, RGBx, NV12 }"),
            "{desc}"
        );

        // Every other encoder keeps the one format it was verified with: a
        // wrong format list shows up as a receiver getting nothing.
        for encoder in [H264Encoder::X264, H264Encoder::VaH264] {
            let cfg = StreamConfig {
                encoder,
                ..Default::default()
            };
            assert_eq!(
                cfg.encoder.accepted_formats(),
                cfg.encoder.preferred_format()
            );
        }
    }
}
