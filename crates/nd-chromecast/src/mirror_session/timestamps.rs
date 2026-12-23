//! A track's timestamps: from the pipeline's running time to the RTP time
//! base, and the slip that lets a low-latency picture run ahead of the clock
//! of a receiver that plays through Chromium.

use std::time::{Duration, Instant};

use gstreamer as gst;

use nd_core::{NdError, Result};

/// How far video timestamps fall behind capture at first in a low-latency
/// session without audio, on a receiver that mirrors through Chromium
/// ([`crate::mirror::Playback::Chromium`]).
///
/// Chromium plays frames by their RTP timestamp against a clock it starts
/// when playback starts, so the time it takes to start stays as delay for the
/// whole session, and the clock only ever stops: every frame that arrives
/// late adds its lateness for good. Frames stamped behind that clock are
/// shown as soon as they are decoded. A receiver that schedules by the sender
/// report sees no change, since the report's RTP time moves with the frames'.
/// With audio the clock is the audio's, and slipping the picture alone would
/// move it ahead of the sound.
pub(super) const LOW_LATENCY_TIMESTAMP_SLIP: Duration = Duration::from_millis(400);
/// Past the slip, timestamps go on falling behind by this fraction of the
/// time between frames (0.5 %, 5 ms a second), which wins back within
/// seconds what a late frame later adds to Chromium's clock.
pub(super) const TIMESTAMP_DRIFT_DIVISOR: u32 = 200;
/// When the slip starts, after the first frame: once the receiver plays.
pub(super) const TIMESTAMP_SLIP_START: Duration = Duration::from_secs(2);
/// The encoded timestamp in the pipeline's running-time domain.
///
/// x264 and NVENC offset PTS by 1000 hours to allow negative DTS; sending that
/// raw value beside a running-time sender report desynchronises video and
/// audio.
pub(super) fn sample_running_time(sample: &gst::Sample) -> Result<gst::ClockTime> {
    sample
        .buffer()
        .and_then(|buffer| buffer.pts())
        .and_then(|pts| {
            sample
                .segment()?
                .downcast_ref::<gst::ClockTime>()?
                .to_running_time(pts)
        })
        .ok_or_else(|| NdError::Gst("encoded frame has no valid running-time timestamp".into()))
}

/// A running time in a stream's RTP time base. The product is computed in
/// 128 bits: in 64 it overflows after about 57 hours at 90 kHz. The result
/// wraps at 32 bits as RTP timestamps do.
pub(super) fn rtp_ticks(running_ns: u64, time_base: u32) -> u32 {
    (u128::from(running_ns) * u128::from(time_base) / 1_000_000_000) as u32
}

/// How far a track's timestamps are behind its capture.
#[derive(Default)]
pub(super) struct TimestampSlip {
    /// How far they fall behind before they drift; see
    /// [`LOW_LATENCY_TIMESTAMP_SLIP`]. Zero leaves them alone.
    pub(super) target: Duration,
    /// How far they are behind now: a little more with each frame.
    behind: Duration,
    pub(super) first_frame: Option<Instant>,
    /// The previous frame's running time, which bounds the step.
    pub(super) last_pts: Option<gst::ClockTime>,
}

impl TimestampSlip {
    /// Moves on to the frame captured at `pts`, of a track with a frame every
    /// `interval`.
    pub(super) fn advance(&mut self, pts: gst::ClockTime, interval: Duration) {
        let first_frame = *self.first_frame.get_or_insert_with(Instant::now);
        if !self.target.is_zero() && first_frame.elapsed() > TIMESTAMP_SLIP_START {
            // At most half the time since the previous frame, so the
            // timestamps keep rising when frames come in a burst.
            let since_last = self.last_pts.map_or(interval, |last| {
                Duration::from_nanos(pts.saturating_sub(last).nseconds())
            });
            let step = since_last.min(interval);
            self.behind = if self.behind < self.target {
                (self.behind + step / 2).min(self.target)
            } else {
                self.behind + step / TIMESTAMP_DRIFT_DIVISOR
            };
        }
        self.last_pts = Some(pts);
    }

    /// A running time as the RTP timestamps carry it, in nanoseconds.
    pub(super) fn apply(&self, running: gst::ClockTime) -> u64 {
        let behind = u64::try_from(self.behind.as_nanos()).unwrap_or(u64::MAX);
        running.nseconds().saturating_sub(behind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror;

    #[test]
    fn pts_converted_through_segment() {
        gst::init().unwrap();
        let offset = gst::ClockTime::from_seconds(1000 * 3600);
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(offset);
        let mut buffer = gst::Buffer::new();
        buffer
            .get_mut()
            .unwrap()
            .set_pts(offset + gst::ClockTime::from_mseconds(33));
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .segment(&segment)
            .build();
        assert_eq!(
            sample_running_time(&sample).unwrap(),
            gst::ClockTime::from_mseconds(33)
        );
    }

    #[test]
    fn missing_pts_is_an_error() {
        gst::init().unwrap();
        let buffer = gst::Buffer::new();
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .segment(&segment)
            .build();
        assert!(sample_running_time(&sample).is_err());
    }

    #[test]
    fn rtp_ticks_follow_stream_time_base() {
        let second = 1_000_000_000;
        assert_eq!(rtp_ticks(second, mirror::VIDEO_TIME_BASE), 90_000);
        assert_eq!(rtp_ticks(second, mirror::AUDIO_TIME_BASE), 48_000);
        // Past 57 hours the product overflows 64 bits; the result still only
        // wraps at 32 bits, as an RTP timestamp does.
        let three_days = 72 * 3600 * second;
        let exact = 72 * 3600 * 90_000_u64;
        assert_eq!(
            rtp_ticks(three_days, mirror::VIDEO_TIME_BASE),
            (exact % (1 << 32)) as u32
        );
    }
}
