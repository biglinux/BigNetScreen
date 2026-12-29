//! Media files and settings for the tests of this crate and, through the
//! `test-media` feature, for those of the protocol crates.

use std::path::Path;

use gstreamer::{self as gst, prelude::*};

use crate::pipeline::{self, PipelineGuard};

/// Puts in force settings that need neither this computer's sound nor its GPU,
/// whatever the person who runs the tests chose. They stay: the tests of one
/// process share them.
pub fn use_plain_settings() {
    crate::settings::set_in_memory(&crate::settings::Settings {
        system_audio: false,
        microphone: false,
        hardware_encoding: false,
        ..Default::default()
    });
}

/// Runs `description`, a pipeline that writes a file, to its end.
///
/// # Panics
///
/// The description does not parse, or the file is not written within 20 s.
pub fn write(description: &str) {
    pipeline::init().expect("GStreamer starts");
    let writer = gst::parse::launch(description)
        .expect("the description parses")
        .downcast::<gst::Pipeline>()
        .expect("the description is a pipeline");
    let writer = PipelineGuard::new(writer);
    writer
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the pipeline starts");
    let end = writer
        .pipeline()
        .bus()
        .expect("a pipeline has a bus")
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("the file is written in time");
    assert_eq!(end.type_(), gst::MessageType::Eos, "{end:?}");
}

/// Writes a 320x240 Matroska film at `path`, a key frame each second, with a
/// tone of `sound_seconds` or no sound track for zero.
///
/// # Panics
///
/// Those of [`write`].
pub fn film(path: &Path, seconds: u32, sound_seconds: u32) {
    let sound = match sound_seconds {
        0 => String::new(),
        // `audiotestsrc` sends 1024 samples a buffer.
        _ => format!(
            "audiotestsrc num-buffers={} ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
            (sound_seconds * 48_000).div_ceil(1024)
        ),
    };
    write(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers={} ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! vp8enc deadline=1 keyframe-max-dist=30 ! mux. {sound}",
        path.display(),
        seconds * 30,
    ));
}
