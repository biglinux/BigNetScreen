//! Cast Streaming RTCP, both directions.
//!
//! Outgoing, the sender report: it pairs a wall-clock instant with an RTP
//! timestamp, which is what lets the receiver schedule display and keep audio
//! and video in sync. Incoming, the receiver's compound datagrams: Cast
//! feedback (checkpoint and NACKs) and picture-loss requests, parsed only
//! after the whole datagram validates, since the bytes come off the network.
//!
//! The sender report is standard RTCP (RFC 3550, §6.4.1), as Open Screen
//! serializes it in `sender_report_builder.cc`:
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |V=2|P|    RC   |   PT=SR=200   |            length             |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                         SSRC of sender                        |
//! +=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+=+
//! |              NTP timestamp, most significant word              |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |             NTP timestamp, least significant word              |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                         RTP timestamp                          |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                     sender's packet count                      |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                      sender's octet count                      |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! ```

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The "Sender Report" RTCP packet type.
const PT_SENDER_REPORT: u8 = 200;
/// First byte: version 2, no padding, zero report blocks.
const RTCP_FIRST_BYTE: u8 = 0b1000_0000;
/// Size of a sender report with no report blocks.
const SENDER_REPORT_SIZE: usize = 28;
/// What its length field says: its 32-bit words, minus one.
const SENDER_REPORT_LENGTH: u16 = 6;

/// Seconds between the NTP epoch (1900) and the Unix one (1970).
const NTP_UNIX_OFFSET_SECS: u64 = 2_208_988_800;

/// Converts a system instant into a 64-bit NTP timestamp.
///
/// The high 32 bits are seconds since 1900; the low ones, the fraction of a
/// second.
pub fn ntp_timestamp(at: SystemTime) -> u64 {
    let since_epoch = at.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let seconds = since_epoch.as_secs().wrapping_add(NTP_UNIX_OFFSET_SECS);
    // The fraction uses the 2^32-per-second scale.
    let fraction = (u64::from(since_epoch.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds << 32) | fraction
}

/// A stream's running counters, required by the report.
#[derive(Clone, Copy, Debug, Default)]
pub struct SenderStats {
    pub packets: u32,
    pub octets: u32,
}

impl SenderStats {
    /// Accounts for one packet sent.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the counter itself wraps at 32 bits"
    )]
    pub fn record(&mut self, payload_bytes: usize) {
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(payload_bytes as u32);
    }
}

/// Builds a *sender report* for the given stream.
pub(crate) fn build_sender_report(
    ssrc: u32,
    ntp: u64,
    rtp_timestamp: u32,
    stats: SenderStats,
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(SENDER_REPORT_SIZE);

    packet.push(RTCP_FIRST_BYTE);
    packet.push(PT_SENDER_REPORT);
    packet.extend_from_slice(&SENDER_REPORT_LENGTH.to_be_bytes());

    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(&ntp.to_be_bytes());
    packet.extend_from_slice(&rtp_timestamp.to_be_bytes());
    packet.extend_from_slice(&stats.packets.to_be_bytes());
    packet.extend_from_slice(&stats.octets.to_be_bytes());

    debug_assert_eq!(packet.len(), SENDER_REPORT_SIZE);
    packet
}

/// The RTCP packet types that matter on the return path.
const PT_RECEIVER_REPORT: u8 = 201;
const PT_APPLICATION_DEFINED: u8 = 204;
const PT_TRANSPORT_FEEDBACK: u8 = 205;
const PT_PAYLOAD_SPECIFIC: u8 = 206;
const PT_EXTENDED_REPORTS: u8 = 207;

/// The extended report that carries the receiver's reference time.
const REFERENCE_TIME_REPORT: u8 = 4;

/// What one block from the receiver says.
#[derive(Debug, PartialEq, Eq)]
enum Block<'a> {
    ReceiverReport {
        receiver_ssrc: u32,
        reports: &'a [[u8; 24]],
    },
    /// The receiver lost track and wants a key frame.
    PictureLoss {
        receiver_ssrc: u32,
        sender_ssrc: u32,
    },
    Feedback(CastFeedback),
    ExtendedReport {
        receiver_ssrc: u32,
        reference_time: Option<u64>,
    },
    /// Well formed, and nothing the sender acts on.
    Other,
}

/// A datagram from the receiver, which carries several blocks at once.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CompoundPacket<'a>(Vec<Block<'a>>);

impl<'a> CompoundPacket<'a> {
    /// `None` unless the whole datagram is valid: a valid prefix followed by a
    /// truncated block must not acknowledge frames or request IDRs.
    pub(crate) fn parse(mut packet: &'a [u8]) -> Option<Self> {
        let mut blocks = Vec::new();
        while !packet.is_empty() {
            let [first, kind, length @ ..] = *packet.first_chunk::<4>()?;
            if first >> 6 != 2 {
                return None;
            }
            let (block, rest) = packet.split_at_checked(size_in_bytes(length))?;
            let mut body = block.get(4..)?;
            // Padding, legal only on the last block, counts itself in its last byte.
            if first & 0x20 != 0 {
                let padding = usize::from(*body.last()?);
                if padding == 0 || !rest.is_empty() {
                    return None;
                }
                body = body.get(..body.len().checked_sub(padding)?)?;
            }
            blocks.push(parse_block(kind, first & 0x1f, body)?);
            packet = rest;
        }
        (!blocks.is_empty()).then_some(Self(blocks))
    }

    /// Whether it carries a picture-loss request from `receiver_ssrc` about
    /// `sender_ssrc`: arriving on the session's socket is not enough.
    pub(crate) fn picture_loss_for(&self, receiver_ssrc: u32, sender_ssrc: u32) -> bool {
        self.0.contains(&Block::PictureLoss {
            receiver_ssrc,
            sender_ssrc,
        })
    }

    /// The report block about `sender_ssrc` from `receiver_ssrc`.
    pub(crate) fn report_block_for(
        &self,
        receiver_ssrc: u32,
        sender_ssrc: u32,
    ) -> Option<ReportBlock> {
        let sender_ssrc = sender_ssrc.to_be_bytes();
        self.0
            .iter()
            .filter_map(|block| match block {
                Block::ReceiverReport {
                    receiver_ssrc: from,
                    reports,
                } if *from == receiver_ssrc => Some(*reports),
                _ => None,
            })
            .flatten()
            .find_map(|report| match report.as_chunks::<4>().0 {
                [about, .., last_report, delay] if *about == sender_ssrc => Some(ReportBlock {
                    last_report: u32::from_be_bytes(*last_report),
                    delay_since_last_report: u32::from_be_bytes(*delay),
                }),
                _ => None,
            })
    }

    /// Every Cast feedback block: one per negotiated track. The receiver sends
    /// these many times a second while something is missing, and waits for the
    /// resend.
    pub(crate) fn into_feedbacks(self) -> impl Iterator<Item = CastFeedback> {
        let reference_times: Vec<_> = self
            .0
            .iter()
            .filter_map(|block| match block {
                Block::ExtendedReport {
                    receiver_ssrc,
                    reference_time: Some(time),
                } => Some((*receiver_ssrc, *time)),
                _ => None,
            })
            .collect();
        self.0.into_iter().filter_map(move |block| {
            let Block::Feedback(mut feedback) = block else {
                return None;
            };
            feedback.reference_time = reference_times
                .iter()
                .rfind(|(receiver_ssrc, _)| *receiver_ssrc == feedback.receiver_ssrc)
                .map(|(_, time)| *time);
            Some(feedback)
        })
    }
}

/// The size a length field stands for: 32-bit words, not counting the first.
fn size_in_bytes(length: [u8; 2]) -> usize {
    usize::from(u16::from_be_bytes(length))
        .saturating_add(1)
        .saturating_mul(4)
}

/// One block from what follows its header, or `None` when it is shorter than
/// its kind and `count` (reports, or a subtype) call for.
fn parse_block(kind: u8, count: u8, body: &[u8]) -> Option<Block<'_>> {
    match (kind, count) {
        (PT_SENDER_REPORT, _) => {
            let reports = body.get(24..)?.as_chunks::<24>().0;
            reports.get(..usize::from(count)).map(|_| Block::Other)
        }
        (PT_RECEIVER_REPORT, _) => {
            let (receiver_ssrc, reports) = body.split_first_chunk()?;
            Some(Block::ReceiverReport {
                receiver_ssrc: u32::from_be_bytes(*receiver_ssrc),
                reports: reports.as_chunks().0.get(..usize::from(count))?,
            })
        }
        (PT_PAYLOAD_SPECIFIC, 1) => {
            let (receiver_ssrc, body) = body.split_first_chunk()?;
            Some(Block::PictureLoss {
                receiver_ssrc: u32::from_be_bytes(*receiver_ssrc),
                sender_ssrc: u32::from_be_bytes(body.try_into().ok()?),
            })
        }
        (PT_PAYLOAD_SPECIFIC, 15) if body.get(8..12) == Some(CAST_IDENTIFIER) => {
            cast_feedback(body).map(Block::Feedback)
        }
        (PT_EXTENDED_REPORTS, _) => extended_report(body),
        (PT_APPLICATION_DEFINED | PT_TRANSPORT_FEEDBACK | PT_PAYLOAD_SPECIFIC, _) => {
            (body.len() >= 8).then_some(Block::Other)
        }
        (200..=207, _) => Some(Block::Other),
        _ => None,
    }
}

/// An extended report, whose reports must fill it exactly.
fn extended_report(body: &[u8]) -> Option<Block<'_>> {
    let (receiver_ssrc, mut reports) = body.split_first_chunk()?;
    let mut reference_time = None;
    while !reports.is_empty() {
        let [kind, _, length @ ..] = *reports.first_chunk::<4>()?;
        let (report, rest) = reports.split_at_checked(size_in_bytes(length))?;
        if kind == REFERENCE_TIME_REPORT {
            let [_, _, _, _, time @ ..] = *<&[u8; 12]>::try_from(report).ok()?;
            reference_time = Some(u64::from_be_bytes(time));
        }
        reports = rest;
    }
    Some(Block::ExtendedReport {
        receiver_ssrc: u32::from_be_bytes(*receiver_ssrc),
        reference_time,
    })
}

/// Cast feedback, its reference time left for the datagram's extended report.
fn cast_feedback(body: &[u8]) -> Option<CastFeedback> {
    let (receiver_ssrc, body) = body.split_first_chunk()?;
    let (sender_ssrc, body) = body.split_first_chunk()?;
    let (fixed, losses) = body.split_first_chunk::<8>()?;
    let [_, _, _, _, checkpoint_frame_id, loss_count, delay @ ..] = *fixed;
    let nacks = losses
        .as_chunks::<4>()
        .0
        .get(..usize::from(loss_count))?
        .iter()
        .map(|&[frame_id, high, low, bitmask]| Nack {
            frame_id,
            packet_id: u16::from_be_bytes([high, low]),
            bitmask,
        })
        .collect();
    Some(CastFeedback {
        receiver_ssrc: u32::from_be_bytes(*receiver_ssrc),
        reference_time: None,
        sender_ssrc: u32::from_be_bytes(*sender_ssrc),
        checkpoint_frame_id,
        playout_delay_ms: u16::from_be_bytes(delay),
        nacks,
    })
}

/// Identifier word of the Cast feedback block.
const CAST_IDENTIFIER: &[u8] = b"CAST";

/// A retransmission request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nack {
    /// The requested frame (id truncated to 8 bits, as on the wire).
    pub frame_id: u8,
    /// The first packet. `0xFFFF` means the whole frame.
    pub packet_id: u16,
    /// Bitmap of the 8 packets following `packet_id`.
    pub bitmask: u8,
}

impl Nack {
    /// Every packet this request covers.
    ///
    /// `None` when the request is for the whole frame.
    pub fn packet_ids(&self) -> Option<Vec<u16>> {
        if self.packet_id == 0xFFFF {
            return None;
        }
        // Up to 0xFFFE, the last id a packet can have.
        let following = (self.packet_id..0xFFFF).skip(1).zip(0..8);
        let requested = following
            .filter(|(_, bit)| self.bitmask & (1 << bit) != 0)
            .map(|(id, _)| id);
        Some(std::iter::once(self.packet_id).chain(requested).collect())
    }
}

/// The contents of a Cast feedback block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CastFeedback {
    /// The receiver that sent this report (must match ANSWER.ssrcs).
    pub receiver_ssrc: u32,
    /// The XR reference timestamp, when sent; reordered feedback is told
    /// apart by it.
    pub reference_time: Option<u64>,
    /// The sender SSRC this feedback refers to.
    ///
    /// Video and audio are separate streams, each with its own SSRC; without
    /// this, one stream's retransmission requests would land on the other.
    pub sender_ssrc: u32,
    /// The last frame the receiver holds complete.
    pub checkpoint_frame_id: u8,
    /// The playout delay the receiver applies at the checkpoint, in ms: how a
    /// sender learns that a change it sent took effect.
    pub playout_delay_ms: u16,
    /// What is missing.
    pub nacks: Vec<Nack>,
}

/// What a receiver report says about one of our streams (RFC 3550, §6.4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReportBlock {
    /// The id of the last sender report the receiver got ([`report_id`]);
    /// zero before it got any.
    pub last_report: u32,
    /// How long the receiver held that report before answering, in 1/65536 s.
    pub delay_since_last_report: u32,
}

/// The id a receiver report quotes for a sender report: the middle 32 bits of
/// its NTP timestamp.
pub(crate) fn report_id(ntp: u64) -> u32 {
    let [_, _, id @ .., _, _] = ntp.to_be_bytes();
    u32::from_be_bytes(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_blocks(packet: &[u8]) -> Option<Vec<Block<'_>>> {
        CompoundPacket::parse(packet).map(|compound| compound.0)
    }

    fn picture_loss_for(packet: &[u8], receiver_ssrc: u32, sender_ssrc: u32) -> bool {
        CompoundPacket::parse(packet)
            .is_some_and(|compound| compound.picture_loss_for(receiver_ssrc, sender_ssrc))
    }

    fn report_block_for(
        packet: &[u8],
        receiver_ssrc: u32,
        sender_ssrc: u32,
    ) -> Option<ReportBlock> {
        CompoundPacket::parse(packet)?.report_block_for(receiver_ssrc, sender_ssrc)
    }

    fn parse_cast_feedbacks(packet: &[u8]) -> Vec<CastFeedback> {
        CompoundPacket::parse(packet)
            .map(|compound| compound.into_feedbacks().collect())
            .unwrap_or_default()
    }

    fn parse_cast_feedback(packet: &[u8]) -> Option<CastFeedback> {
        parse_cast_feedbacks(packet).into_iter().next()
    }

    #[test]
    fn sender_report_has_the_rfc_layout() {
        let stats = SenderStats {
            packets: 1234,
            octets: 567_890,
        };
        let packet = build_sender_report(0xDEAD_BEEF, 0x0123_4567_89AB_CDEF, 90_000, stats);

        assert_eq!(packet.len(), 28);
        assert_eq!(packet[0], 0b1000_0000, "version 2, no padding, RC=0");
        assert_eq!(packet[1], 200, "packet type = SR");
        // Length in 32-bit words minus one: 28/4 - 1 = 6.
        assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), 6);

        assert_eq!(
            u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
            0xDEAD_BEEF
        );
        assert_eq!(
            u64::from_be_bytes(packet[8..16].try_into().unwrap()),
            0x0123_4567_89AB_CDEF
        );
        assert_eq!(
            u32::from_be_bytes(packet[16..20].try_into().unwrap()),
            90_000
        );
        assert_eq!(u32::from_be_bytes(packet[20..24].try_into().unwrap()), 1234);
        assert_eq!(
            u32::from_be_bytes(packet[24..28].try_into().unwrap()),
            567_890
        );
    }

    #[test]
    fn ntp_conversion_uses_the_1900_epoch() {
        // The Unix epoch is second 2_208_988_800 of the NTP scale.
        let ntp = ntp_timestamp(UNIX_EPOCH);
        assert_eq!(ntp >> 32, NTP_UNIX_OFFSET_SECS);
        assert_eq!(ntp & 0xFFFF_FFFF, 0, "no fraction at the exact epoch");
    }

    #[test]
    fn ntp_fraction_spans_32_bits() {
        // Half a second must be exactly half of the fractional scale.
        let half = UNIX_EPOCH + Duration::from_millis(500);
        let ntp = ntp_timestamp(half);
        let fraction = ntp & 0xFFFF_FFFF;
        assert!(
            (fraction as i64 - 0x8000_0000i64).abs() < 1000,
            "unexpected fraction: {fraction:#x}"
        );
    }

    #[test]
    fn ntp_advances_with_time() {
        let earlier = ntp_timestamp(UNIX_EPOCH + Duration::from_secs(10));
        let later = ntp_timestamp(UNIX_EPOCH + Duration::from_secs(11));
        assert!(later > earlier);
        assert_eq!((later >> 32) - (earlier >> 32), 1);
    }

    #[test]
    fn sent_packets_add_up() {
        let mut stats = SenderStats::default();
        stats.record(100);
        stats.record(250);
        assert_eq!(stats.packets, 2);
        assert_eq!(stats.octets, 350);
    }

    fn packet(first: u8, pt: u8, words: u16, extra: usize) -> Vec<u8> {
        let mut p = vec![first, pt];
        p.extend_from_slice(&words.to_be_bytes());
        p.resize(4 + extra, 0);
        p
    }

    #[test]
    fn recognizes_a_receiver_report() {
        let p = packet(0x81, PT_RECEIVER_REPORT, 7, 28);
        assert!(matches!(
            parse_blocks(&p).as_deref(),
            Some([Block::ReceiverReport { .. }])
        ));
    }

    #[test]
    fn recognizes_a_key_frame_request() {
        // Payload-specific with subtype 1 = picture loss indication.
        let p = packet(0x81, PT_PAYLOAD_SPECIFIC, 2, 8);
        assert!(matches!(
            parse_blocks(&p).as_deref(),
            Some([Block::PictureLoss { .. }])
        ));
    }

    #[test]
    fn recognizes_cast_feedback() {
        // Subtype 15 = Cast feedback (NACKs, checkpoint).
        let mut p = packet(0x8F, PT_PAYLOAD_SPECIFIC, 4, 16);
        p[12..16].copy_from_slice(CAST_IDENTIFIER);
        assert!(matches!(
            parse_blocks(&p).as_deref(),
            Some([Block::Feedback(_)])
        ));
    }

    #[test]
    fn ignores_rtp_on_shared_socket() {
        // Video RTP: payload type 101, outside the RTCP range.
        let mut rtp = vec![0x80, 101];
        rtp.resize(40, 0);
        assert_eq!(parse_blocks(&rtp), None);
    }

    #[test]
    fn ignores_truncated_or_inconsistent_packets() {
        assert_eq!(parse_blocks(&[0x81, 201]), None, "too short");
        // Declares 100 words but is only 8 bytes long.
        let p = packet(0x81, PT_RECEIVER_REPORT, 100, 4);
        assert_eq!(parse_blocks(&p), None, "inconsistent length");
    }

    /// RFC 3550, 6.4 and 6.6, RFC 3611, 3 and RFC 4585, 6.1: what each block
    /// must hold for its fields to be read.
    #[test]
    fn truncated_blocks_are_refused() {
        let count = |packet: &[u8]| parse_blocks(packet).map(|blocks| blocks.len());
        let whole = [
            block(0x81, PT_RECEIVER_REPORT, 7),
            block(0x81, PT_PAYLOAD_SPECIFIC, 2),
            block(0x80, PT_EXTENDED_REPORTS, 1),
            block(0x80, PT_APPLICATION_DEFINED, 2),
        ];
        for block in whole {
            assert_eq!(count(&block), Some(1), "{block:?}");
            let mut other_version = block.clone();
            other_version[0] = 0x40 | block[0] & 0x3F;
            assert_eq!(count(&other_version), None, "{block:?}");
            let mut short = block.clone();
            short.truncate(block.len() - 4);
            short[3] -= 1;
            assert_eq!(count(&short), None, "{short:?}");
            assert_eq!(report_block_for(&short, 0, 0), None);
            assert!(!picture_loss_for(&short, 0, 0));
        }
        // A report that says it goes on past its block.
        let mut long_report = block(0x80, PT_EXTENDED_REPORTS, 4);
        long_report[8..12].copy_from_slice(&[5, 0, 0, 3]);
        assert_eq!(count(&long_report), None);
        long_report[11] = 2;
        assert_eq!(count(&long_report), Some(1));
        // Blocks whose own length does not fit their kind: a picture-loss
        // request with a word more, Cast feedback cut before its loss count,
        // a reference time report one word short.
        let long_request = block(0x81, PT_PAYLOAD_SPECIFIC, 3);
        let mut cut_feedback = block(0x8F, PT_PAYLOAD_SPECIFIC, 3);
        cut_feedback[12..16].copy_from_slice(CAST_IDENTIFIER);
        let mut short_time = block(0x80, PT_EXTENDED_REPORTS, 3);
        short_time[8..12].copy_from_slice(&[4, 0, 0, 1]);
        for odd in [long_request, cut_feedback, short_time] {
            assert_eq!(count(&odd), None, "{odd:?}");
        }
        // Padding that would eat the header.
        let mut padded = block(0xA0, PT_APPLICATION_DEFINED, 2);
        padded[11] = 9;
        assert_eq!(count(&padded), None);
    }

    fn block(first: u8, pt: u8, payload_words: u16) -> Vec<u8> {
        let mut b = vec![first, pt];
        b.extend_from_slice(&payload_words.to_be_bytes());
        b.resize(4 + (payload_words as usize) * 4, 0);
        b
    }

    #[test]
    fn walks_every_compound_block() {
        // A real packet from the receiver carries several concatenated
        // blocks; looking only at the first hid the feedback with the NACKs.
        let mut packet = block(0x81, PT_RECEIVER_REPORT, 7);
        packet.extend(block(0x80, PT_EXTENDED_REPORTS, 4));
        packet.extend(block(0x81, PT_PAYLOAD_SPECIFIC, 2)); // PLI
        let mut feedback = block(0x8F, PT_PAYLOAD_SPECIFIC, 5);
        feedback[12..16].copy_from_slice(CAST_IDENTIFIER);
        packet.extend(feedback);
        packet.extend(block(0x82, PT_APPLICATION_DEFINED, 6));

        assert!(matches!(
            parse_blocks(&packet).as_deref(),
            Some([
                Block::ReceiverReport { .. },
                Block::ExtendedReport { .. },
                Block::PictureLoss { .. },
                Block::Feedback(_),
                Block::Other,
            ])
        ));
    }

    #[test]
    fn rejects_truncated_trailing_block() {
        let mut packet = block(0x80, PT_RECEIVER_REPORT, 1);
        // A block that declares more than exists.
        packet.extend_from_slice(&[0x80, PT_PAYLOAD_SPECIFIC, 0xFF, 0xFF]);
        assert_eq!(parse_blocks(&packet), None);
    }

    /// Builds a feedback block the way the receiver sends it.
    fn feedback_block(checkpoint: u8, losses: &[(u8, u16, u8)]) -> Vec<u8> {
        let payload_len = 16 + losses.len() * 4; // excluding the 4-byte header
        let words = (payload_len / 4) as u16;
        let mut b = vec![0x8F, PT_PAYLOAD_SPECIFIC];
        b.extend_from_slice(&words.to_be_bytes());
        b.extend_from_slice(&100_002u32.to_be_bytes()); // receiver ssrc
        b.extend_from_slice(&100_001u32.to_be_bytes()); // sender ssrc
        b.extend_from_slice(CAST_IDENTIFIER);
        b.push(checkpoint);
        b.push(losses.len() as u8);
        b.extend_from_slice(&150u16.to_be_bytes()); // playout delay
        for (frame, packet, mask) in losses {
            b.push(*frame);
            b.extend_from_slice(&packet.to_be_bytes());
            b.push(*mask);
        }
        b
    }

    #[test]
    fn reads_the_checkpoint_and_the_losses() {
        let block = feedback_block(42, &[(43, 5, 0b0000_0011), (44, 0, 0)]);
        let feedback = parse_cast_feedback(&block).expect("feedback block");
        assert_eq!(feedback.checkpoint_frame_id, 42);
        assert_eq!(feedback.sender_ssrc, 100_001, "names the stream");
        assert_eq!(feedback.nacks.len(), 2);
        assert_eq!(feedback.nacks[0].frame_id, 43);
        assert_eq!(feedback.nacks[0].packet_id, 5);
        assert_eq!(feedback.nacks[1].frame_id, 44);
        assert_eq!(
            feedback.playout_delay_ms, 150,
            "the delay the receiver applies"
        );
    }

    /// RFC 3550 §6.4.2 layout: report blocks of 24 bytes after the reporter's
    /// SSRC, last sender report and the delay since it in the last two words.
    #[test]
    fn reads_our_streams_report_block() {
        let mut rr = vec![0x82, PT_RECEIVER_REPORT, 0, 13];
        rr.extend_from_slice(&100_002u32.to_be_bytes());
        for (ssrc, lsr, dlsr) in [(7u32, 1u32, 2u32), (100_001, 0xA3B4_C5D6, 0x0001_8000)] {
            rr.extend_from_slice(&ssrc.to_be_bytes());
            rr.extend_from_slice(&[0; 12]);
            rr.extend_from_slice(&lsr.to_be_bytes());
            rr.extend_from_slice(&dlsr.to_be_bytes());
        }
        let mut packet = rr.clone();
        packet.extend_from_slice(&feedback_block(1, &[]));
        assert_eq!(
            report_block_for(&packet, 100_002, 100_001),
            Some(ReportBlock {
                last_report: 0xA3B4_C5D6,
                delay_since_last_report: 0x0001_8000,
            })
        );
        assert_eq!(
            report_block_for(&packet, 100_004, 100_001),
            None,
            "another reporter"
        );
        assert_eq!(
            report_block_for(&packet, 100_002, 9),
            None,
            "another stream"
        );
        assert_eq!(
            report_block_for(&rr[..rr.len() - 4], 100_002, 100_001),
            None,
            "truncated"
        );
        assert_eq!(
            report_id(0x0192_a3b4_c5d6_e7f8),
            0xa3b4_c5d6,
            "Open Screen's id"
        );
    }

    #[test]
    fn bitmask_expands_to_following_packets() {
        // bits 0 and 1 flag packets 6 and 7 in addition to 5.
        let nack = Nack {
            frame_id: 1,
            packet_id: 5,
            bitmask: 0b0000_0011,
        };
        assert_eq!(nack.packet_ids(), Some(vec![5, 6, 7]));

        let nack = Nack {
            frame_id: 1,
            packet_id: 5,
            bitmask: 0b1000_0000,
        };
        assert_eq!(nack.packet_ids(), Some(vec![5, 13]));
    }

    #[test]
    fn whole_frame_request_lists_no_packets() {
        let nack = Nack {
            frame_id: 9,
            packet_id: 0xFFFF,
            bitmask: 0,
        };
        assert_eq!(nack.packet_ids(), None, "0xFFFF = the whole frame");
    }

    #[test]
    fn finds_feedback_in_compound_packet() {
        // Feedback rarely arrives alone.
        let mut packet = vec![0x81, PT_RECEIVER_REPORT, 0x00, 0x07];
        packet.resize(32, 0);
        packet.extend(feedback_block(7, &[(8, 0, 0)]));
        let feedback = parse_cast_feedback(&packet).expect("feedback in the compound packet");
        assert_eq!(feedback.checkpoint_frame_id, 7);
    }

    #[test]
    fn ignores_psfb_without_cast_word() {
        // A key-frame request is payload-specific too, but carries no "CAST"
        // and must not be read as feedback.
        let mut pli = vec![0x81, PT_PAYLOAD_SPECIFIC, 0x00, 0x02];
        pli.resize(12, 0);
        assert_eq!(parse_cast_feedback(&pli), None);
    }

    #[test]
    fn malformed_tails_rejected_atomically() {
        let valid = feedback_block(42, &[(43, 1, 3)]);
        for end in 0..valid.len() {
            assert!(parse_cast_feedback(&valid[..end]).is_none(), "prefix {end}");
        }
        let mut packet = valid.clone();
        packet.push(0);
        assert!(parse_cast_feedback(&packet).is_none());
        let mut packet = valid;
        packet[17] = 255;
        assert!(parse_cast_feedback(&packet).is_none());
    }

    #[test]
    fn only_fmt_fifteen_is_cast_feedback() {
        let mut packet = feedback_block(42, &[]);
        packet[0] = 0x82;
        assert!(parse_cast_feedback(&packet).is_none());
    }

    #[test]
    fn padding_must_be_final_and_nonzero() {
        let mut packet = feedback_block(42, &[]);
        packet[0] |= 0x20;
        packet[3] += 1;
        packet.extend_from_slice(&[0, 0, 0, 4]);
        assert_eq!(
            parse_cast_feedback(&packet).unwrap().checkpoint_frame_id,
            42
        );
        // The last one is longer than the block that carries it.
        for padding in [0, 255] {
            let mut bad = packet.clone();
            *bad.last_mut().unwrap() = padding;
            assert!(parse_cast_feedback(&bad).is_none(), "{padding}");
        }
        packet.extend(feedback_block(43, &[]));
        assert!(parse_cast_feedback(&packet).is_none());
    }

    #[test]
    fn feedback_keeps_ssrc_and_tracks() {
        let mut packet = feedback_block(42, &[]);
        let mut audio = feedback_block(43, &[]);
        audio[4..8].copy_from_slice(&100_004u32.to_be_bytes());
        audio[8..12].copy_from_slice(&100_003u32.to_be_bytes());
        packet.extend(audio);
        let read: Vec<_> = parse_cast_feedbacks(&packet)
            .iter()
            .map(|of| (of.receiver_ssrc, of.sender_ssrc, of.checkpoint_frame_id))
            .collect();
        assert_eq!(read, [(100_002, 100_001, 42), (100_004, 100_003, 43)]);
    }

    #[test]
    fn reference_time_from_matching_xr() {
        // RFC 3611 4.4: an XR header, its SSRC, then a Receiver Reference
        // Time block (type 4, two words) holding a 64-bit NTP timestamp.
        let xr = |ssrc: u32, ntp: u64| {
            let mut b = vec![0x80, PT_EXTENDED_REPORTS, 0, 4];
            b.extend_from_slice(&ssrc.to_be_bytes());
            b.extend_from_slice(&[4, 0, 0, 2]);
            b.extend_from_slice(&ntp.to_be_bytes());
            b
        };
        let mut packet = xr(7, 1);
        packet.extend(xr(100_002, 0x0123_4567_89ab_cdef));
        packet.extend(feedback_block(42, &[]));
        let feedback = parse_cast_feedback(&packet).expect("feedback block");
        assert_eq!(feedback.reference_time, Some(0x0123_4567_89ab_cdef));

        let mut other_receiver = xr(7, 1);
        other_receiver.extend(feedback_block(42, &[]));
        let feedback = parse_cast_feedback(&other_receiver).expect("feedback block");
        assert_eq!(feedback.reference_time, None);
    }

    #[test]
    fn nack_bitmap_stops_before_wrap() {
        let nack = Nack {
            frame_id: 0,
            packet_id: 0xfffe,
            bitmask: 0xff,
        };
        assert_eq!(nack.packet_ids(), Some(vec![0xfffe]));
    }

    #[test]
    fn pli_is_scoped_to_both_ssrcs() {
        let mut packet = vec![0x81, PT_PAYLOAD_SPECIFIC, 0, 2];
        packet.extend_from_slice(&100_002u32.to_be_bytes());
        packet.extend_from_slice(&100_001u32.to_be_bytes());
        assert!(picture_loss_for(&packet, 100_002, 100_001));
        assert!(!picture_loss_for(&packet, 100_004, 100_001));
        assert!(!picture_loss_for(&packet, 100_002, 100_003));
    }
}
