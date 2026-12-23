//! The ceiling the Cast pacer puts on video. The pacer itself is shared with
//! Miracast: [`nd_core::pacing`]. Video and its repairs share one, audio has
//! its own (see [`super::track_senders`]).

use nd_core::pacing::MAX_BURST_BITRATE;

/// The most video the sender can actually push, in kbit/s.
///
/// The burst budget resets at each window and unspent room does not carry, so
/// [`MAX_BURST_BITRATE`] caps the average rate too. Asking the encoder for
/// more than the pacer drains buys no detail: the surplus piles up in front of
/// the socket and the picture falls further behind for as long as the session
/// runs.
///
/// An eighth is left free: a stream that fills the pacer exactly has no room
/// to resend a lost packet without adding backlog it can never drain, and the
/// RTP and Cast headers and the sender reports come out of the same budget.
/// Audio has a pacer of its own and takes none of it. Not more than an eighth,
/// so the cap still clears 1440p60's table bitrate and holds only 2160p60.
pub(crate) const MAX_VIDEO_BITRATE_KBPS: u32 = MAX_BURST_BITRATE as u32 / 1000 / 8 * 7;

#[cfg(test)]
mod tests {
    use super::*;
    use nd_core::pacing::{BURST_BUDGET_BYTES, BURST_INTERVAL};

    #[test]
    fn encoder_rate_fits_pacer_drain() {
        // The table asks 30 Mbit for 2160p60 against a pacer that drains 24:
        // the surplus would queue in front of the socket for the whole session.
        let pacer_kbps =
            (BURST_BUDGET_BYTES * 8) as u32 * (1000 / BURST_INTERVAL.as_millis() as u32) / 1000;
        for (width, height) in [
            (640, 480),
            (1280, 720),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ] {
            for fps in [30, 60] {
                let cfg = nd_core::pipeline::StreamConfig {
                    width,
                    height,
                    fps,
                    bitrate_kbps: 0,
                    ..Default::default()
                };
                let asked = crate::mirror::cast_bitrate_kbps(&cfg);
                assert!(
                    asked < pacer_kbps,
                    "{width}x{height}@{fps} asks {asked} kbps against a {pacer_kbps} kbps pacer"
                );
            }
        }
        // And the cap has to be what is doing the holding, not a table that
        // happens to stay small.
        let uncapped = nd_core::pipeline::StreamConfig {
            width: 3840,
            height: 2160,
            fps: 60,
            bitrate_kbps: 0,
            ..Default::default()
        };
        assert!(uncapped.scaled_bitrate_kbps() > MAX_VIDEO_BITRATE_KBPS);
        assert_eq!(
            crate::mirror::cast_bitrate_kbps(&uncapped),
            MAX_VIDEO_BITRATE_KBPS
        );
        // 1440p60 asks 21 Mbit and works; the cap must not start holding it.
        let works = nd_core::pipeline::StreamConfig {
            width: 2560,
            height: 1440,
            fps: 60,
            bitrate_kbps: 0,
            ..Default::default()
        };
        assert_eq!(
            crate::mirror::cast_bitrate_kbps(&works),
            works.scaled_bitrate_kbps()
        );
    }

    #[test]
    fn video_frame_fills_a_window() {
        // A window holds about one average video frame (31250 bytes at 1080p60
        // and 15 Mbit), so an Opus packet queued behind video would wait a
        // window or more: why audio has a pacer of its own.
        let window_bytes = BURST_BUDGET_BYTES;
        let average_video_frame = 15_000_000 / 8 / 60;
        assert!(
            average_video_frame * 10 > window_bytes * 9,
            "a video frame no longer fills a burst window: \
             {average_video_frame} against {window_bytes}"
        );
        // An Opus packet is three orders of magnitude smaller and arrives once
        // per window. It cannot congest a 24 Mbit/s ceiling.
        let opus_packet = 128_000 / 8 / 100;
        assert!(opus_packet * 50 < window_bytes, "{opus_packet}");
    }
}
