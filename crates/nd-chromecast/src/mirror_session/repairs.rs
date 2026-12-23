//! What a track keeps until the receiver acknowledges it, and the packets it
//! resends of that.

use std::collections::{HashSet, VecDeque};
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use nd_core::pacing::{BURST_BUDGET_BYTES, BURST_INTERVAL, BurstPacer};

use super::feedback::NackBatch;
use crate::rtcp::SenderStats;

/// Packets waiting to be resent, across every NACK of the stream.
const MAX_REPAIR_QUEUE: usize = 4096;

/// A frame kept for retransmission. Only the lookup of an incoming NACK uses
/// the wire id's low byte.
pub(super) struct SentFrame {
    pub(super) id: u32,
    /// The encrypted packets.
    pub(super) packets: Vec<Vec<u8>>,
    /// When each packet last left, first send or repair: a request the
    /// receiver made before it could have seen that send is stale.
    pub(super) packet_sent: Vec<Instant>,
}

#[derive(Default)]
pub(super) struct Repairs {
    /// The frames not acknowledged yet, for serving retransmission requests:
    /// the ACK window bounds them well inside the range of the wire's
    /// eight-bit frame id.
    pub(super) history: VecDeque<SentFrame>,
    /// Packets to resend, by frame and place in it.
    queue: VecDeque<(u32, usize)>,
    queued: HashSet<(u32, usize)>,
}

impl Repairs {
    /// Keeps a frame just sent and lets go of those up to `acknowledged`.
    pub(super) fn keep(&mut self, sent: SentFrame, acknowledged: i64) {
        while self
            .history
            .front()
            .is_some_and(|frame| i64::from(frame.id) <= acknowledged)
        {
            self.history.pop_front();
        }
        self.history.push_back(sent);
    }

    pub(super) fn newest_packet(&self) -> Option<&Vec<u8>> {
        self.history.back()?.packets.last()
    }

    /// Queues the packets the receiver lacks, and counts those it asked for
    /// too early.
    ///
    /// A request names every packet the receiver lacks when it writes it,
    /// including packets of a frame still leaving here and repairs still on
    /// the way. A packet sent less than a round trip before the request
    /// arrived is not resent, as in Open Screen's
    /// `SenderImpl::OnReceiverIsMissingPackets`: resending it doubles the
    /// traffic of a frame in flight and reads as loss to [`crate::rate`].
    pub(super) fn request(
        &mut self,
        batches: &[NackBatch],
        acknowledged: i64,
        round_trip: Duration,
    ) -> usize {
        let mut stale = 0;
        // Deduplicate whole-frame and bitmap requests. The work queue keeps
        // full frame ids, so delayed work cannot alias a newer eight-bit id.
        let requests = batches
            .iter()
            .flat_map(|batch| batch.nacks.iter().map(move |nack| (batch.arrival, nack)));
        for (arrival, nack) in requests.take(256) {
            // Not among the unacknowledged: a request the checkpoint overtook.
            let Some(frame) = self.history.iter().find(|frame| {
                i64::from(frame.id) > acknowledged && frame.id as u8 == nack.frame_id
            }) else {
                continue;
            };
            let too_recent = arrival.checked_sub(round_trip).unwrap_or(arrival);
            let ids = nack
                .packet_ids()
                .map(|ids| ids.into_iter().map(usize::from).collect::<Vec<_>>())
                .unwrap_or_else(|| (0..frame.packets.len()).collect());
            for id in ids {
                if self.queue.len() >= MAX_REPAIR_QUEUE {
                    break;
                }
                let Some(sent) = frame.packet_sent.get(id) else {
                    continue;
                };
                if *sent > too_recent {
                    stale += 1;
                    continue;
                }
                let key = (frame.id, id);
                if self.queued.insert(key) {
                    self.queue.push_back(key);
                }
            }
        }
        stale
    }

    /// Resends one burst of the queue and counts its packets. The rest waits
    /// for the next turn, instead of a large whole-frame request starting
    /// again at packet zero.
    pub(super) fn send_burst(
        &mut self,
        acknowledged: i64,
        pacer: &BurstPacer,
        socket: &UdpSocket,
        stats: &mut SenderStats,
    ) -> usize {
        let started = Instant::now();
        let mut bytes = 0;
        let mut sent = 0;
        while bytes + crate::rtp::MAX_PACKET_SIZE <= BURST_BUDGET_BYTES
            && started.elapsed() < BURST_INTERVAL
            && !pacer.is_stopped()
        {
            let Some(key @ (frame_id, id)) = self.queue.pop_front() else {
                break;
            };
            self.queued.remove(&key);
            if i64::from(frame_id) <= acknowledged {
                continue;
            }
            let Some(frame) = self.history.iter_mut().find(|frame| frame.id == frame_id) else {
                continue;
            };
            let Some(packet) = frame.packets.get(id) else {
                continue;
            };
            if pacer.send(socket, packet).is_ok() {
                sent += 1;
                bytes += packet.len();
                stats.record(packet.len().saturating_sub(12));
                frame.packet_sent[id] = Instant::now();
            }
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::Nack;

    /// Frame 0 of `packets` packets, all asked for.
    fn asked_whole(packets: usize) -> Repairs {
        let sent = Instant::now();
        let mut repairs = Repairs::default();
        let frame = SentFrame {
            id: 0,
            packets: vec![vec![0; 20]; packets],
            packet_sent: vec![sent; packets],
        };
        repairs.keep(frame, -1);
        let everything = NackBatch {
            arrival: sent,
            nacks: vec![Nack {
                frame_id: 0,
                packet_id: 0xFFFF,
                bitmask: 0,
            }],
        };
        assert_eq!(repairs.request(&[everything], -1, Duration::ZERO), 0);
        repairs
    }

    #[test]
    fn repair_queue_is_bounded() {
        let repairs = asked_whole(MAX_REPAIR_QUEUE + 1000);
        assert_eq!(repairs.queue.len(), MAX_REPAIR_QUEUE);
    }

    #[test]
    fn acknowledgment_drops_queued_repairs() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(peer.local_addr().unwrap()).unwrap();
        for (acknowledged, resent) in [(-1, 4), (0, 0)] {
            let mut repairs = asked_whole(4);
            let sent = repairs.send_burst(
                acknowledged,
                &BurstPacer::new(Default::default()),
                &socket,
                &mut SenderStats::default(),
            );
            assert_eq!(sent, resent, "acknowledged up to {acknowledged}");
        }
    }
}
