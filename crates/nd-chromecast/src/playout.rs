//! The playout delay of a low-latency mirroring session, following the link.
//!
//! The playout delay is how long after capture a receiver may wait for a
//! frame's missing packets, and, on receivers that schedule by it, when the
//! frame is shown. Chromium's receiver on Google TV shows frames by their own
//! timestamps instead (see `LOW_LATENCY_TIMESTAMP_SLIP` in the sender), and
//! there the delay only bounds repair and the sender's frames in flight. The
//! OFFER sets the delay; the sender can move it mid-session, in either
//! direction, with the adaptive-latency extension on a frame's first packet
//! ([`crate::rtp::Frame::new_playout_delay_ms`]).
//!
//! In the low-latency profile on Chromium the session starts at
//! [`nd_core::latency::LOW_PLAYOUT_DELAY_MS`] and then follows the slowest
//! acknowledgement of each window, which holds the path, the receiver's turn
//! and any loss repair: the delay goes up at once when a frame takes longer
//! than the delay leaves room for, and comes down slowly while none does. A
//! step down that the link then refuses doubles the wait before the next one,
//! so a link at its limit does not saw between two delays.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The lowest delay the control moves to: enough to absorb the jitter of a
/// sender thread waking late. The session may start below it.
const FLOOR_MS: u32 = 20;
/// The highest delay the profile goes to: past it the session is buffered
/// playback, which is the film profile's job.
const CEILING_MS: u32 = 400;
/// The room kept above the slowest acknowledgement.
const MARGIN_MS: u32 = 20;
/// Steady time needed before a step down.
const HOLD: Duration = Duration::from_secs(3);
/// The longest the wait before a step down grows to.
const MAX_HOLD: Duration = Duration::from_secs(48);
/// How far back a step down looks for the slowest acknowledgement.
const NEED_MEMORY: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub(crate) struct PlayoutControl {
    target_ms: u32,
    ceiling_ms: u32,
    /// The delay each recent window needed, newest last.
    needs: VecDeque<(Instant, u32)>,
    last_change: Instant,
    last_down: Option<Instant>,
    hold: Duration,
}

impl PlayoutControl {
    /// `start_ms` is the delay the OFFER asked for; `receiver_max_ms`, the
    /// most the receiver declared it would hold.
    pub(crate) fn new(start_ms: u32, receiver_max_ms: Option<u32>, now: Instant) -> Self {
        Self {
            target_ms: start_ms,
            ceiling_ms: receiver_max_ms
                .map_or(CEILING_MS, |max| max.min(CEILING_MS))
                .max(FLOOR_MS),
            needs: VecDeque::new(),
            last_change: now,
            last_down: None,
            hold: HOLD,
        }
    }

    /// Feeds one window: the slowest acknowledgement in it, and whether the
    /// bitrate control saw congestion. Returns the new delay when it moved.
    pub(crate) fn observe(
        &mut self,
        worst_ack: Option<Duration>,
        congested: bool,
        now: Instant,
    ) -> Option<u32> {
        while self
            .needs
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > NEED_MEMORY)
        {
            self.needs.pop_front();
        }
        let need = worst_ack.map(|wait| {
            let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
            ms.saturating_add(MARGIN_MS)
        });
        if let Some(need) = need {
            self.needs.push_back((now, need));
        }
        if self
            .last_down
            .is_some_and(|down| down == self.last_change && now.duration_since(down) >= HOLD)
        {
            self.hold = HOLD;
        }

        if let Some(need) = need
            && need > self.target_ms
        {
            let raised = round_up(need.saturating_mul(5) / 4).clamp(FLOOR_MS, self.ceiling_ms);
            if raised <= self.target_ms {
                return None;
            }
            if self
                .last_down
                .is_some_and(|down| now.duration_since(down) < self.hold)
            {
                self.hold = (self.hold * 2).min(MAX_HOLD);
            }
            return self.change(raised, now);
        }

        // No acknowledgement measured lately (a still screen sends few
        // frames): nothing says a lower delay would hold.
        if congested || self.needs.is_empty() || now.duration_since(self.last_change) < self.hold {
            return None;
        }
        let recent = self.needs.iter().map(|(_, need)| *need).max().unwrap_or(0);
        let lowered = round_up(recent)
            .max(round_down(self.target_ms * 3 / 4))
            .max(FLOOR_MS);
        if lowered >= self.target_ms {
            return None;
        }
        self.last_down = Some(now);
        self.change(lowered, now)
    }

    fn change(&mut self, target_ms: u32, now: Instant) -> Option<u32> {
        self.target_ms = target_ms;
        self.last_change = now;
        Some(target_ms)
    }
}

/// Up to the next 10 ms.
fn round_up(ms: u32) -> u32 {
    ms.div_ceil(10).saturating_mul(10)
}

/// Down to the previous 10 ms.
fn round_down(ms: u32) -> u32 {
    ms / 10 * 10
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_millis(500);
    /// Windows in one [`HOLD`].
    const HOLD_WINDOWS: u32 = 6;

    fn ack(ms: u64) -> Option<Duration> {
        Some(Duration::from_millis(ms))
    }

    /// Feeds `windows` windows of the same acknowledgement wait.
    fn run(
        control: &mut PlayoutControl,
        now: &mut Instant,
        windows: u32,
        wait_ms: u64,
    ) -> Vec<u32> {
        let mut moves = Vec::new();
        for _ in 0..windows {
            *now += WINDOW;
            moves.extend(control.observe(ack(wait_ms), false, *now));
        }
        moves
    }

    #[test]
    fn clean_link_lowers_the_delay() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, None, now);
        let moves = run(&mut control, &mut now, 120, 15);
        assert_eq!(moves.first(), Some(&70), "a quarter off, after the hold");
        assert_eq!(
            control.target_ms, 40,
            "the slowest ACK plus the margin, rounded"
        );
        assert_eq!(*moves.last().unwrap(), 40);
    }

    #[test]
    fn never_below_the_floor() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, None, now);
        run(&mut control, &mut now, 400, 0);
        assert_eq!(control.target_ms, FLOOR_MS);
    }

    #[test]
    fn slow_frame_raises_the_delay() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(40, None, now);
        now += WINDOW;
        assert_eq!(control.observe(ack(90), false, now), Some(140));
        now += WINDOW;
        assert_eq!(control.observe(ack(90), false, now), None, "already enough");
    }

    #[test]
    fn the_ceiling_holds_the_receivers_limit() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, Some(250), now);
        now += WINDOW;
        assert_eq!(control.observe(ack(900), false, now), Some(250));
        now += WINDOW;
        assert_eq!(control.observe(ack(900), false, now), None);
    }

    #[test]
    fn congestion_holds_the_delay_up() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, None, now);
        for _ in 0..60 {
            now += WINDOW;
            assert_eq!(control.observe(ack(5), true, now), None);
        }
    }

    #[test]
    fn refused_step_doubles_the_wait() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, None, now);
        assert_eq!(run(&mut control, &mut now, HOLD_WINDOWS, 40), vec![70]);
        // The link refuses the lower delay right away.
        now += WINDOW;
        assert_eq!(control.observe(ack(70), false, now), Some(120));
        assert_eq!(control.hold, HOLD * 2);
        // The next step down waits the doubled hold.
        let moves = run(&mut control, &mut now, 2 * HOLD_WINDOWS - 1, 40);
        assert!(moves.is_empty(), "{moves:?}");
        assert_eq!(run(&mut control, &mut now, 1, 40), vec![90]);
    }

    #[test]
    fn lasting_step_resets_the_wait() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(200, None, now);
        control.hold = HOLD * 4;
        assert_eq!(run(&mut control, &mut now, 4 * HOLD_WINDOWS, 10), vec![150]);
        assert_eq!(run(&mut control, &mut now, HOLD_WINDOWS, 10), vec![110]);
        assert_eq!(control.hold, HOLD);
    }

    #[test]
    fn no_acknowledgement_never_lowers_the_delay() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, None, now);
        for _ in 0..4 * HOLD_WINDOWS {
            now += WINDOW;
            assert_eq!(control.observe(None, false, now), None);
        }
    }

    #[test]
    fn floor_outranks_the_receivers_limit() {
        let mut now = Instant::now();
        let mut control = PlayoutControl::new(100, Some(5), now);
        now += WINDOW;
        assert_eq!(control.observe(ack(50), false, now), None);
        assert_eq!(control.ceiling_ms, FLOOR_MS);
    }
}
