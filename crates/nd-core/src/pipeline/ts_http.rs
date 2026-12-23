//! The MPEG-TS over HTTP pipeline, for the Cast fallback and DLNA renderers.
//!
//! The stream ends in `multisocketsink`; `crate::stream_server` writes the
//! HTTP headers and then hands it the receiver's socket by name.

use super::{StreamConfig, VideoSource, VideoTarget};

/// How `multisocketsink` positions a client that has just connected.
///
/// `latest-keyframe` would hand over up to a whole GOP of data already sent,
/// which becomes permanent delay because the receiver keeps what it buffered.
/// `next-keyframe` costs a few frames before the first picture and nothing
/// after. `BIGNETSCREEN_CC_SYNC_METHOD` overrides it, for comparison.
fn chromecast_sync_method() -> String {
    std::env::var("BIGNETSCREEN_CC_SYNC_METHOD").unwrap_or_else(|_| "next-keyframe".to_string())
}

/// The maximum resolution sent to a Chromecast.
///
/// The Default Media Receiver decodes H.264 up to 1080p; above that it would
/// need VP9 or HEVC, which this pipeline does not produce.
pub const CHROMECAST_MAX_RESOLUTION: (u32, u32) = (1920, 1080);

/// The `multisocketsink`'s name in the transport-stream pipeline description.
///
/// The HTTP server looks it up by this name to hand it the receiver's socket
/// once the headers are written.
pub const TS_HTTP_SINK_NAME: &str = "cc-sink";

/// The DLNA ceiling while the quality preference is untouched; a safe guess,
/// not a capability the renderer declared.
pub const DLNA_MAX_RESOLUTION: (u32, u32) = (1920, 1080);

/// How much of a DLNA stream the sink keeps for a reader that joins: more
/// than the one-second key frame interval, so the last key frame is there.
const JOIN_HISTORY_NS: u64 = 1_500_000_000;

/// How many bytes the DLNA sink queues for one reader before it drops it:
/// eight seconds of a multiplex padded to `mux_bitrate_bps`, within 1-32 MiB.
pub fn dlna_backlog_bytes(mux_bitrate_bps: u64) -> i64 {
    const FLOOR: i64 = 1_048_576;
    i64::try_from(mux_bitrate_bps).map_or(MAX_BACKLOG_BYTES, |bytes| {
        bytes.clamp(FLOOR, MAX_BACKLOG_BYTES)
    })
}

/// The most a stream queues for a reader that stopped: about 25 seconds of
/// 1080p.
const MAX_BACKLOG_BYTES: i64 = 33_554_432;

/// Builds an H.264 + AAC transport stream for a receiver that fetches it over
/// HTTP: the Cast fallback and every DLNA renderer.
///
/// MPEG-TS is a supported Cast container and the one DLNA profile family a
/// television is certain to have. Short mux and queue batches bound what the
/// sender holds; the receiver may still prebuffer seconds.
///
/// `mux_bitrate_bps` pads the multiplex with null packets to a constant rate;
/// `None`, for Cast, sends only real data. A DLNA renderer needs the padding:
/// some prebuffer a fixed number of bytes, so a stream that compresses well
/// arrives seconds late. Padding to the encoder's target removes most of that
/// delay without spending the network on more null packets.
pub fn ts_http_pipeline_description(
    cfg: &StreamConfig,
    source: &VideoSource,
    target: VideoTarget,
    mux_bitrate_bps: Option<u32>,
) -> String {
    // A DLNA renderer joins at the last key frame, with its tables in front:
    // the muxer writes each table and frame on its own (`alignment=0`),
    // `crate::stream_server` flags the buffers a receiver may start at, and
    // the queue keeps a key frame interval (`time-min`) to start from.
    // MPEG-TS buffers carry no other H.264 DELTA_UNIT flags, so a resync would
    // cut TS packets mid-stream: the backlog is bounded in bytes instead. A
    // DLNA renderer gets what it reads for seconds after Pause, until the
    // session's next poll notices (`dlna_backlog_bytes`); a Chromecast, whose
    // bitrate is not known here, the most any stream may queue. A stalled
    // reader is disconnected (`recover-policy=none` ends it with status
    // "slow") rather than queued for without bound.
    let (alignment, sink_policy) = match mux_bitrate_bps {
        Some(bps) => (
            0,
            format!(
                "sync-method=latest-keyframe time-min={JOIN_HISTORY_NS} recover-policy=none \
                 unit-format=bytes units-max={}",
                dlna_backlog_bytes(u64::from(bps))
            ),
        ),
        None => (
            7,
            format!(
                "sync-method={} recover-policy=none unit-format=bytes units-max={MAX_BACKLOG_BYTES}",
                chromecast_sync_method()
            ),
        ),
    };
    format!(
        "{src} ! {convert} ! {vqueue} ! \
         {enc} ! h264parse config-interval=-1 ! \
         video/x-h264,stream-format=byte-stream,alignment=au ! \
         mpegtsmux name=mux alignment={alignment}{padding} ! \
         queue max-size-buffers=0 max-size-bytes=0 max-size-time=50000000 silent=true ! \
         multisocketsink name={sink} sync=false async=false blocksize=8192 \
         burst-format=buffers {sink_policy} \
         {audio}",
        padding = match mux_bitrate_bps {
            Some(bps) => format!(" bitrate={bps}"),
            None => String::new(),
        },
        src = source.description(),
        convert = cfg.convert_scale(target),
        vqueue = cfg.video_queue(source),
        enc = cfg.encoder_stage(false),
        sink = TS_HTTP_SINK_NAME,
        audio = cfg.audio_branch(source, "mux."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{
        ENCODER_NAME, PipelineGuard, build_pipeline, count_buffers, negotiated_video_size,
    };
    use gstreamer as gst;

    #[test]
    fn dlna_ts_fits_physical_ceiling() {
        use gst::prelude::*;

        for (source, ceiling, expected) in [
            ((2560, 1440), (2560, 1440), (2560, 1440)),
            ((1280, 720), (2560, 1440), (1280, 720)),
            ((2560, 1440), (1920, 1080), (1920, 1080)),
            ((931, 601), (2560, 1440), (930, 600)),
        ] {
            let cfg = StreamConfig {
                width: ceiling.0,
                height: ceiling.1,
                ..Default::default()
            };
            let description = ts_http_pipeline_description(
                &cfg,
                &VideoSource::Test,
                VideoTarget::UpTo(ceiling),
                Some(8_000_000),
            )
            .replacen(
                "videotestsrc is-live=true",
                &format!(
                    "videotestsrc is-live=true ! video/x-raw,width={},height={}",
                    source.0, source.1
                ),
                1,
            );
            let (pipeline, _events) = build_pipeline(&description, cfg.latency_ms()).unwrap();
            let frames = count_buffers(&pipeline, ENCODER_NAME).unwrap();
            let guard = PipelineGuard::new(pipeline);
            guard.pipeline().set_state(gst::State::Playing).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while frames.load(std::sync::atomic::Ordering::Relaxed) == 0
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                frames.load(std::sync::atomic::Ordering::Relaxed) > 0,
                "encoder must produce H.264 for {source:?}"
            );
            assert_eq!(
                negotiated_video_size(guard.pipeline()),
                Some(expected),
                "source={source:?}, ceiling={ceiling:?}"
            );
        }
    }

    #[test]
    fn dlna_backlog_is_eight_seconds() {
        // Eight seconds of `bps` bits a second are `bps` bytes, kept within 1-32 MiB.
        for (bps, bytes) in [
            (0, 1_048_576),
            (1_000_000, 1_048_576),
            (8_000_000, 8_000_000),
            (40_000_000, 33_554_432),
            (u64::MAX, 33_554_432),
        ] {
            assert_eq!(dlna_backlog_bytes(bps), bytes, "{bps} bit/s");
        }
    }

    /// The Cast transport-stream pipeline at 320x240, in READY.
    fn cast_pipeline() -> PipelineGuard {
        let cfg = StreamConfig {
            width: 320,
            height: 240,
            ..Default::default()
        };
        let description = ts_http_pipeline_description(
            &cfg,
            &VideoSource::Test,
            VideoTarget::Exact((320, 240)),
            None,
        );
        PipelineGuard::new(build_pipeline(&description, cfg.latency_ms()).unwrap().0)
    }

    #[test]
    fn cast_sink_is_unsynced() {
        use gst::prelude::*;

        // `sync=true` holds every byte for a whole pipeline latency before
        // the socket; the source is already live.
        let guard = cast_pipeline();
        let sink = guard.pipeline().by_name(TS_HTTP_SINK_NAME).unwrap();
        assert!(!sink.property::<bool>("sync"));
    }

    #[test]
    fn cast_sends_seven_packet_buffers() {
        use gst::prelude::*;
        use std::sync::{Arc, Mutex};

        let guard = cast_pipeline();
        let sink = guard.pipeline().by_name(TS_HTTP_SINK_NAME).unwrap();
        let buffers = Arc::new(Mutex::new(Vec::new()));
        let seen = buffers.clone();
        sink.static_pad("sink").unwrap().add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                let mut seen = seen.lock().unwrap();
                match &info.data {
                    Some(gst::PadProbeData::Buffer(buffer)) => {
                        seen.push(buffer.map_readable().unwrap().to_vec());
                    }
                    Some(gst::PadProbeData::BufferList(list)) => seen.extend(
                        list.iter()
                            .map(|buffer| buffer.map_readable().unwrap().to_vec()),
                    ),
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );
        guard.pipeline().set_state(gst::State::Playing).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while buffers.lock().unwrap().len() < 20 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // The Cast receiver reads seven 188-byte transport packets per
        // buffer, the size of one UDP datagram.
        let buffers = buffers.lock().unwrap();
        assert!(buffers.len() >= 20, "{} buffers", buffers.len());
        for buffer in buffers.iter() {
            assert_eq!(buffer.len(), 7 * 188);
            assert!(buffer.iter().step_by(188).all(|&sync| sync == 0x47));
        }
        let video = gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build();
        let mux = guard.pipeline().by_name("mux").unwrap();
        assert!(
            mux.sink_pads()
                .iter()
                .filter_map(|pad| pad.current_caps())
                .any(|caps| caps.is_subset(&video)),
            "the multiplex must carry H.264 access units in byte-stream"
        );
    }
}
