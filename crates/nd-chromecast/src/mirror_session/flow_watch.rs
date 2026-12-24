//! How regular a track leaves the sender, for the diagnostics of a stutter.

use std::time::{Duration, Instant};

/// The nominal time between two frames.
pub(super) fn video_frame_interval(fps: u32) -> Duration {
    // Round up so timestamp rounding cannot turn two frames into a false gap.
    Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(fps.max(1))))
}

/// Watches how regular the output is.
///
/// It exists to separate two explanations that sound identical to a listener
/// ("the sound stutters"): either the hole comes from the pipeline, and the
/// frames' timestamps jump, or the sender thread was late.
#[derive(Debug, Default)]
pub(super) struct FlowWatch {
    /// The previous frame's timestamp (ns).
    last_pts_ns: Option<u64>,
    /// The previous send's instant.
    last_send: Option<Instant>,
    /// Frames sent since the last report.
    frames: u64,
    /// Timestamp jumps larger than twice the expected interval.
    pts_jumps: u64,
    /// The largest jump observed, in ms.
    worst_pts_jump_ms: u64,
    /// The largest wall-clock gap between two sends, in ms.
    ///
    /// Expect this above the frame interval: [`nd_core::pacing::BurstPacer`]
    /// spreads a key frame over several windows, holding back the send that
    /// follows it. A high number with `pts_jumps = 0` is pacing at work, not a
    /// late thread.
    worst_send_gap_ms: u64,
}

impl FlowWatch {
    /// Records a frame. `expected` is the nominal interval between frames.
    pub(super) fn record(&mut self, pts_ns: u64, expected: Duration) {
        let now = Instant::now();
        if let Some(prev) = self.last_pts_ns {
            let delta = pts_ns.saturating_sub(prev);
            let limit = expected.as_nanos() as u64 * 2;
            if delta > limit {
                self.pts_jumps += 1;
                self.worst_pts_jump_ms = self.worst_pts_jump_ms.max(delta / 1_000_000);
            }
        }
        if let Some(prev) = self.last_send {
            let gap = now.duration_since(prev).as_millis() as u64;
            self.worst_send_gap_ms = self.worst_send_gap_ms.max(gap);
        }
        self.last_pts_ns = Some(pts_ns);
        self.last_send = Some(now);
        self.frames += 1;
    }

    /// Returns the accumulated figures and restarts the count.
    pub(super) fn take(&mut self) -> (u64, u64, u64, u64) {
        let out = (
            self.frames,
            self.pts_jumps,
            self.worst_pts_jump_ms,
            self.worst_send_gap_ms,
        );
        self.frames = 0;
        self.pts_jumps = 0;
        self.worst_pts_jump_ms = 0;
        self.worst_send_gap_ms = 0;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_gap_follows_video_fps() {
        for (fps, expected_jumps) in [(24, 0), (30, 0), (60, 1)] {
            let mut flow = FlowWatch::default();
            let interval = video_frame_interval(fps);
            flow.record(0, interval);
            flow.record(50_000_000, interval);
            assert_eq!(flow.pts_jumps, expected_jumps, "{fps} fps");
        }
    }

    #[test]
    fn flow_tolerates_timestamp_rounding() {
        for fps in [24, 30, 60, 120, 144] {
            let mut flow = FlowWatch::default();
            let interval = video_frame_interval(fps);
            for frame in [0, 2, 4, 6, 8] {
                flow.record(frame * 1_000_000_000 / u64::from(fps), interval);
            }
            assert_eq!(flow.pts_jumps, 0, "{fps} fps");
        }
        assert_eq!(video_frame_interval(0), Duration::from_secs(1));
    }

    #[test]
    fn flow_keeps_opus_ten_millisecond_cadence() {
        let mut flow = FlowWatch::default();
        let interval = Duration::from_millis(10);
        for pts in [0, 10_000_000, 30_000_000] {
            flow.record(pts, interval);
        }
        assert_eq!(flow.pts_jumps, 0);
        flow.record(60_000_000, interval);
        assert_eq!(flow.pts_jumps, 1);
        assert_eq!(flow.worst_pts_jump_ms, 30);
    }
}
