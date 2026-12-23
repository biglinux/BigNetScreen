//! What the tests that encode for real share.

use gst::prelude::*;
use gstreamer as gst;
use nd_core::pipeline::PipelineGuard;

/// Writes a test media file with a `gst-launch` description, until it ends.
pub fn write_fixture(description: &str) {
    write_fixture_with(description, |_| {});
}

/// As [`write_fixture`], after `prepare` had the pipeline.
pub fn write_fixture_with(description: &str, prepare: impl FnOnce(&gst::Pipeline)) {
    let guard = launch(description);
    prepare(guard.pipeline());
    play(&guard);
    let message = guard
        .pipeline()
        .bus()
        .expect("a pipeline has a bus")
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the fixture pipeline must finish");
    assert_eq!(message.type_(), gst::MessageType::Eos, "{message:?}");
}

/// The pipeline of a `gst-launch` description with several elements.
pub fn launch(description: &str) -> PipelineGuard {
    PipelineGuard::new(
        gst::parse::launch(description)
            .expect("the test description must parse")
            .downcast::<gst::Pipeline>()
            .expect("a launch line with several elements is a pipeline"),
    )
}

pub fn play(guard: &PipelineGuard) {
    guard
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the test pipeline must start");
}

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
