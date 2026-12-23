//! Bounded bursts on a UDP path: packets leave at no more than
//! [`MAX_BURST_BITRATE`] over each [`BURST_INTERVAL`], as Open Screen's sender
//! paces them.
//!
//! Cast mirroring sends each packet through [`BurstPacer::send`]; the Miracast
//! RTP sink waits in [`BurstPacer::wait_for_room`] before each packet.

use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The rate a burst of packets may reach, in bits per second.
///
/// Open Screen's `kDefaultMaxBurstBitrate`, and its header gives the point of
/// pacing: sending in measured bursts lets the operating system "collect many
/// small packets into a short-term buffer", which "can be critical for good
/// performance over shared-medium networks (such as 802.11 WiFi)". It is a
/// ceiling on how fast, never on how much.
///
/// Handing a whole frame to the socket at once overruns the queue the access
/// point keeps for the receiver, and the loss comes back in clusters, in step
/// with the key frames, the largest bursts.
pub const MAX_BURST_BITRATE: usize = 24 * 1024 * 1024;
/// The window the burst ceiling is measured over (Open Screen's
/// `kDefaultBurstInterval`).
pub const BURST_INTERVAL: Duration = Duration::from_millis(10);
/// What one burst window may carry, in bytes.
pub const BURST_BUDGET_BYTES: usize =
    MAX_BURST_BITRATE / 8 * BURST_INTERVAL.as_millis() as usize / 1000;

/// One stream's bounded burst budget.
/// The mutex protects only accounting; neither sleep nor send holds it.
pub struct BurstPacer {
    budget: Mutex<BurstBudget>,
    stop: Arc<AtomicBool>,
}

struct BurstBudget {
    started: Instant,
    bytes: usize,
}

impl BurstBudget {
    fn reserve(&mut self, now: Instant, bytes: usize) -> Duration {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= BURST_INTERVAL {
            self.started = now;
            self.bytes = 0;
        }
        if self.bytes + bytes <= BURST_BUDGET_BYTES {
            self.bytes += bytes;
            Duration::ZERO
        } else {
            BURST_INTERVAL.saturating_sub(now.saturating_duration_since(self.started))
        }
    }
}

impl BurstPacer {
    pub fn new(stop: Arc<AtomicBool>) -> Self {
        Self {
            budget: Mutex::new(BurstBudget {
                started: Instant::now(),
                bytes: 0,
            }),
            stop,
        }
    }

    /// Whether the stop flag has been raised.
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Blocks until `bytes` fit the current window.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when `bytes` is more than a whole window carries, and
    /// `Interrupted` once the stop flag is raised.
    pub fn wait_for_room(&self, bytes: usize) -> io::Result<()> {
        if bytes > BURST_BUDGET_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "packet exceeds pacing budget",
            ));
        }
        loop {
            if self.is_stopped() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "pacing stopped"));
            }
            let wait = self
                .budget
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .reserve(Instant::now(), bytes);
            if wait.is_zero() {
                return Ok(());
            }
            // Small slices make a multi-window keyframe cancellable too.
            std::thread::sleep(wait.min(Duration::from_millis(2)));
        }
    }

    /// Sends `packet` on `socket` once it fits.
    ///
    /// # Errors
    ///
    /// Those of [`Self::wait_for_room`], then the socket's.
    pub fn send(&self, socket: &UdpSocket, packet: &[u8]) -> io::Result<usize> {
        self.wait_for_room(packet.len())?;
        socket.send(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_budget_converts_units() {
        // 24 << 20 bit/s (Open Screen's binary megabit) over 10 ms, in bytes.
        assert_eq!(BURST_BUDGET_BYTES, 31_457);
    }

    #[test]
    fn burst_budget_resets_by_time() {
        let now = Instant::now();
        let mut budget = BurstBudget {
            started: now,
            bytes: 0,
        };
        assert_eq!(budget.reserve(now, BURST_BUDGET_BYTES), Duration::ZERO);
        assert_eq!(budget.reserve(now, 1), BURST_INTERVAL);
        assert_eq!(budget.reserve(now + BURST_INTERVAL, 1), Duration::ZERO);
        assert_eq!(budget.bytes, 1);
    }

    #[test]
    fn stopped_pacer_never_sends_another_packet() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let stop = Arc::new(AtomicBool::new(true));
        let pacer = BurstPacer::new(stop);
        assert_eq!(
            pacer.send(&socket, &[1]).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
