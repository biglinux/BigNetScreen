//! Media files, settings and processes for the tests of this crate and, through
//! the `test-support` feature, for those of the crates built on it.

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::Command;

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

/// Runs the test called `name` again in a process of its own, with empty
/// folders for its settings and data and with `variables`: `true` in the first
/// process, which has nothing left to do, and `false` in the second.
///
/// # Panics
///
/// The test fails there, or no test has that name.
pub fn ran_alone(name: &str, variables: &[(&str, &str)]) -> bool {
    const ALONE: &str = "BNS_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return false;
    }
    let test = std::env::current_exe().expect("the test program has a path");
    let unique = crate::secret::random_token().expect("a random name");
    let home = std::env::temp_dir().join(format!("bns-test-{unique}"));
    DirBuilder::new()
        .mode(0o700)
        .create(&home)
        .expect("a private folder");
    let ran = Command::new(test)
        .args(["--exact", name])
        .env(ALONE, "1")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .envs(variables.iter().copied())
        .output()
        .expect("the test program runs");
    std::fs::remove_dir_all(&home).expect("the folder is still there");
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(said.contains("1 passed"), "{said}");
    true
}

/// The pipeline of a `gst-launch` description with several elements.
///
/// # Panics
///
/// The description does not parse.
pub fn launch(description: &str) -> PipelineGuard {
    pipeline::init().expect("GStreamer starts");
    PipelineGuard::new(
        gst::parse::launch(description)
            .expect("the description parses")
            .downcast::<gst::Pipeline>()
            .expect("several elements make a pipeline"),
    )
}

/// Starts a pipeline.
///
/// # Panics
///
/// One of its elements refuses.
pub fn play(pipeline: &PipelineGuard) {
    pipeline
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the pipeline starts");
}

/// Runs `description`, a pipeline that writes a file, to its end.
///
/// # Panics
///
/// The description does not parse, or the file is not written within 20 s.
pub fn write(description: &str) {
    write_with(description, |_| {});
}

/// [`write`], once `prepare` had the pipeline.
///
/// # Panics
///
/// Those of [`write`].
pub fn write_with(description: &str, prepare: impl FnOnce(&gst::Pipeline)) {
    let writer = launch(description);
    prepare(writer.pipeline());
    play(&writer);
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
