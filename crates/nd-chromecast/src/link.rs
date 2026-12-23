//! What the receiver's reports say about the path one mirroring track takes:
//! the round trip, and the playout delay the receiver applies.
//!
//! The sender thread records each sender report it sends; the feedback thread
//! matches the receiver's reports against them. The round trip is measured
//! and smoothed as Open Screen's `SenderImpl` does it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::rtcp::{ReportBlock, report_id};

/// Sender reports remembered for matching. Video sends one per frame in the
/// low-latency profile, and a receiver report answers one sent up to a round
/// trip earlier: a second at 60 frames a second.
const REMEMBERED_REPORTS: usize = 64;

/// A measurement at or below zero is clock imprecision on a very fast link;
/// Open Screen takes it as 75 µs.
const NEAR_ZERO_ROUND_TRIP: Duration = Duration::from_micros(75);

/// A measurement past this is a confused report, not a path.
const MAX_ROUND_TRIP: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(crate) struct Link {
    /// Recent sender reports: their id and when they left.
    reports: VecDeque<(u32, Instant)>,
    round_trip: Option<Duration>,
    receiver_delay_ms: Option<u16>,
}

impl Link {
    /// Records a sender report carrying `ntp` as it leaves.
    pub(crate) fn report_sent(&mut self, ntp: u64, at: Instant) {
        if self.reports.len() == REMEMBERED_REPORTS {
            self.reports.pop_front();
        }
        self.reports.push_back((report_id(ntp), at));
    }

    /// Measures the round trip from a receiver report that arrived at
    /// `arrival`. A report quoting no sender report, or one this side no
    /// longer remembers, measures nothing.
    pub(crate) fn report_received(&mut self, block: ReportBlock, arrival: Instant) {
        let Some(&(_, sent)) = self
            .reports
            .iter()
            .rev()
            .find(|(id, _)| *id != 0 && *id == block.last_report)
        else {
            return;
        };
        let held = Duration::from_secs_f64(f64::from(block.delay_since_last_report) / 65_536.0);
        let measured = arrival
            .saturating_duration_since(sent)
            .saturating_sub(held)
            .max(NEAR_ZERO_ROUND_TRIP);
        if measured > MAX_ROUND_TRIP {
            return;
        }
        self.round_trip = Some(match self.round_trip {
            None => measured,
            // Fast attack, slow decay: a spike is congestion starting, a dip is
            // usually noise.
            Some(estimate) if measured > estimate => (estimate + measured) / 2,
            Some(estimate) => (estimate * 7 + measured) / 8,
        });
    }

    /// The smoothed round trip, once a receiver report has measured one.
    pub(crate) fn round_trip(&self) -> Option<Duration> {
        self.round_trip
    }

    /// Records the playout delay the receiver reported applying.
    pub(crate) fn set_receiver_delay(&mut self, ms: u16) {
        self.receiver_delay_ms = Some(ms);
    }

    /// The playout delay the receiver last reported applying, in ms.
    pub(crate) fn receiver_delay_ms(&self) -> Option<u16> {
        self.receiver_delay_ms
    }
}

#[cfg(test)]
impl Link {
    /// A link whose round trip is already measured.
    pub(crate) fn with_round_trip(round_trip: Duration) -> Self {
        Self {
            round_trip: Some(round_trip),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::ntp_timestamp;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn report(ntp: u64, held_ms: u32) -> ReportBlock {
        ReportBlock {
            last_report: report_id(ntp),
            delay_since_last_report: held_ms * 65_536 / 1000,
        }
    }

    #[test]
    fn round_trip_excludes_the_receivers_hold() {
        let mut link = Link::default();
        let ntp = ntp_timestamp(UNIX_EPOCH + Duration::from_secs(1_800_000_000));
        let sent = Instant::now();
        link.report_sent(ntp, sent);
        link.report_received(report(ntp, 30), sent + Duration::from_millis(42));
        let rtt = link.round_trip().unwrap();
        assert!(
            rtt.abs_diff(Duration::from_millis(12)) < Duration::from_millis(1),
            "{rtt:?}"
        );
    }

    #[test]
    fn unknown_or_unset_reports_measure_nothing() {
        let mut link = Link::default();
        let sent = Instant::now();
        link.report_sent(ntp_timestamp(SystemTime::now()), sent);
        let later = sent + Duration::from_millis(10);
        link.report_received(
            ReportBlock {
                last_report: 0,
                delay_since_last_report: 0,
            },
            later,
        );
        link.report_received(report(ntp_timestamp(UNIX_EPOCH), 0), later);
        assert_eq!(link.round_trip(), None);
    }

    #[test]
    fn spikes_count_more_than_dips() {
        let mut link = Link::default();
        let start = Instant::now();
        let mut rtt_after = |ntp_secs: u64, rtt_ms: u64| {
            let ntp = ntp_timestamp(UNIX_EPOCH + Duration::from_secs(ntp_secs));
            link.report_sent(ntp, start);
            link.report_received(report(ntp, 0), start + Duration::from_millis(rtt_ms));
            link.round_trip().unwrap()
        };
        assert_eq!(rtt_after(1, 80), Duration::from_millis(80));
        assert_eq!(rtt_after(2, 160), Duration::from_millis(120));
        assert_eq!(rtt_after(3, 40), Duration::from_millis(110));
    }
}
