//! What the tests that encode for real share.

use gst::prelude::*;
use gstreamer as gst;
use nd_core::pipeline::PipelineGuard;

/// The next sample of the `appsink` called `name`, or `None` when it ends or
/// gives nothing for `seconds`.
pub fn pull(guard: &PipelineGuard, name: &str, seconds: u64) -> Option<gst::Sample> {
    guard
        .pipeline()
        .by_name(name)
        .expect("the description names its sinks")
        .emit_by_name("try-pull-sample", &[&gst::ClockTime::from_seconds(seconds)])
}

/// The stream types listed by the first PMT section (PID 0x20, payload unit
/// start) in a run of 188-byte transport packets.
pub fn first_pmt_stream_types(ts: &[u8]) -> Option<Vec<u8>> {
    let packet = ts.as_chunks::<188>().0.iter().find(|p| {
        p[0] == 0x47 && (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == 0x20 && p[1] & 0x40 != 0
    })?;
    let payload = nd_core::stream_server::ts_payload(packet)?;
    let table = &payload[1 + usize::from(payload[0])..];
    let section_length = usize::from(table[1] & 0x0f) << 8 | usize::from(table[2]);
    let mut i = 12 + (usize::from(table[10] & 0x0f) << 8 | usize::from(table[11]));
    let mut types = Vec::new();
    // Elementary stream entries end four bytes (the CRC) before the section.
    while i < 3 + section_length - 4 {
        types.push(table[i]);
        i += 5 + (usize::from(table[i + 3] & 0x0f) << 8 | usize::from(table[i + 4]));
    }
    Some(types)
}
