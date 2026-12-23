//! Where a DLNA reader can join the transport stream: at a key frame, behind the
//! tables that describe it.

use std::sync::{Mutex, MutexGuard};

use gst::prelude::*;
use gstreamer as gst;

/// Makes every key frame of a DLNA stream a place a reader can start, for
/// `multisocketsink`'s `sync-method=latest-keyframe`.
///
/// A television's first connections last a few tens of milliseconds and are
/// how it recognises the stream: one that starts mid-picture, or before any
/// video, makes it give up. The muxer pushes each table or frame as a list of
/// 188-byte packets; each list becomes one buffer (`multisocketsink` walks a
/// slow reader's whole queue for every buffer, so tens of thousands of packets
/// would stall the pipeline). A buffer that opens a key frame gets the PAT
/// and PMT last seen in front of it and is the only kind without
/// `DELTA_UNIT`. The muxer's own `HEADER` flags come off: `multisocketsink`
/// would drop those buffers instead of sending them.
pub(super) fn mark_join_points(sink: &gst::Element) {
    let Some(pad) = sink.static_pad("sink") else {
        return;
    };
    let tables = Mutex::new(Tables::default());
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, info| {
            let joined = match &info.data {
                Some(gst::PadProbeData::Buffer(buffer)) => {
                    join_buffers(std::iter::once(buffer.as_ref()))
                }
                Some(gst::PadProbeData::BufferList(list)) => join_buffers(list.iter()),
                _ => return gst::PadProbeReturn::Ok,
            };
            let buffer = lock_tables(&tables).mark(joined);
            info.data = Some(match &info.data {
                Some(gst::PadProbeData::BufferList(_)) => {
                    let mut single = gst::BufferList::new_sized(1);
                    single
                        .get_mut()
                        .expect("a new list is writable")
                        .add(buffer);
                    gst::PadProbeData::BufferList(single)
                }
                _ => gst::PadProbeData::Buffer(buffer),
            });
            gst::PadProbeReturn::Ok
        },
    );
}

/// The packets of `buffers` as one buffer, timed like the first.
fn join_buffers<'a>(buffers: impl Iterator<Item = &'a gst::BufferRef>) -> gst::Buffer {
    let mut data = Vec::new();
    let mut timing = None;
    for buffer in buffers {
        timing.get_or_insert((buffer.pts(), buffer.dts()));
        if let Ok(map) = buffer.map_readable() {
            data.extend_from_slice(&map);
        }
    }
    let mut joined = gst::Buffer::from_mut_slice(data);
    if let Some((pts, dts)) = timing {
        let writable = joined.get_mut().expect("a new buffer is writable");
        writable.set_pts(pts);
        writable.set_dts(dts);
    }
    joined
}

/// The last PAT and PMT packets, put in front of each key frame.
#[derive(Default)]
struct Tables {
    pat: Option<Vec<u8>>,
    pmt: Option<(u16, Vec<u8>)>,
}

impl Tables {
    /// Remembers the tables in `buffer`, and makes a buffer that opens a key
    /// frame a join point: tables of its own when they come first, or else the
    /// last ones put in front, even of tables the buffer repeats further in.
    /// Every other buffer becomes `DELTA_UNIT`. Null and PCR-only packets do
    /// not count: a padded multiplex writes them ahead of a frame in the same
    /// buffer.
    fn mark(&mut self, buffer: gst::Buffer) -> gst::Buffer {
        let mut key_frame = None;
        if let Ok(map) = buffer.map_readable() {
            let packets: Vec<&[u8]> = map
                .as_chunks::<TS_PACKET>()
                .0
                .iter()
                .map(|packet| packet.as_slice())
                .take_while(|packet| packet[0] == 0x47)
                .collect();
            let mut opens_with_tables = false;
            let mut filler_only = true;
            for (index, packet) in packets.iter().enumerate() {
                let pid = ts_pid(packet);
                if pid == 0 {
                    if let Some(pmt_pid) = pmt_pid(packet) {
                        self.pmt.take_if(|(pid, _)| *pid != pmt_pid);
                        self.pmt.get_or_insert((pmt_pid, Vec::new()));
                    }
                    self.pat = Some(packet.to_vec());
                    opens_with_tables |= index == 0;
                } else if let Some((_, pmt)) =
                    self.pmt.as_mut().filter(|(pmt_pid, _)| *pmt_pid == pid)
                {
                    *pmt = packet.to_vec();
                } else if random_access(packet) {
                    key_frame = if opens_with_tables {
                        Some(map.to_vec())
                    } else if filler_only
                        && let (Some(pat), Some((_, pmt))) = (&self.pat, &self.pmt)
                        && !pmt.is_empty()
                    {
                        Some([pat.as_slice(), pmt.as_slice(), &map].concat())
                    } else {
                        None
                    };
                    break;
                } else {
                    filler_only &= pid == NULL_PID || ts_payload(packet).is_none();
                }
            }
        }
        if let Some(data) = key_frame {
            let mut joined = gst::Buffer::from_mut_slice(data);
            let writable = joined.get_mut().expect("a new buffer is writable");
            writable.set_pts(buffer.pts());
            writable.set_dts(buffer.dts());
            return joined;
        }
        let mut marked = buffer;
        marked.make_mut().set_flags(gst::BufferFlags::DELTA_UNIT);
        marked
    }
}

const TS_PACKET: usize = 188;
const NULL_PID: u16 = 0x1fff;

pub(super) fn ts_pid(packet: &[u8]) -> u16 {
    (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2])
}

/// The payload of a transport stream packet, after its header and adaptation
/// field; `None` for a packet that carries no payload.
pub fn ts_payload(packet: &[u8]) -> Option<&[u8]> {
    let start = match (packet.get(3)? >> 4) & 0b11 {
        0b01 => 4,
        0b11 => 5 + usize::from(*packet.get(4)?),
        _ => return None,
    };
    packet.get(start..)
}

/// The PMT's PID, from a PAT packet that starts its section.
fn pmt_pid(pat: &[u8]) -> Option<u16> {
    let payload = ts_payload(pat)?;
    let section = 1 + usize::from(*payload.first()?);
    let entry = payload.get(section + 8..section + 12)?;
    Some((u16::from(entry[2] & 0x1f) << 8) | u16::from(entry[3]))
}

/// Whether a packet's adaptation field marks a random access point, which
/// the muxer sets on a video key frame only.
pub(super) fn random_access(packet: &[u8]) -> bool {
    packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x40 != 0
}

fn lock_tables(tables: &Mutex<Tables>) -> MutexGuard<'_, Tables> {
    tables.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmt_pid_skips_adaptation_field() {
        let muxer_pat: &[u8; TS_PACKET] = include_bytes!("../../tests/fixtures/mpegtsmux-pat.ts");
        // The same table without the adaptation field: header, then pointer.
        let section = &muxer_pat[171..];
        let mut bare_pat = [0xff; TS_PACKET];
        bare_pat[..4].copy_from_slice(&[0x47, 0x40, 0x00, 0x10]);
        bare_pat[4..4 + section.len()].copy_from_slice(section);
        for (pat, expected) in [(&muxer_pat[..], Some(0x20)), (&bare_pat[..], Some(0x20))] {
            assert_eq!(pmt_pid(pat), expected, "{pat:02x?}");
        }
        assert_eq!(pmt_pid(&muxer_pat[..180]), None, "a cut packet");
    }

    #[test]
    fn join_point_opens_with_pat() {
        crate::pipeline::init().unwrap();
        let packet = |header: [u8; 6]| {
            let mut packet = [0xff; TS_PACKET];
            packet[..6].copy_from_slice(&header);
            packet
        };
        let pat = *include_bytes!("../../tests/fixtures/mpegtsmux-pat.ts");
        let pmt = packet([0x47, 0x40, 0x20, 0x10, 0x00, 0x02]);
        let null = packet([0x47, 0x1f, 0xff, 0x10, 0xff, 0xff]);
        // Adaptation field only, carrying a PCR.
        let pcr = packet([0x47, 0x00, 0x41, 0x20, 0xb7, 0x10]);
        let sound = packet([0x47, 0x40, 0x42, 0x10, 0x00, 0x00]);
        // Adaptation field flagging random access, then the payload.
        let key = packet([0x47, 0x40, 0x41, 0x30, 0x07, 0x40]);

        let mut tables = Tables::default();
        for (packets, joins) in [
            (vec![null, pat, pmt, key], true),
            (vec![null, pcr, null, key], true),
            (vec![pat, pmt, key], true),
            (vec![sound, key], false),
        ] {
            let marked = tables.mark(gst::Buffer::from_slice(packets.concat()));
            let sent = marked.map_readable().unwrap();
            assert_eq!(
                !marked.flags().contains(gst::BufferFlags::DELTA_UNIT),
                joins,
                "{packets:02x?}"
            );
            if joins {
                assert_eq!(&sent[..3], &[0x47, 0x40, 0x00], "{packets:02x?}");
            }
        }
    }
}
