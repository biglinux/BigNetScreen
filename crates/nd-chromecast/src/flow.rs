//! The ACK window of one mirroring track.
//!
//! Cast's wire frame id is eight bits. The expanded, monotonic checkpoint is
//! kept here, and the unacknowledged window never reaches half that range, so
//! a wire id always names one frame. This bounds the protocol; adapting to
//! the link is [`crate::rate`]'s job.
//!
//! It also times the window: when each outstanding frame left, and how long
//! the slowest frame took to be acknowledged, which is what loss repair and
//! the path together cost.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(crate) const MAX_UNACKED_FRAMES: u32 = 120;
const _: () = assert!(MAX_UNACKED_FRAMES < 128, "half the wire's id range");

#[derive(Debug)]
pub(crate) struct AckWindow {
    last_sent: i64,
    checkpoint: i64,
    newest_reference_time: Option<u64>,
    pub(crate) last_progress: Instant,
    /// When each unacknowledged frame was recorded as sent, oldest first.
    unacked_sent: VecDeque<Instant>,
    /// The longest a frame waited for its acknowledgement since the last
    /// [`Self::take_worst_ack`].
    worst_ack: Option<Duration>,
}

impl Default for AckWindow {
    fn default() -> Self {
        Self {
            last_sent: -1,
            checkpoint: -1,
            newest_reference_time: None,
            last_progress: Instant::now(),
            unacked_sent: VecDeque::new(),
            worst_ack: None,
        }
    }
}

impl AckWindow {
    pub(crate) fn pending(&self) -> u32 {
        (self.last_sent - self.checkpoint) as u32
    }

    pub(crate) fn can_send(&self) -> bool {
        self.pending() < MAX_UNACKED_FRAMES
    }

    pub(crate) fn checkpoint(&self) -> i64 {
        self.checkpoint
    }

    /// Records `frame_id` as sent. Called before its first packet leaves, so
    /// a fast ACK cannot arrive for a frame not yet recorded.
    pub(crate) fn sent(&mut self, frame_id: u32) {
        debug_assert!(self.can_send());
        debug_assert_eq!(i64::from(frame_id), self.last_sent + 1);
        // An idle track has no ACK obligation. Start a fresh deadline when
        // the first frame after idle becomes outstanding, not eight seconds
        // after a checkpoint that may belong to an earlier active period.
        let now = Instant::now();
        if self.pending() == 0 {
            self.last_progress = now;
        }
        self.last_sent = i64::from(frame_id);
        self.unacked_sent.push_back(now);
    }

    /// When the oldest unacknowledged frame was sent.
    pub(crate) fn oldest_unacked_sent(&self) -> Option<Instant> {
        self.unacked_sent.front().copied()
    }

    /// The longest acknowledgement wait since the previous call.
    pub(crate) fn take_worst_ack(&mut self) -> Option<Duration> {
        self.worst_ack.take()
    }

    /// Applies a checkpoint from the wire: the byte expands to the most recent
    /// sent id it matches, and a future or reordered one is refused (`false`).
    /// An XR reference time also refuses datagrams a whole 256-frame cycle old.
    pub(crate) fn acknowledge(&mut self, wire: u8, reference_time: Option<u64>) -> bool {
        if let (Some(new), Some(old)) = (reference_time, self.newest_reference_time)
            && new < old
        {
            return false;
        }
        let mut expanded = (self.last_sent & !0xff) | i64::from(wire);
        if expanded > self.last_sent {
            expanded -= 256;
        }
        if expanded < self.checkpoint {
            return false;
        }
        if expanded > self.checkpoint {
            let now = Instant::now();
            self.last_progress = now;
            self.checkpoint = expanded;
            // The oldest frame the checkpoint passed waited longest: the
            // frames behind it were held up by its repair.
            let mut oldest_acked = None;
            while self.unacked_sent.len() > self.pending() as usize {
                let sent = self.unacked_sent.pop_front();
                oldest_acked = oldest_acked.or(sent);
            }
            if let Some(sent) = oldest_acked {
                let waited = now.saturating_duration_since(sent);
                self.worst_ack = Some(self.worst_ack.map_or(waited, |worst| worst.max(waited)));
            }
        }
        if reference_time.is_some() {
            self.newest_reference_time = reference_time;
        }
        true
    }
}

#[cfg(test)]
impl AckWindow {
    /// Makes every unacknowledged frame `by` older.
    pub(crate) fn age(&mut self, by: Duration) {
        for sent in &mut self.unacked_sent {
            *sent = sent.checked_sub(by).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_bounded_without_feedback() {
        let mut window = AckWindow::default();
        for id in 0..MAX_UNACKED_FRAMES {
            assert!(window.can_send());
            window.sent(id);
        }
        assert_eq!(window.pending(), 120);
        assert!(!window.can_send());
        assert!(window.acknowledge(0, None));
        assert_eq!(window.pending(), 119);
        assert!(window.can_send());
    }

    #[test]
    fn times_the_slowest_acknowledgement() {
        let mut window = AckWindow::default();
        for id in 0..3 {
            window.sent(id);
        }
        let now = Instant::now();
        let sent = now.checked_sub(Duration::from_millis(40)).unwrap();
        window.unacked_sent = VecDeque::from([
            sent,
            now.checked_sub(Duration::from_millis(10)).unwrap(),
            now,
        ]);
        assert_eq!(window.oldest_unacked_sent(), Some(sent));
        // Frame 1 arrived quickly, but the checkpoint waited for frame 0.
        assert!(window.acknowledge(1, None));
        let worst = window.take_worst_ack().unwrap();
        assert!(worst >= Duration::from_millis(40), "{worst:?}");
        assert_eq!(window.take_worst_ack(), None);
        assert_eq!(window.unacked_sent.len(), 1);
        assert!(window.acknowledge(2, None));
        assert_eq!(window.oldest_unacked_sent(), None);
    }

    #[test]
    fn idle_track_restarts_frame_timeout() {
        let mut window = AckWindow::default();
        let before = Instant::now();
        window.last_progress = before.checked_sub(Duration::from_secs(60)).unwrap();
        window.sent(0);
        assert!(window.last_progress >= before);
        // More outstanding frames must not keep renewing the timeout.
        let original = window.last_progress;
        window.sent(1);
        assert_eq!(window.last_progress, original);
    }

    #[test]
    fn bogus_acks_make_no_progress() {
        let mut window = AckWindow::default();
        assert!(window.acknowledge(255, None)); // before frame zero
        assert!(!window.acknowledge(0, None));
        for id in 0..100 {
            window.sent(id);
        }
        assert!(!window.acknowledge(100, None)); // not sent yet
        assert!(window.acknowledge(90, None));
        assert_eq!(window.pending(), 9);
        assert!(!window.acknowledge(80, None));
        assert_eq!(window.pending(), 9);
    }

    #[test]
    fn wire_wrap_keeps_window_distances() {
        for last in 120..4096i64 {
            for count in 1..=120i64 {
                let mut window = AckWindow {
                    last_sent: last,
                    checkpoint: last - count,
                    ..Default::default()
                };
                assert!(window.acknowledge((last - 1) as u8, None));
                assert_eq!(window.checkpoint(), last - 1);
                assert_eq!(window.pending(), 1);
                assert!(!window.acknowledge((last - 2) as u8, None));
            }
        }
    }

    #[test]
    fn xr_rejects_packet_a_cycle_old() {
        let mut window = AckWindow {
            last_sent: 1000,
            checkpoint: 990,
            newest_reference_time: Some(500),
            ..Default::default()
        };
        assert!(!window.acknowledge(999u32 as u8, Some(499)));
        assert_eq!(window.pending(), 10);
        assert!(window.acknowledge(999u32 as u8, Some(501)));
        assert_eq!(window.pending(), 1);
    }
}
