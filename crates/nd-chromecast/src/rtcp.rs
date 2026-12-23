//! Cast Streaming RTCP, both directions.
//!
//! Outgoing, the sender report: it pairs a wall-clock instant with an RTP
//! timestamp, which is what lets the receiver schedule display and keep audio
//! and video in sync. Incoming, the receiver's compound datagrams: Cast
//! feedback (checkpoint and NACKs) and picture-loss requests, parsed only
//! after the whole datagram validates, since the bytes come off the network.
//!
//! The sender report is standard RTCP (RFC 3550, §6.4.1), as Open Screen
//! serialises it in `sender_report_builder.cc`:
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

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The "Sender Report" RTCP packet type.
const PT_SENDER_REPORT: u8 = 200;
/// First byte: version 2, no padding, zero report blocks.
const RTCP_FIRST_BYTE: u8 = 0b1000_0000;
/// Size of a sender report with no report blocks.
const SENDER_REPORT_SIZE: usize = 28;

/// Seconds between the NTP epoch (1900) and the Unix one (1970).
const NTP_UNIX_OFFSET_SECS: u64 = 2_208_988_800;

/// Converts a system instant into a 64-bit NTP timestamp.
///
/// The high 32 bits are seconds since 1900; the low ones, the fraction of a
/// second.
pub fn ntp_timestamp(at: SystemTime) -> u64 {
    let since_epoch = at.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let seconds = since_epoch.as_secs() + NTP_UNIX_OFFSET_SECS;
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
    // Length in 32-bit words, minus one (RFC 3550 rule).
    let length_words = (SENDER_REPORT_SIZE / 4 - 1) as u16;
    packet.extend_from_slice(&length_words.to_be_bytes());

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
const PT_PAYLOAD_SPECIFIC: u8 = 206;
const PT_EXTENDED_REPORTS: u8 = 207;

/// What one block from the receiver is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ReceiverPacket {
    ReceiverReport,
    /// The receiver lost track and wants a key frame.
    PictureLossIndication,
    /// Cast feedback (checkpoint, NACKs).
    CastFeedback,
    ExtendedReport,
    ReceiverLog,
    Other(u8),
}

/// Whether a block has the length its kind and its own counts call for.
fn has_its_length(block: &[u8]) -> bool {
    let (kind, count) = (block[1], usize::from(block[0] & 0x1f));
    let minimum = match kind {
        PT_SENDER_REPORT => 28 + 24 * count,
        PT_RECEIVER_REPORT => 8 + 24 * count,
        PT_APPLICATION_DEFINED => 12,
        PT_PAYLOAD_SPECIFIC | 205 => 12,
        PT_EXTENDED_REPORTS => 8,
        _ => 4,
    };
    if block.len() < minimum {
        return false;
    }
    match kind {
        PT_PAYLOAD_SPECIFIC if count == 1 => block.len() == 12,
        PT_PAYLOAD_SPECIFIC
            if count == 15 && block.get(12..16) == Some(CAST_IDENTIFIER.as_slice()) =>
        {
            block.len() >= 20 && block.len() >= 20 + usize::from(block[17]) * 4
        }
        PT_EXTENDED_REPORTS => extended_reports_fit(&block[8..]),
        _ => true,
    }
}

/// Whether the reports of an extended report block fill it exactly.
fn extended_reports_fit(mut reports: &[u8]) -> bool {
    while !reports.is_empty() {
        let Some(&[kind, _, high, low]) = reports.first_chunk() else {
            return false;
        };
        let size = (usize::from(u16::from_be_bytes([high, low])) + 1) * 4;
        // Receiver Reference Time Report
        if kind == 4 && size != 12 {
            return false;
        }
        let Some(rest) = reports.get(size..) else {
            return false;
        };
        reports = rest;
    }
    true
}

/// The blocks of a compound datagram, or `None` unless the whole datagram is
/// valid: a valid prefix followed by a truncated block must not acknowledge
/// frames or request IDRs. The slices exclude RTCP padding, legal only on the
/// last block.
fn validated_blocks(packet: &[u8]) -> Option<Vec<&[u8]>> {
    if packet.is_empty() {
        return None;
    }
    let mut blocks = Vec::new();
    let mut offset = 0;
    while offset < packet.len() {
        let header = packet.get(offset..offset + 4)?;
        if header[0] >> 6 != 2 || !(200..=207).contains(&header[1]) {
            return None;
        }
        let words = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let end = offset.checked_add((words + 1) * 4)?;
        let mut block = packet.get(offset..end)?;
        if header[0] & 0x20 != 0 {
            if end != packet.len() {
                return None;
            }
            let padding = usize::from(*block.last()?);
            if padding == 0 || padding > block.len().saturating_sub(4) {
                return None;
            }
            block = &block[..block.len() - padding];
        }
        if !has_its_length(block) {
            return None;
        }
        blocks.push(block);
        offset = end;
    }
    Some(blocks)
}

fn classify_block(block: &[u8]) -> ReceiverPacket {
    match (block[1], block[0] & 0x1f) {
        (PT_RECEIVER_REPORT, _) => ReceiverPacket::ReceiverReport,
        (PT_EXTENDED_REPORTS, _) => ReceiverPacket::ExtendedReport,
        (PT_APPLICATION_DEFINED, _) => ReceiverPacket::ReceiverLog,
        (PT_PAYLOAD_SPECIFIC, 1) => ReceiverPacket::PictureLossIndication,
        (PT_PAYLOAD_SPECIFIC, 15) if block.get(12..16) == Some(CAST_IDENTIFIER.as_slice()) => {
            ReceiverPacket::CastFeedback
        }
        (other, _) => ReceiverPacket::Other(other),
    }
}

/// Whether the datagram carries a picture-loss request from `receiver_ssrc`
/// about `sender_ssrc`: arriving on the session's socket is not enough.
pub(crate) fn picture_loss_for(packet: &[u8], receiver_ssrc: u32, sender_ssrc: u32) -> bool {
    validated_blocks(packet).is_some_and(|blocks| {
        blocks.into_iter().any(|block| {
            classify_block(block) == ReceiverPacket::PictureLossIndication
                && block[4..8] == receiver_ssrc.to_be_bytes()
                && block[8..12] == sender_ssrc.to_be_bytes()
        })
    })
}

/// Identifier word of the Cast feedback block.
const CAST_IDENTIFIER: &[u8; 4] = b"CAST";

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
        let mut ids = vec![self.packet_id];
        for bit in 0..8u16 {
            if self.bitmask & (1 << bit) != 0
                && let Some(id) = self
                    .packet_id
                    .checked_add(bit + 1)
                    .filter(|id| *id != 0xFFFF)
            {
                ids.push(id);
            }
        }
        Some(ids)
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

/// Every Cast feedback block in a datagram: a compound packet can carry one
/// per negotiated track. The receiver sends these many times a second while
/// something is missing, and waits for the resend.
pub(crate) fn parse_cast_feedbacks(packet: &[u8]) -> Vec<CastFeedback> {
    let Some(blocks) = validated_blocks(packet) else {
        return Vec::new();
    };
    let mut feedbacks = Vec::new();
    for block in &blocks {
        if classify_block(block) != ReceiverPacket::CastFeedback || block.len() < 20 {
            continue;
        }
        let receiver_ssrc = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
        let sender_ssrc = u32::from_be_bytes([block[8], block[9], block[10], block[11]]);
        let mut reference_time = None;
        for xr in &blocks {
            if xr[1] != PT_EXTENDED_REPORTS || xr[4..8] != receiver_ssrc.to_be_bytes() {
                continue;
            }
            let mut pos = 8;
            while let Some(report) = xr.get(pos..).and_then(<[u8]>::first_chunk::<12>) {
                if report[0] == 4 {
                    let [_, _, _, _, time @ ..] = *report;
                    reference_time = Some(u64::from_be_bytes(time));
                }
                pos += (usize::from(u16::from_be_bytes([report[2], report[3]])) + 1) * 4;
            }
        }
        let mut nacks = Vec::with_capacity(usize::from(block[17]));
        for loss in block[20..20 + usize::from(block[17]) * 4]
            .as_chunks::<4>()
            .0
        {
            nacks.push(Nack {
                frame_id: loss[0],
                packet_id: u16::from_be_bytes([loss[1], loss[2]]),
                bitmask: loss[3],
            });
        }
        feedbacks.push(CastFeedback {
            receiver_ssrc,
            reference_time,
            sender_ssrc,
            checkpoint_frame_id: block[16],
            playout_delay_ms: u16::from_be_bytes([block[18], block[19]]),
            nacks,
        });
    }
    feedbacks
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

/// The report block about `sender_ssrc` in a datagram from `receiver_ssrc`.
pub(crate) fn report_block_for(
    packet: &[u8],
    receiver_ssrc: u32,
    sender_ssrc: u32,
) -> Option<ReportBlock> {
    let blocks = validated_blocks(packet)?;
    blocks.into_iter().find_map(|block| {
        if classify_block(block) != ReceiverPacket::ReceiverReport
            || block[4..8] != receiver_ssrc.to_be_bytes()
        {
            return None;
        }
        let count = usize::from(block[0] & 0x1f);
        block[8..8 + 24 * count]
            .as_chunks::<24>()
            .0
            .iter()
            .find(|report| report[..4] == sender_ssrc.to_be_bytes())
            .map(|report| ReportBlock {
                last_report: u32::from_be_bytes([report[16], report[17], report[18], report[19]]),
                delay_since_last_report: u32::from_be_bytes([
                    report[20], report[21], report[22], report[23],
                ]),
            })
    })
}

/// The id a receiver report quotes for a sender report: the middle 32 bits of
/// its NTP timestamp.
pub(crate) fn report_id(ntp: u64) -> u32 {
    (ntp >> 16) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every block of a compound datagram, classified.
    fn parse_compound(packet: &[u8]) -> Vec<ReceiverPacket> {
        validated_blocks(packet)
            .unwrap_or_default()
            .into_iter()
            .map(classify_block)
            .collect()
    }

    /// The first block of a fully validated datagram.
    fn classify_receiver_packet(packet: &[u8]) -> Option<ReceiverPacket> {
        validated_blocks(packet)?
            .first()
            .map(|block| classify_block(block))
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
    fn recognises_a_receiver_report() {
        let p = packet(0x81, PT_RECEIVER_REPORT, 7, 28);
        assert_eq!(
            classify_receiver_packet(&p),
            Some(ReceiverPacket::ReceiverReport)
        );
    }

    #[test]
    fn recognises_a_key_frame_request() {
        // Payload-specific with subtype 1 = picture loss indication.
        let p = packet(0x81, PT_PAYLOAD_SPECIFIC, 2, 8);
        assert_eq!(
            classify_receiver_packet(&p),
            Some(ReceiverPacket::PictureLossIndication)
        );
    }

    #[test]
    fn recognises_cast_feedback() {
        // Subtype 15 = Cast feedback (NACKs, checkpoint).
        let mut p = packet(0x8F, PT_PAYLOAD_SPECIFIC, 4, 16);
        p[12..16].copy_from_slice(CAST_IDENTIFIER);
        assert_eq!(
            classify_receiver_packet(&p),
            Some(ReceiverPacket::CastFeedback)
        );
    }

    #[test]
    fn ignores_rtp_on_shared_socket() {
        // Video RTP: payload type 101, outside the RTCP range.
        let mut rtp = vec![0x80, 101];
        rtp.resize(40, 0);
        assert_eq!(classify_receiver_packet(&rtp), None);
    }

    #[test]
    fn ignores_truncated_or_inconsistent_packets() {
        assert_eq!(classify_receiver_packet(&[0x81, 201]), None, "too short");
        // Declares 100 words but is only 8 bytes long.
        let p = packet(0x81, PT_RECEIVER_REPORT, 100, 4);
        assert_eq!(classify_receiver_packet(&p), None, "inconsistent length");
    }

    /// RFC 3550, 6.4 and 6.6, RFC 3611, 3 and RFC 4585, 6.1: what each block
    /// must hold for its fields to be read.
    #[test]
    fn truncated_blocks_are_refused() {
        let whole = [
            block(0x81, PT_RECEIVER_REPORT, 7),
            block(0x81, PT_PAYLOAD_SPECIFIC, 2),
            block(0x80, PT_EXTENDED_REPORTS, 1),
            block(0x80, PT_APPLICATION_DEFINED, 2),
        ];
        for block in whole {
            assert_eq!(parse_compound(&block).len(), 1, "{block:?}");
            let mut other_version = block.clone();
            other_version[0] = 0x40 | block[0] & 0x3F;
            assert!(parse_compound(&other_version).is_empty(), "{block:?}");
            let mut short = block.clone();
            short.truncate(block.len() - 4);
            short[3] -= 1;
            assert!(parse_compound(&short).is_empty(), "{short:?}");
            assert_eq!(report_block_for(&short, 0, 0), None);
            assert!(!picture_loss_for(&short, 0, 0));
        }
        // A report that says it goes on past its block.
        let mut long_report = block(0x80, PT_EXTENDED_REPORTS, 4);
        long_report[8..12].copy_from_slice(&[5, 0, 0, 3]);
        assert!(parse_compound(&long_report).is_empty());
        long_report[11] = 2;
        assert_eq!(parse_compound(&long_report).len(), 1);
        // Blocks whose own length does not fit their kind: a picture-loss
        // request with a word more, Cast feedback cut before its loss count,
        // a reference time report one word short.
        let long_request = block(0x81, PT_PAYLOAD_SPECIFIC, 3);
        let mut cut_feedback = block(0x8F, PT_PAYLOAD_SPECIFIC, 3);
        cut_feedback[12..16].copy_from_slice(CAST_IDENTIFIER);
        let mut short_time = block(0x80, PT_EXTENDED_REPORTS, 3);
        short_time[8..12].copy_from_slice(&[4, 0, 0, 1]);
        for odd in [long_request, cut_feedback, short_time] {
            assert!(parse_compound(&odd).is_empty(), "{odd:?}");
        }
        // Padding that would eat the header.
        let mut padded = block(0xA0, PT_APPLICATION_DEFINED, 2);
        padded[11] = 9;
        assert!(parse_compound(&padded).is_empty());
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

        let blocks = parse_compound(&packet);
        assert_eq!(
            blocks,
            vec![
                ReceiverPacket::ReceiverReport,
                ReceiverPacket::ExtendedReport,
                ReceiverPacket::PictureLossIndication,
                ReceiverPacket::CastFeedback,
                ReceiverPacket::ReceiverLog,
            ]
        );
    }

    #[test]
    fn rejects_truncated_trailing_block() {
        let mut packet = block(0x80, PT_RECEIVER_REPORT, 1);
        // A block that declares more than exists.
        packet.extend_from_slice(&[0x80, PT_PAYLOAD_SPECIFIC, 0xFF, 0xFF]);
        let blocks = parse_compound(&packet);
        assert!(blocks.is_empty());
    }

    #[test]
    fn returns_nothing_for_rtp() {
        let mut rtp = vec![0x80, 101];
        rtp.resize(60, 0);
        assert!(classify_receiver_packet(&rtp).is_none());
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
    fn truncated_loss_list_is_safe() {
        let mut block = feedback_block(1, &[(2, 0, 0)]);
        block.truncate(block.len() - 2);
        // No partial ACK/NACK state may escape a malformed packet.
        assert!(parse_cast_feedback(&block).is_none());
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
        packet.extend(feedback_block(43, &[]));
        let reports = parse_cast_feedbacks(&packet);
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].receiver_ssrc, 100_002);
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
