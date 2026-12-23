//! A transport stream, for a file or a screen, must announce every track in
//! its very first program table.
//!
//! An integration test, not a unit test beside the pipeline code: it encodes
//! for real, and run alongside the unit tests it would starve the
//! timing-sensitive Miracast playback test of CPU.

use std::sync::atomic::AtomicBool;

use gst::prelude::*;
use gstreamer as gst;
use nd_core::pipeline::{
    self, AudioSource, PipelineGuard, StreamConfig, VideoSource, VideoTarget, WfdTransport,
};

/// A Panasonic that reads a first table without the sound gives up on the
/// stream when the next table adds it, and a Miracast sink drops a programme
/// missing either track.
#[test]
fn first_pmt_lists_every_track() {
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-first-pmt-{}.webm", std::process::id()));
    write_fixture(&format!(
        "webmmux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=60 ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! vp8enc deadline=1 ! mux. \
         audiotestsrc num-buffers=94 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
        path.display()
    ));
    let file = VideoSource::Media {
        source: nd_core::media::MediaSource::File(path.clone()),
        kind: nd_core::media::MediaKind::Video,
        title: "first table".into(),
        subtitle: None,
    };
    let file_cfg = StreamConfig {
        width: 320,
        height: 240,
        audio: AudioSource::MediaFile { track: Some(0) },
        ..Default::default()
    };
    // A live screen at 60 Hz, where the picture reaches the muxer before the sound.
    let screen_cfg = StreamConfig {
        width: 320,
        height: 240,
        fps: 60,
        audio: AudioSource::Silence,
        ..Default::default()
    };
    let screen = VideoSource::Test;
    let frame = VideoTarget::Exact((320, 240));
    let wfd = WfdTransport::new(std::net::Ipv4Addr::LOCALHOST.into(), 19_000);

    // Each pipeline that multiplexes, with where its delivery to the receiver begins.
    let mut incomplete = Vec::new();
    for (name, cfg, description, delivery) in [
        (
            "file",
            &file_cfg,
            pipeline::ts_http_pipeline_description(&file_cfg, &file, frame, None),
            "multisocketsink",
        ),
        (
            "DLNA screen",
            &screen_cfg,
            pipeline::ts_http_pipeline_description(&screen_cfg, &screen, frame, Some(15_000_000)),
            "multisocketsink",
        ),
        (
            "Cast screen",
            &screen_cfg,
            pipeline::ts_http_pipeline_description(&screen_cfg, &screen, frame, None),
            "multisocketsink",
        ),
        (
            "Miracast screen",
            &screen_cfg,
            pipeline::wfd_pipeline_description(&screen_cfg, &screen, &wfd),
            "rtpmp2tpay",
        ),
    ] {
        let start = description.find(delivery).unwrap();
        let end = description[start..].find(&cfg.audio.description()).unwrap() + start;
        let description = format!(
            "{}appsink name=ts sync=false {}",
            &description[..start],
            &description[end..]
        );
        let (built, _events) = pipeline::build_pipeline(&description, cfg.latency_ms()).unwrap();
        let guard = PipelineGuard::new(built);
        guard.pipeline().set_state(gst::State::Playing).unwrap();
        let sink = guard.pipeline().by_name("ts").unwrap();

        // Pull the multiplex until its first program table has gone by.
        let mut ts = Vec::new();
        let stream_types = loop {
            let sample = sink
                .emit_by_name::<Option<gst::Sample>>(
                    "try-pull-sample",
                    &[&gst::ClockTime::from_seconds(5)],
                )
                .unwrap_or_else(|| panic!("{name}: the multiplex must produce data"));
            ts.extend_from_slice(&sample.buffer().unwrap().map_readable().unwrap());
            if let Some(types) = first_pmt_stream_types(&ts) {
                break types;
            }
        };
        drop(guard);
        if !(stream_types.contains(&0x1b) && stream_types.contains(&0x0f)) {
            incomplete.push(format!("{name}: {stream_types:x?}"));
        }
    }
    std::fs::remove_file(&path).unwrap();
    assert!(
        incomplete.is_empty(),
        "the first program table must list H.264 and AAC: {incomplete:?}"
    );
}

#[test]
fn position_tracks_playback() {
    use nd_core::media::{FilePlaybackControl, MediaKind, MediaSource, PlaybackStart};
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-position-{}.webm", std::process::id()));
    write_fixture(&format!(
        "webmmux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=600 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! vp8enc deadline=1 ! mux. \
         audiotestsrc num-buffers=938 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
        path.display()
    ));

    let video = VideoSource::Media {
        source: MediaSource::File(path.clone()),
        kind: MediaKind::Video,
        title: "position".into(),
        subtitle: None,
    };
    let description = format!(
        "{} ! fakesink sync=false {} ! fakesink sync=false",
        video.description(),
        AudioSource::MediaFile { track: Some(0) }.description()
    );
    let (built, _events) = pipeline::build_pipeline(&description, 0).unwrap();
    let guard = PipelineGuard::new(built);
    let control = FilePlaybackControl::default();
    control.attach(guard.pipeline());
    control
        .prepare(PlaybackStart {
            seconds: 5.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 0,
        })
        .unwrap();
    guard.pipeline().set_state(gst::State::Playing).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let seconds = control.state().seconds;
    drop(guard);
    std::fs::remove_file(&path).unwrap();
    // The decoder had read far past this: the file is 20 s and local.
    assert!(
        (5.8..7.5).contains(&seconds),
        "1.5 s after starting at 5 s, playback is at {seconds} s"
    );
}

/// A seek while playing starts the sound and the picture again at the same
/// running time, also with no sound chosen or none in the file: a mixer that
/// kept its own clock would stamp the sound seconds ahead.
#[test]
fn seek_moves_sound_with_picture() {
    use nd_core::media::{FilePlaybackControl, MediaCommand, MediaKind, MediaSource};
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-seek-{}.webm", std::process::id()));
    write_fixture(&format!(
        "webmmux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=600 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! vp8enc deadline=1 ! mux. \
         audiotestsrc num-buffers=938 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
        path.display()
    ));
    let silent = std::env::temp_dir().join(format!("nd-seek-silent-{}.webm", std::process::id()));
    write_fixture(&format!(
        "videotestsrc num-buffers=600 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! vp8enc deadline=1 ! webmmux ! filesink location=\"{}\"",
        silent.display()
    ));
    for (film, track) in [(&path, Some(0)), (&path, None), (&silent, Some(0))] {
        let video = VideoSource::Media {
            source: MediaSource::File(film.clone()),
            kind: MediaKind::Video,
            title: "seek".into(),
            subtitle: None,
        };
        let description = format!(
            "{} ! appsink name=picture sync=false max-buffers=0 {} \
             ! appsink name=sound sync=false max-buffers=0",
            video.description(),
            AudioSource::MediaFile { track }.description()
        );
        let (built, _events) = pipeline::build_pipeline(&description, 0).unwrap();
        let guard = PipelineGuard::new(built);
        let control = FilePlaybackControl::default();
        control.attach(guard.pipeline());
        guard.pipeline().set_state(gst::State::Playing).unwrap();
        let running = |name: &str| {
            let sample = guard
                .pipeline()
                .by_name(name)
                .unwrap()
                .emit_by_name::<Option<gst::Sample>>(
                    "try-pull-sample",
                    &[&gst::ClockTime::from_seconds(30)],
                )
                .unwrap_or_else(|| panic!("{name} must flow ({film:?}, {track:?})"));
            let segment = sample
                .segment()
                .unwrap()
                .downcast_ref::<gst::ClockTime>()
                .unwrap()
                .clone();
            segment.to_running_time(sample.buffer().unwrap().pts().unwrap())
        };
        // Two seconds in, so a sound that keeps its clock is two ahead.
        while running("picture").is_none_or(|time| time < gst::ClockTime::from_seconds(2)) {}
        // The sinks queue every buffer, so the first after the seek is still
        // there however late it is read. Emptied here, they hold nothing from
        // before the seek that the check below could take for it: the sound
        // sink would otherwise still hold its buffers from 0 s.
        for name in ["picture", "sound"] {
            let sink = guard.pipeline().by_name(name).unwrap();
            while sink
                .emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&gst::ClockTime::ZERO])
                .is_some()
            {}
        }
        control
            .command(&MediaCommand::SeekTo(10.0))
            .unwrap_or_else(|err| panic!("the seek must be taken ({film:?}, {track:?}): {err}"));
        // Buffers queued between the emptying and the seek go first. A sound
        // that kept its clock never comes back near zero, and the live
        // silence keeps it flowing, so the wait is bounded.
        let after = |name: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let time = running(name).unwrap();
                if time <= gst::ClockTime::from_mseconds(500) {
                    break time;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{name} never started again after the seek: at {time} ({film:?}, {track:?})"
                );
            }
        };
        let (picture, sound) = (after("picture"), after("sound"));
        drop(guard);
        assert!(
            picture.absdiff(sound) < gst::ClockTime::from_mseconds(300),
            "after the seek the picture is at {picture} and the sound at {sound} ({film:?}, {track:?})"
        );
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&silent).unwrap();
}

/// Subtitle text is drawn in the player's style: here large and red, without
/// outline, where the overlay's own default is small and white. The picture
/// reaches the overlay with color at half resolution, so thin red strokes
/// blur: only large letters keep a solid red inside.
#[test]
fn subtitle_text_takes_the_style() {
    use nd_core::media::{FilePlaybackControl, MediaKind, MediaSource, Subtitle};
    use nd_core::subtitles::{Argb, SubtitleStyle};
    pipeline::init().unwrap();
    let dir = std::env::temp_dir();
    let film = dir.join(format!("nd-styled-{}.webm", std::process::id()));
    let lines = dir.join(format!("nd-styled-{}.srt", std::process::id()));
    write_fixture(&format!(
        "videotestsrc num-buffers=60 pattern=black ! video/x-raw,width=640,height=360,framerate=30/1 \
         ! vp8enc deadline=1 ! webmmux ! filesink location=\"{}\"",
        film.display()
    ));
    std::fs::write(&lines, "1\n00:00:00,000 --> 00:00:10,000\nHHHH\n").unwrap();
    let red_pixels = |style: SubtitleStyle| {
        let video = VideoSource::Media {
            source: MediaSource::File(film.clone()),
            kind: MediaKind::Video,
            title: "styled".into(),
            subtitle: Some(Subtitle::File(lines.clone())),
        };
        let description = format!(
            "{} ! videoconvert ! video/x-raw,format=RGB ! appsink name=picture sync=false {} ! fakesink sync=false",
            video.description(),
            AudioSource::MediaFile { track: None }.description()
        );
        let (built, _events) = pipeline::build_pipeline(&description, 0).unwrap();
        let guard = PipelineGuard::new(built);
        FilePlaybackControl::with_subtitle_style(style).attach(guard.pipeline());
        guard.pipeline().set_state(gst::State::Playing).unwrap();
        let sink = guard.pipeline().by_name("picture").unwrap();
        let mut most = 0;
        for _ in 0..30 {
            let Some(sample) = sink.emit_by_name::<Option<gst::Sample>>(
                "try-pull-sample",
                &[&gst::ClockTime::from_seconds(5)],
            ) else {
                break;
            };
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let red = map
                .as_slice()
                .as_chunks::<3>()
                .0
                .iter()
                .filter(|[r, g, b]| *r > 200 && *g < 80 && *b < 80)
                .count();
            most = most.max(red);
        }
        most
    };
    let red = red_pixels(SubtitleStyle {
        size: 240,
        color: Argb(0xFFFF_0000),
        outline_size: 0.0,
        ..SubtitleStyle::default()
    });
    let white = red_pixels(SubtitleStyle::default());
    std::fs::remove_file(&film).unwrap();
    std::fs::remove_file(&lines).unwrap();
    assert!(red > 100, "the red style drew {red} red pixels");
    assert_eq!(white, 0, "the default style is white");
}

/// A Matroska film with H.264 is sent as segments of MPEG-TS: the picture
/// copied, AAC sound copied and Vorbis sound encoded, each segment starting at a
/// key frame on the film's own timeline.
#[test]
fn matroska_film_is_cut_into_segments() {
    use nd_core::remux::{RemuxPlan, RemuxSound, SoundFormat, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-{}.mkv", std::process::id()));
    write_fixture(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=300 ! video/x-raw,width=320,height=180,framerate=30/1,format=I420 \
         ! x264enc key-int-max=60 bframes=2 ! h264parse ! mux. \
         audiotestsrc num-buffers=469 ! audio/x-raw,rate=48000,channels=2 ! vorbisenc ! mux. \
         audiotestsrc num-buffers=469 ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! mux.",
        film.display()
    ));
    let encoded = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let copied = RemuxPlan::new(&film, Some(1)).expect("an H.264 film has a plan");
    let playlist = encoded.playlist();
    let first = encoded.segment(&film, 0, &SoundPass::default(), &AtomicBool::new(false));
    let second = copied.segment(&film, 1, &SoundPass::default(), &AtomicBool::new(false));
    let beyond = copied.segment(&film, 9, &SoundPass::default(), &AtomicBool::new(false));
    std::fs::remove_file(&film).unwrap();
    // Key frames every two seconds, segments of at least four.
    assert!(
        playlist.contains("#EXTINF:4.000,\n0.ts\n#EXTINF:4.000,\n1.ts\n"),
        "{playlist}"
    );
    assert!(playlist.ends_with("2.ts\n#EXT-X-ENDLIST\n"), "{playlist}");
    assert_eq!(encoded.sound(), Some(&RemuxSound::Encoded { place: 0 }));
    assert_eq!(
        copied.sound(),
        Some(&RemuxSound::Copied {
            place: 1,
            parser: "aacparse",
            format: SoundFormat {
                rate: 48_000,
                channels: 2
            }
        })
    );
    assert_eq!(
        RemuxPlan::new(std::path::Path::new("/nonexistent.mkv"), None),
        None
    );
    for segment in [first.unwrap(), second.unwrap()] {
        assert!(segment.len() > 188 * 10, "{} bytes", segment.len());
        assert_eq!(segment.len() % 188, 0, "whole MPEG-TS packets");
        assert!(segment.chunks(188).all(|packet| packet[0] == 0x47));
        assert!(
            first_picture_has_decode_time(&segment),
            "pictures shown out of order need their decode time"
        );
    }
    assert!(beyond.is_err());
}

/// The oracle is the film's own sound, heard through the same decoder. The
/// segments start between two AC-3 frames, 24 and 16 ms before the next one.
#[test]
fn encoded_sound_keeps_picture_time() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-sync-{}.mkv", std::process::id()));
    write_fixture(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=450 ! video/x-raw,width=320,height=180,framerate=30/1,format=I420 \
         ! x264enc key-int-max=50 bframes=2 ! h264parse ! mux. \
         audiotestsrc wave=ticks num-buffers=704 ! audio/x-raw,rate=48000,channels=2 \
         ! avenc_ac3 ! ac3parse ! mux.",
        film.display()
    ));
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let sound_pass = SoundPass::default();
    let segments =
        [1, 2].map(|index| plan.segment(&film, index, &sound_pass, &AtomicBool::new(false)));
    let source = ticks_after_first_picture(&film, "matroskademux", "decodebin !");
    std::fs::remove_file(&film).unwrap();
    let cut = std::env::temp_dir().join(format!("nd-remux-sync-{}.ts", std::process::id()));
    for (segment, start) in segments.into_iter().zip([5.0, 10.0]) {
        std::fs::write(&cut, segment.expect("the segment is cut")).unwrap();
        let heard = ticks_after_first_picture(&cut, "tsdemux", "aacparse ! avdec_aac !");
        std::fs::remove_file(&cut).unwrap();
        // The tick at the segment's start may be cut.
        let expected: Vec<f64> = source
            .iter()
            .map(|tick| tick - start)
            .filter(|tick| (0.5..4.5).contains(tick))
            .collect();
        assert_eq!(expected.len(), 4, "the film's ticks: {source:?}");
        assert!(
            expected
                .iter()
                .all(|tick| heard.iter().any(|at| (at - tick).abs() < 0.004)),
            "ticks heard at {heard:?} after the picture at {start} s, expected {expected:?}"
        );
    }
}

/// When each tick of `file` starts, in seconds after its first picture.
fn ticks_after_first_picture(file: &std::path::Path, demuxer: &str, decoder: &str) -> Vec<f64> {
    let description = format!(
        "filesrc location=\"{}\" ! {demuxer} name=demux \
         demux. ! queue ! h264parse ! appsink name=picture sync=false \
         demux. ! queue ! {decoder} audioconvert ! audioresample \
         ! audio/x-raw,format=F32LE,channels=1,rate=48000 ! appsink name=sound sync=false",
        file.display()
    );
    let guard = PipelineGuard::new(
        gst::parse::launch(&description)
            .expect("the listening description must parse")
            .downcast::<gst::Pipeline>()
            .expect("a launch line with several elements is a pipeline"),
    );
    guard
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the listening pipeline must start");
    let pull = |name: &str| {
        guard
            .pipeline()
            .by_name(name)
            .expect("the description names its sinks")
            .emit_by_name::<Option<gst::Sample>>(
                "try-pull-sample",
                &[&gst::ClockTime::from_seconds(10)],
            )
    };
    let first_picture = pull("picture")
        .and_then(|sample| sample.buffer().and_then(|buffer| buffer.pts()))
        .expect("the file has a picture");
    let mut ticks = Vec::new();
    let mut last_loud: Option<f64> = None;
    while let Some(sample) = pull("sound") {
        let Some((buffer, pts)) = sample
            .buffer()
            .and_then(|buffer| Some((buffer, buffer.pts()?)))
        else {
            continue;
        };
        let map = buffer.map_readable().expect("decoded sound is readable");
        for (index, value) in map.as_chunks::<4>().0.iter().enumerate() {
            if f32::from_le_bytes(*value).abs() < 0.1 {
                continue;
            }
            let at = (pts.nseconds() as f64 - first_picture.nseconds() as f64) / 1e9
                + index as f64 / 48_000.0;
            if last_loud.is_none_or(|last| at - last > 0.5) {
                ticks.push(at);
            }
            last_loud = Some(at);
        }
    }
    ticks
}

/// Consecutive segments tile: every picture of an open-GOP film shows in
/// exactly one of them, those decoded after a key frame but shown before it
/// included, and each segment's sound ends where the next one's starts.
#[test]
fn segments_join_without_gaps() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-join-{}.mkv", std::process::id()));
    write_fixture(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=300 ! video/x-raw,width=320,height=180,framerate=30/1,format=I420 \
         ! x264enc key-int-max=60 bframes=2 option-string=open-gop=1 ! h264parse ! mux. \
         audiotestsrc num-buffers=469 ! audio/x-raw,rate=48000,channels=2 ! avenc_ac3 ! ac3parse ! mux.",
        film.display()
    ));
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let sound_pass = SoundPass::default();
    // A receiver may ask for a segment again.
    let mut cuts: Vec<Vec<u8>> = [0, 1, 1, 2]
        .into_iter()
        .map(|index| {
            plan.segment(&film, index, &sound_pass, &AtomicBool::new(false))
                .expect("the segment is cut")
        })
        .collect();
    std::fs::remove_file(&film).unwrap();
    let again = cuts.remove(1);
    assert_eq!(pes_times(&again, 0xC0), pes_times(&cuts[1], 0xC0));
    // 90 kHz ticks: a picture at 30 fps, held to Matroska's millisecond, and
    // an AAC frame of 1024 samples at 48 kHz.
    const PICTURE: u64 = 3000;
    const MATROSKA_ROUNDING: u64 = 90;
    const SOUND_FRAME: u64 = 1920;
    let mut pictures: Vec<u64> = cuts.iter().flat_map(|cut| pes_times(cut, 0xE0)).collect();
    pictures.sort_unstable();
    assert!(
        pictures
            .windows(2)
            .all(|pair| (pair[1] - pair[0]).abs_diff(PICTURE) <= MATROSKA_ROUNDING),
        "pictures missing or repeated: {pictures:?}"
    );
    for pair in cuts.windows(2) {
        let ends = pes_times(&pair[0], 0xC0).last().copied().unwrap() + SOUND_FRAME;
        let starts = pes_times(&pair[1], 0xC0)[0];
        assert!(
            ends.abs_diff(starts) <= 1,
            "sound ends at {ends}, next starts at {starts}"
        );
    }
}

/// FFmpeg sizes each cluster's header to its content, so a quiet opening gives
/// a first cluster with a shorter header than the rest.
#[test]
fn clusters_of_any_size_are_cut() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/uneven-clusters.mkv"
    ));
    let plan = RemuxPlan::new(film, None).expect("an H.264 film has a plan");
    let pictures = [0, 1, 2].map(|index| {
        let cut = plan
            .segment(film, index, &SoundPass::default(), &AtomicBool::new(false))
            .unwrap();
        pes_times(&cut, 0xE0).len()
    });
    assert_eq!(pictures, [25, 25, 25]);
}

#[test]
fn abandoned_or_swapped_cut_is_refused() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/uneven-clusters.mkv"
    );
    let film = std::env::temp_dir().join(format!("nd-remux-swapped-{}", std::process::id()));
    std::fs::copy(fixture, &film).unwrap();
    let plan = RemuxPlan::new(&film, None).expect("an H.264 film has a plan");
    assert!(
        plan.segment(&film, 0, &SoundPass::default(), &AtomicBool::new(true))
            .is_err()
    );
    // Opening a FIFO would wait for a writer that never comes.
    std::fs::remove_file(&film).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&film)
        .status()
        .unwrap();
    assert!(made.success());
    let swapped = plan.segment(&film, 0, &SoundPass::default(), &AtomicBool::new(false));
    let planned = RemuxPlan::new(&film, None);
    std::fs::remove_file(&film).unwrap();
    assert!(swapped.is_err());
    assert_eq!(planned, None);
}

/// A dubbed track, copied or encoded, may start late and end early: the
/// picture goes on, and every segment lists the same two tracks. The muxer
/// writes the film's length without the time its picture starts at.
#[test]
fn sound_shorter_than_film_is_cut() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-short-{}.mkv", std::process::id()));
    let write = |film_start: u64, sound: &str| {
        write_fixture(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=250 timestamp-offset={film_start} \
             ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
             ! x264enc key-int-max=50 bframes=2 ! h264parse ! mux. \
             audiotestsrc num-buffers=300 timestamp-offset={} \
             ! audio/x-raw,rate=48000,channels=2 ! {sound} ! mux.",
            film.display(),
            film_start + 11_000_000_000,
        ));
    };
    let (encoded, aac) = ("avenc_ac3 ! ac3parse", "avenc_aac ! aacparse");
    for (film_start, sound) in [(0, encoded), (500_000_000, encoded), (0, aac)] {
        write(film_start, sound);
        let copied = sound == aac;
        let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
        let sound_pass = SoundPass::default();
        let segments = plan.playlist().matches(".ts\n").count();
        let cuts: Vec<Vec<u8>> = (0..segments)
            .map(|index| {
                plan.segment(&film, index, &sound_pass, &AtomicBool::new(false))
                    .unwrap_or_else(|err| panic!("start {film_start}, segment {index}: {err}"))
            })
            .collect();
        std::fs::remove_file(&film).unwrap();
        let pictures: Vec<usize> = cuts.iter().map(|cut| pes_times(cut, 0xE0).len()).collect();
        assert_eq!(
            pictures.iter().sum::<usize>(),
            250,
            "start {film_start}: {pictures:?}"
        );
        let heard: Vec<Vec<u64>> = cuts.iter().map(|cut| pes_times(cut, 0xC0)).collect();
        assert!(
            heard.iter().all(|frames| !frames.is_empty()),
            "a segment of {sound} without sound"
        );
        if !copied {
            let heard = heard.concat();
            assert!(
                heard.windows(2).all(|pair| pair[1] - pair[0] <= 1921),
                "start {film_start}: a gap over one AAC frame of sound"
            );
            // As long as the picture, from zero to where its last one ends.
            let seconds = 25.0 + film_start as f64 / 1e9;
            assert!(
                heard.len() as f64 >= seconds * 48_000.0 / 1024.0 - 2.0,
                "{} frames",
                heard.len()
            );
        }
        let tracks = first_pmt_stream_types(&cuts[0]).expect("a segment has a program table");
        assert_eq!(tracks.len(), 2);
        for (index, cut) in cuts.iter().enumerate() {
            assert_eq!(
                first_pmt_stream_types(cut).as_ref(),
                Some(&tracks),
                "start {film_start}, segment {index}"
            );
        }
    }
    // Too late for the first segment, of four seconds, to hold a picture.
    let planned = [3_000_000_000, 4_000_000_000].map(|film_start| {
        write(film_start, encoded);
        let plan = RemuxPlan::new(&film, Some(0));
        std::fs::remove_file(&film).unwrap();
        plan.is_some()
    });
    assert_eq!(planned, [true, false]);
}

/// Every segment a late track sounds in has its sound, not the silence of
/// the others, and that silence is of the track's own format.
#[test]
fn late_sound_is_heard() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-late-{}.mkv", std::process::id()));
    let cut = std::env::temp_dir().join(format!("nd-remux-late-{}.ts", std::process::id()));
    for (sound, header) in [
        ("rate=48000,channels=2 ! vorbisenc", None),
        ("rate=48000,channels=2 ! avenc_ac3 ! ac3parse", None),
        // ISO/IEC 14496-3: AAC-LC, frequency index 4 (44100 Hz), one channel.
        (
            "rate=44100,channels=1 ! avenc_aac ! aacparse",
            Some([0x50, 0x40]),
        ),
    ] {
        write_fixture(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=250 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
             ! x264enc key-int-max=50 bframes=2 ! h264parse ! mux. \
             audiotestsrc num-buffers=300 timestamp-offset=11000000000 \
             ! audio/x-raw,{sound} ! mux.",
            film.display(),
        ));
        let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
        let sound_pass = SoundPass::default();
        // Five seconds each; the sound goes from 11 s to over 17 s.
        for (index, sounds) in [(0, false), (2, true), (3, true), (2, true), (3, true)] {
            let segment = plan
                .segment(&film, index, &sound_pass, &AtomicBool::new(false))
                .unwrap_or_else(|err| panic!("{sound}, segment {index}: {err}"));
            std::fs::write(&cut, &segment).unwrap();
            let heard = ticks_after_first_picture(&cut, "tsdemux", "aacparse ! avdec_aac !");
            std::fs::remove_file(&cut).unwrap();
            assert_eq!(!heard.is_empty(), sounds, "{sound}, segment {index}");
            if let Some([profile_and_rate, channels]) = header {
                let packet = segment
                    .windows(4)
                    .position(|bytes| bytes == [0, 0, 1, 0xC0])
                    .expect("the segment has sound");
                // The PES header ends as many bytes past its ninth as that says.
                let adts = &segment[packet + 9 + usize::from(segment[packet + 8])..];
                assert_eq!((adts[0], adts[1] & 0xF6), (0xFF, 0xF0), "an ADTS header");
                assert_eq!(
                    [adts[2] & 0xFD, adts[3] & 0xC0],
                    [profile_and_rate, channels],
                    "segment {index}"
                );
            }
        }
        std::fs::remove_file(&film).unwrap();
    }
}

/// A dubbed track may be declared and hold nothing: its film plays silent.
#[test]
fn empty_sound_track_is_silent() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-empty-{}.mkv", std::process::id()));
    write_fixture_with(
        &format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=150 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
             ! x264enc key-int-max=50 bframes=2 ! h264parse ! mux. \
             audiotestsrc num-buffers=10 ! audio/x-raw,rate=48000,channels=2 ! avenc_ac3 \
             ! ac3parse name=sound ! mux.",
            film.display()
        ),
        |writer| {
            let sound = writer.by_name("sound").unwrap().static_pad("src").unwrap();
            sound.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
        },
    );
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let sound_pass = SoundPass::default();
    let cuts =
        [0, 1, 2].map(|index| plan.segment(&film, index, &sound_pass, &AtomicBool::new(false)));
    std::fs::remove_file(&film).unwrap();
    for cut in cuts {
        let cut = cut.expect("the segment is cut");
        assert_eq!(pes_times(&cut, 0xE0).len(), 50);
        assert!(!pes_times(&cut, 0xC0).is_empty());
    }
}

/// A recorder that stamps sound by the clock it was captured on writes times
/// a few milliseconds off: the sound itself runs on.
#[test]
fn uneven_sound_times_stay_smooth() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-uneven-{}.mkv", std::process::id()));
    let cut = film.with_extension("ts");
    write_fixture_with(
        &format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=150 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
             ! x264enc key-int-max=50 bframes=2 ! h264parse ! mux. \
             audiotestsrc num-buffers=704 ! audio/x-raw,rate=48000,channels=2 ! avenc_ac3 \
             ! ac3parse name=sound ! mux.",
            film.display()
        ),
        |writer| {
            let sound = writer.by_name("sound").unwrap().static_pad("src").unwrap();
            let late = AtomicBool::new(false);
            sound.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if late.fetch_not(std::sync::atomic::Ordering::Relaxed)
                    && let Some(buffer) = info.buffer_mut()
                    && let Some(pts) = buffer.pts()
                {
                    let pts = pts + gst::ClockTime::from_mseconds(5);
                    buffer.make_mut().set_pts(pts);
                }
                gst::PadProbeReturn::Ok
            });
        },
    );
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let sound_pass = SoundPass::default();
    let sound = film.with_extension("aac");
    for index in 0..3 {
        let segment = plan.segment(&film, index, &sound_pass, &AtomicBool::new(false));
        std::fs::write(&cut, segment.unwrap()).unwrap();
        write_fixture(&format!(
            "filesrc location=\"{}\" ! tsdemux ! audio/mpeg ! filesink append=true location=\"{}\"",
            cut.display(),
            sound.display()
        ));
    }
    std::fs::remove_file(&film).unwrap();
    std::fs::remove_file(&cut).unwrap();
    let samples = decoded_sound(&sound);
    std::fs::remove_file(&sound).unwrap();
    assert!(samples.len() > 48_000 * 14, "{} samples", samples.len());
    // Eleven periods of the 440 Hz tone are 1200 samples: it repeats unless
    // samples were added or dropped. The first frames are the decoder's start.
    const PERIODS: usize = 1200;
    let steady = &samples[4096..samples.len() - 2048];
    let jump = steady
        .iter()
        .zip(&steady[PERIODS..])
        .position(|(now, later)| (now - later).abs() > 0.1);
    assert_eq!(jump, None, "the tone shifts at this sample");
}

/// The AAC sound of `file` as a decoder plays it, in one channel.
fn decoded_sound(file: &std::path::Path) -> Vec<f32> {
    let guard = PipelineGuard::new(
        gst::parse::launch(&format!(
            "filesrc location=\"{}\" ! aacparse ! avdec_aac ! audioconvert \
             ! audio/x-raw,format=F32LE,channels=1 ! appsink name=sound sync=false",
            file.display()
        ))
        .expect("the listening description must parse")
        .downcast::<gst::Pipeline>()
        .expect("a launch line with several elements is a pipeline"),
    );
    guard
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the listening pipeline must start");
    let sound = guard
        .pipeline()
        .by_name("sound")
        .expect("the description names its sink");
    let mut samples = Vec::new();
    while let Some(sample) = sound.emit_by_name::<Option<gst::Sample>>(
        "try-pull-sample",
        &[&gst::ClockTime::from_seconds(10)],
    ) {
        let map = sample
            .buffer()
            .and_then(|buffer| buffer.map_readable().ok())
            .expect("a sound sample is readable");
        samples.extend(
            map.as_chunks::<4>()
                .0
                .iter()
                .map(|value| f32::from_le_bytes(*value)),
        );
    }
    samples
}

/// The first packet of a Vorbis track only primes its decoder: a cut that
/// reads no other carries silence.
#[test]
fn lone_sound_packet_leaves_the_segment() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-lone-{}.mkv", std::process::id()));
    write_fixture(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=250 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
         ! x264enc key-int-max=50 bframes=2 ! h264parse ! mux. \
         audiotestsrc num-buffers=1501 samplesperbuffer=480 \
         ! audio/x-raw,rate=48000,channels=2 ! vorbisenc ! mux.",
        film.display(),
    ));
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    // Five seconds each, read from the one before: the sound ends at 15.01 s.
    let cut = plan.segment(&film, 4, &SoundPass::default(), &AtomicBool::new(false));
    std::fs::remove_file(&film).unwrap();
    let cut = cut.expect("the segment is cut");
    assert_eq!(pes_times(&cut, 0xE0).len(), 50);
    assert!(!pes_times(&cut, 0xC0).is_empty());
}

/// At 12 s the middle of an AAC frame falls on the key frame: it plays in one
/// of the two segments.
#[test]
fn frame_on_a_bound_plays_once() {
    use nd_core::remux::{RemuxPlan, SoundPass};
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-bound-{}.mkv", std::process::id()));
    write_fixture(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=160 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
         ! x264enc key-int-max=40 bframes=2 ! h264parse ! mux. \
         audiotestsrc num-buffers=750 ! audio/x-raw,rate=48000,channels=2 ! avenc_ac3 ! ac3parse ! mux.",
        film.display(),
    ));
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let sound_pass = SoundPass::default();
    let [before, after] = [2, 3].map(|index| {
        let cut = plan
            .segment(&film, index, &sound_pass, &AtomicBool::new(false))
            .unwrap();
        pes_times(&cut, 0xC0)
    });
    std::fs::remove_file(&film).unwrap();
    let step = after[0] - before.last().unwrap();
    assert!(step.abs_diff(1920) <= 1, "one AAC frame apart: {step}");
}

/// The presentation times of the PES packets of `stream_id` in an MPEG-TS
/// segment, in 90 kHz ticks (ISO/IEC 13818-1, 2.4.3.7).
fn pes_times(segment: &[u8], stream_id: u8) -> Vec<u64> {
    let mut times = Vec::new();
    for packet in segment.as_chunks::<188>().0 {
        let unit_start = packet[1] & 0x40 != 0;
        let payload = match (packet[3] >> 4) & 0x3 {
            0b01 => &packet[4..],
            0b11 => &packet[5 + usize::from(packet[4])..],
            _ => continue,
        };
        if unit_start && payload.starts_with(&[0, 0, 1, stream_id]) && payload[7] & 0x80 != 0 {
            let pts = &payload[9..14];
            times.push(
                (u64::from(pts[0] >> 1) & 0x7) << 30
                    | u64::from(pts[1]) << 22
                    | u64::from(pts[2] >> 1) << 15
                    | u64::from(pts[3]) << 7
                    | u64::from(pts[4] >> 1),
            );
        }
    }
    times
}

/// Whether the first H.264 picture of an MPEG-TS segment carries a decode
/// time, ahead of its showing time when B-frames follow: without one a
/// receiver freezes the picture. Read from the first video PES header's
/// `PTS_DTS_flags` (ISO/IEC 13818-1, 2.4.3.7).
fn first_picture_has_decode_time(segment: &[u8]) -> bool {
    for packet in segment.as_chunks::<188>().0 {
        let unit_start = packet[1] & 0x40 != 0;
        let payload = match (packet[3] >> 4) & 0x3 {
            0b01 => &packet[4..],
            0b11 => &packet[5 + usize::from(packet[4])..],
            _ => continue,
        };
        if unit_start && payload.starts_with(&[0, 0, 1, 0xE0]) {
            return payload[7] >> 6 == 0b11;
        }
    }
    false
}

#[test]
fn original_size_comes_from_file() {
    use nd_core::media::{MediaSource, tv_frame};
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-tv-frame-{}.webm", std::process::id()));
    write_fixture(&format!(
        "videotestsrc num-buffers=5 ! video/x-raw,width=640,height=268,framerate=24/1 \
         ! vp8enc deadline=1 ! webmmux ! filesink location=\"{}\"",
        path.display()
    ));
    let frame = tv_frame(&MediaSource::File(path.clone()), 0);
    std::fs::remove_file(&path).unwrap();
    // 2.39:1 at 640 wide: the 16:9 frame that holds it.
    assert_eq!(frame, Some((640, 360)));
    // Unreadable: no guess.
    assert_eq!(tv_frame(&MediaSource::File(path), 0), None);
}

/// The tracks a player chose are the ones sent: an audio track by its place
/// or none, a subtitle track by its place, or a subtitle file, which a start
/// past the beginning moves with the picture.
#[test]
fn chosen_tracks_are_sent() {
    use nd_core::media::{Subtitle, TrackChoice};
    pipeline::init().unwrap();
    let temp =
        |name: &str| std::env::temp_dir().join(format!("nd-tracks-{}-{name}", std::process::id()));
    let (first, second, beside, film) = (
        temp("a.srt"),
        temp("b.srt"),
        temp("c.srt"),
        temp("film.mkv"),
    );
    std::fs::write(&first, "1\n00:00:00,000 --> 00:00:20,000\nFIRST\n").unwrap();
    std::fs::write(&second, "1\n00:00:00,000 --> 00:00:20,000\nSECOND\n").unwrap();
    std::fs::write(
        &beside,
        "1\n00:00:00,000 --> 00:00:04,000\nEARLY\n\n2\n00:00:04,000 --> 00:00:20,000\nLATE\n",
    )
    .unwrap();
    write_fixture(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=300 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! vp8enc deadline=1 ! mux. \
         audiotestsrc num-buffers=469 freq=440 ! audio/x-raw,rate=48000,channels=1 ! vorbisenc ! mux. \
         audiotestsrc num-buffers=469 freq=880 ! audio/x-raw,rate=48000,channels=1 ! vorbisenc ! mux. \
         filesrc location=\"{}\" ! subparse ! mux. \
         filesrc location=\"{}\" ! subparse ! mux.",
        film.display(),
        first.display(),
        second.display()
    ));

    let first_track = TrackChoice {
        audio: Some(0),
        subtitle: Some(Subtitle::Track(1)),
        ..TrackChoice::default()
    };
    assert_eq!(
        play_tracks(&film, first_track, 0.0),
        (Some(440), "SECOND".into())
    );
    let second_track = TrackChoice {
        audio: Some(1),
        subtitle: Some(Subtitle::Track(0)),
        ..TrackChoice::default()
    };
    assert_eq!(
        play_tracks(&film, second_track, 0.0),
        (Some(880), "FIRST".into())
    );
    let silent_with_file = TrackChoice {
        audio: None,
        subtitle: Some(Subtitle::File(beside.clone())),
        ..TrackChoice::default()
    };
    assert_eq!(
        play_tracks(&film, silent_with_file, 6.0),
        (None, "LATE".into())
    );
    for path in [first, second, beside, film] {
        std::fs::remove_file(path).unwrap();
    }
}

/// Plays `film` with `tracks` from `seconds`: the pitch of the first half
/// second of sound sent in hertz, `None` for silence (three seconds where the
/// choice has no sound, thirty where it does), and the subtitle shown.
fn play_tracks(
    film: &std::path::Path,
    tracks: nd_core::media::TrackChoice,
    seconds: f64,
) -> (Option<u32>, String) {
    use nd_core::media::{FilePlaybackControl, MediaKind, MediaSource, PlaybackStart};
    let video = VideoSource::Media {
        source: MediaSource::File(film.to_path_buf()),
        kind: MediaKind::Video,
        title: "tracks".into(),
        subtitle: tracks.subtitle.clone(),
    };
    let description = format!(
        "{} ! fakesink sync=false {} ! audioconvert \
         ! audio/x-raw,format=S16LE,channels=1,rate=48000 ! appsink name=sound sync=false",
        video.description(),
        AudioSource::MediaFile {
            track: tracks.audio
        }
        .description()
    );
    let (built, _events) =
        pipeline::build_pipeline(&description, 0).expect("the track pipeline must build");
    let guard = PipelineGuard::new(built);
    let (texts, drawn) = std::sync::mpsc::channel();
    let segment = std::sync::Mutex::new(gst::FormattedSegment::<gst::ClockTime>::new());
    guard
        .pipeline()
        .by_name(pipeline::FILE_SUBTITLES_NAME)
        .expect("a chosen subtitle has its overlay")
        .static_pad("subtitle_sink")
        .expect("the overlay takes subtitles")
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(gst::EventView::Segment(event)) = info.event().map(|e| e.view())
                    && let Ok(time) = event.segment().clone().downcast::<gst::ClockTime>()
                {
                    *segment.lock().expect("the segment lock is never poisoned") = time;
                }
                if let Some(buffer) = info.buffer()
                    && let (Some(pts), Some(duration)) = (buffer.pts(), buffer.duration())
                {
                    let segment = segment.lock().expect("the segment lock is never poisoned");
                    // When on the picture's clock the line shows: a line
                    // that began before the start shows from the start.
                    let from = segment.to_running_time(pts.max(segment.start().unwrap_or(pts)));
                    let until = segment.to_running_time(pts + duration);
                    let map = buffer
                        .map_readable()
                        .expect("a subtitle buffer is readable");
                    let text = String::from_utf8_lossy(&map).trim().to_string();
                    let _ = texts.send((text, from, until, segment.start()));
                }
                gst::PadProbeReturn::Ok
            },
        );
    let control = FilePlaybackControl::default();
    control.attach(guard.pipeline());
    control
        .prepare(PlaybackStart {
            seconds,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 0,
        })
        .expect("the start must be accepted");
    guard
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the track pipeline must play");
    let sound = guard
        .pipeline()
        .by_name("sound")
        .expect("the description names its sink");
    // The mixer sends silence until the file's sound arrives, later on a
    // loaded machine: the tone is measured from its first loud sample.
    let loud = |sample: &i16| sample.unsigned_abs() >= 1000;
    let silent_seconds = if tracks.audio.is_some() { 30 } else { 3 };
    let mut samples = Vec::new();
    while samples.len() < 48_000 * silent_seconds
        && samples
            .iter()
            .position(loud)
            .is_none_or(|first| samples.len() < first + 48_000 / 2)
    {
        // The film may end first.
        let Some(sample) = sound.emit_by_name::<Option<gst::Sample>>(
            "try-pull-sample",
            &[&gst::ClockTime::from_seconds(5)],
        ) else {
            break;
        };
        let map = sample
            .buffer()
            .and_then(|buffer| buffer.map_readable().ok())
            .expect("a sound sample is readable");
        samples.extend(
            map.as_slice()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| i16::from_le_bytes(*bytes)),
        );
    }
    // The line on the picture a quarter second in, under the segment the start
    // set: the preroll sends lines under the file's first segment, and the
    // seek flushes them.
    let moment = gst::ClockTime::from_mseconds(250);
    let start = gst::ClockTime::try_from_seconds_f64(seconds).expect("the start is a time");
    let mut text = None;
    while let Ok((line, from, until, segment_start)) =
        drawn.recv_timeout(std::time::Duration::from_secs(5))
    {
        if segment_start == Some(start)
            && from.is_some_and(|from| from <= moment)
            && until.is_some_and(|until| moment < until)
        {
            text = Some(line);
            break;
        }
    }
    let text = text.expect("a subtitle must be on the picture");
    drop(guard);
    let Some(first) = samples.iter().position(loud) else {
        return (None, text);
    };
    let samples = &samples[first..];
    // The tone is told by its strength at each pitch rather than by counting.
    let (low, high) = (strength(samples, 440.0), strength(samples, 880.0));
    let pitch = if low > 10.0 * high {
        Some(440)
    } else if high > 10.0 * low {
        Some(880)
    } else {
        panic!("neither tone stands out: 440 Hz at {low}, 880 Hz at {high}");
    };
    (pitch, text)
}

/// The strength of `hertz` in 48 kHz `samples` (the Goertzel algorithm).
fn strength(samples: &[i16], hertz: f64) -> f64 {
    let coefficient = 2.0 * (2.0 * std::f64::consts::PI * hertz / 48_000.0).cos();
    let (mut previous, mut before) = (0.0, 0.0);
    for sample in samples {
        let current = f64::from(*sample) + coefficient * previous - before;
        (before, previous) = (previous, current);
    }
    previous * previous + before * before - coefficient * previous * before
}

/// Writes a test media file with a `gst-launch` description, until it ends.
fn write_fixture(description: &str) {
    write_fixture_with(description, |_| {});
}

/// As [`write_fixture`], after `prepare` had the pipeline.
fn write_fixture_with(description: &str, prepare: impl FnOnce(&gst::Pipeline)) {
    let fixture = gst::parse::launch(description)
        .expect("the fixture description must parse")
        .downcast::<gst::Pipeline>()
        .expect("a launch line with several elements is a pipeline");
    prepare(&fixture);
    let guard = PipelineGuard::new(fixture);
    guard
        .pipeline()
        .set_state(gst::State::Playing)
        .expect("the fixture pipeline must start");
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

/// The stream types listed by the first PMT section (PID 0x20, payload unit
/// start) in a run of 188-byte transport packets.
fn first_pmt_stream_types(ts: &[u8]) -> Option<Vec<u8>> {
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
