//! A transport stream, for a file or a screen, must announce every track in
//! its very first program table.
//!
//! An integration test, not a unit test beside the pipeline code: it encodes
//! for real, and run alongside the unit tests it would starve the
//! timing-sensitive Miracast playback test of CPU.

use gst::prelude::*;
use gstreamer as gst;
use nd_core::pipeline::{
    self, AudioSource, PipelineGuard, StreamConfig, VideoSource, VideoTarget, WfdTransport,
};
use nd_core::subtitles::{Argb, SubtitleStyle};
use nd_core::test_support::{self, play};

use support::{first_pmt_stream_types, pull};

mod support;

/// A Panasonic that reads a first table without the sound gives up on the
/// stream when the next table adds it, and a Miracast sink drops a programme
/// missing either track.
#[test]
fn first_pmt_lists_every_track() {
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-first-pmt-{}.webm", std::process::id()));
    test_support::write(&format!(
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
    let incomplete: Vec<String> = multiplexes(&file)
        .into_iter()
        .filter_map(|(name, cfg, description, delivery)| {
            let types = first_table(name, &cfg, &description, delivery);
            let complete = types.contains(&0x1b) && types.contains(&0x0f);
            (!complete).then(|| format!("{name}: {types:x?}"))
        })
        .collect();
    std::fs::remove_file(&path).unwrap();
    assert!(
        incomplete.is_empty(),
        "the first program table must list H.264 and AAC: {incomplete:?}"
    );
}

/// Each pipeline that multiplexes, `file` in the first, with where its
/// delivery to the receiver begins.
fn multiplexes(file: &VideoSource) -> [(&'static str, StreamConfig, String, &'static str); 4] {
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
    let wfd = WfdTransport::new(std::net::Ipv4Addr::LOCALHOST.into(), 19_000);
    let over_http = |cfg: &StreamConfig, source: &VideoSource, mux_bitrate_bps| {
        let frame = VideoTarget::Exact((320, 240));
        pipeline::ts_http_pipeline_description(cfg, source, frame, mux_bitrate_bps)
    };
    let screen = VideoSource::Test;
    let film = over_http(&file_cfg, file, None);
    let dlna = over_http(&screen_cfg, &screen, Some(15_000_000));
    let cast = over_http(&screen_cfg, &screen, None);
    let miracast = pipeline::wfd_pipeline_description(&screen_cfg, &screen, &wfd);
    [
        ("file", file_cfg, film, "multisocketsink"),
        ("DLNA screen", screen_cfg, dlna, "multisocketsink"),
        ("Cast screen", screen_cfg, cast, "multisocketsink"),
        ("Miracast screen", screen_cfg, miracast, "rtpmp2tpay"),
    ]
}

/// The stream types of the first program table `description` multiplexes, read
/// where `delivery` stood.
fn first_table(name: &str, cfg: &StreamConfig, description: &str, delivery: &str) -> Vec<u8> {
    let start = description
        .find(delivery)
        .expect("the description delivers");
    let end = description[start..]
        .find(&cfg.audio.description())
        .expect("the sound follows")
        + start;
    let description = format!(
        "{}appsink name=ts sync=false {}",
        &description[..start],
        &description[end..]
    );
    let (built, _events) =
        pipeline::build_pipeline(&description, cfg.latency_ms()).expect("the pipeline must build");
    let guard = PipelineGuard::new(built);
    play(&guard);
    let mut ts = Vec::new();
    loop {
        let sample = pull(&guard, "ts", 5)
            .unwrap_or_else(|| panic!("{name}: the multiplex must produce data"));
        ts.extend_from_slice(
            &sample
                .buffer()
                .expect("a sample has a buffer")
                .map_readable()
                .expect("a buffer is readable"),
        );
        if let Some(types) = first_pmt_stream_types(&ts) {
            return types;
        }
    }
}

#[test]
fn position_tracks_playback() {
    use nd_core::media::{FilePlaybackControl, MediaKind, MediaSource, PlaybackStart};
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-position-{}.webm", std::process::id()));
    test_support::write(&format!(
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
    play(&guard);
    let (started, ..) = guard.pipeline().state(gst::ClockTime::from_seconds(20));
    started.unwrap();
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
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-seek-{}.webm", std::process::id()));
    test_support::write(&format!(
        "webmmux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=600 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! vp8enc deadline=1 ! mux. \
         audiotestsrc num-buffers=938 ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
        path.display()
    ));
    let silent = std::env::temp_dir().join(format!("nd-seek-silent-{}.webm", std::process::id()));
    test_support::write(&format!(
        "videotestsrc num-buffers=600 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! vp8enc deadline=1 ! webmmux ! filesink location=\"{}\"",
        silent.display()
    ));
    for (film, track) in [(&path, Some(0)), (&path, None), (&silent, Some(0))] {
        let case = format!("{film:?}, {track:?}");
        let (picture, sound) = started_again_at(film, track, &case);
        assert!(
            picture.absdiff(sound) < gst::ClockTime::from_mseconds(300),
            "after the seek the picture is at {picture} and the sound at {sound} ({case})"
        );
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&silent).unwrap();
}

/// The running times the picture and the sound of `film` start again at after
/// a seek two seconds in.
fn started_again_at(
    film: &std::path::Path,
    track: Option<u32>,
    case: &str,
) -> (gst::ClockTime, gst::ClockTime) {
    use nd_core::media::{FilePlaybackControl, MediaCommand, MediaKind, MediaSource};
    let video = VideoSource::Media {
        source: MediaSource::File(film.to_path_buf()),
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
    let (built, _events) =
        pipeline::build_pipeline(&description, 0).expect("the pipeline must build");
    let guard = PipelineGuard::new(built);
    let control = FilePlaybackControl::default();
    control.attach(guard.pipeline());
    play(&guard);
    let running = |name: &str| {
        let sample = pull(&guard, name, 30).unwrap_or_else(|| panic!("{name} must flow ({case})"));
        let segment = sample.segment().expect("a sample has a segment");
        segment
            .downcast_ref::<gst::ClockTime>()
            .expect("a segment of time")
            .to_running_time(sample.buffer().and_then(|buffer| buffer.pts()))
    };
    // Two seconds in, so a sound that keeps its clock is two ahead.
    while running("picture").is_none_or(|time| time < gst::ClockTime::from_seconds(2)) {}
    // The sinks queue every buffer, so the first after the seek is still
    // there however late it is read. Emptied here, they hold nothing from
    // before the seek that the check below could take for it: the sound
    // sink would otherwise still hold its buffers from 0 s.
    for name in ["picture", "sound"] {
        while pull(&guard, name, 0).is_some() {}
    }
    control
        .command(&MediaCommand::SeekTo(10.0))
        .unwrap_or_else(|err| panic!("the seek must be taken ({case}): {err}"));
    // Buffers queued between the emptying and the seek go first. A sound
    // that kept its clock never comes back near zero, and the live
    // silence keeps it flowing, so the wait is bounded.
    let after = |name: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let time = running(name).expect("the buffer lies in the segment");
            if time <= gst::ClockTime::from_mseconds(500) {
                break time;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{name} never started again after the seek: at {time} ({case})"
            );
        }
    };
    (after("picture"), after("sound"))
}

/// Subtitle text is drawn in the player's style: here large and red, without
/// outline, where the overlay's own default is small and white. The picture
/// reaches the overlay with color at half resolution, so thin red strokes
/// blur: only large letters keep a solid red inside.
#[test]
fn subtitle_text_takes_the_style() {
    pipeline::init().unwrap();
    let dir = std::env::temp_dir();
    let film = dir.join(format!("nd-styled-{}.webm", std::process::id()));
    let lines = dir.join(format!("nd-styled-{}.srt", std::process::id()));
    test_support::write(&format!(
        "videotestsrc num-buffers=60 pattern=black ! video/x-raw,width=640,height=360,framerate=30/1 \
         ! vp8enc deadline=1 ! webmmux ! filesink location=\"{}\"",
        film.display()
    ));
    std::fs::write(&lines, "1\n00:00:00,000 --> 00:00:10,000\nHHHH\n").unwrap();
    let red_style = SubtitleStyle {
        size: 240,
        color: Argb(0xFFFF_0000),
        outline_size: 0.0,
        ..SubtitleStyle::default()
    };
    let red = red_pixels(&film, &lines, red_style);
    let white = red_pixels(&film, &lines, SubtitleStyle::default());
    std::fs::remove_file(&film).unwrap();
    std::fs::remove_file(&lines).unwrap();
    assert!(red > 100, "the red style drew {red} red pixels");
    assert_eq!(white, 0, "the default style is white");
}

/// The most red pixels in a picture of `film` with `lines` drawn in `style`.
fn red_pixels(film: &std::path::Path, lines: &std::path::Path, style: SubtitleStyle) -> usize {
    use nd_core::media::{FilePlaybackControl, MediaKind, MediaSource, Subtitle};
    let video = VideoSource::Media {
        source: MediaSource::File(film.to_path_buf()),
        kind: MediaKind::Video,
        title: "styled".into(),
        subtitle: Some(Subtitle::File(lines.to_path_buf())),
    };
    let description = format!(
        "{} ! videoconvert ! video/x-raw,format=RGB ! appsink name=picture sync=false {} ! fakesink sync=false",
        video.description(),
        AudioSource::MediaFile { track: None }.description()
    );
    let (built, _events) =
        pipeline::build_pipeline(&description, 0).expect("the pipeline must build");
    let guard = PipelineGuard::new(built);
    FilePlaybackControl::with_subtitle_style(style).attach(guard.pipeline());
    play(&guard);
    let red = |sample: gst::Sample| {
        let map = sample
            .buffer()
            .expect("a sample has a buffer")
            .map_readable()
            .expect("a buffer is readable");
        let pixels = map.as_slice().as_chunks::<3>().0.iter();
        pixels
            .filter(|[r, g, b]| *r > 200 && *g < 80 && *b < 80)
            .count()
    };
    (0..30)
        .map_while(|_| pull(&guard, "picture", 5).map(red))
        .max()
        .unwrap_or(0)
}

#[test]
fn original_size_comes_from_file() {
    use nd_core::media::{MediaSource, tv_frame};
    pipeline::init().unwrap();
    let path = std::env::temp_dir().join(format!("nd-tv-frame-{}.webm", std::process::id()));
    test_support::write(&format!(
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
    test_support::write(&format!(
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

    for (audio, subtitle, seconds, pitch, line) in [
        (Some(0), Subtitle::Track(1), 0.0, Some(440), "SECOND"),
        (Some(1), Subtitle::Track(0), 0.0, Some(880), "FIRST"),
        (None, Subtitle::File(beside.clone()), 6.0, None, "LATE"),
    ] {
        let tracks = TrackChoice {
            audio,
            subtitle: Some(subtitle),
            ..TrackChoice::default()
        };
        assert_eq!(play_tracks(&film, tracks, seconds), (pitch, line.into()));
    }
    for path in [first, second, beside, film] {
        std::fs::remove_file(path).unwrap();
    }
}

/// Closed captions are a track too, though none is drawn.
#[test]
fn captions_keep_their_place() {
    use nd_core::media::{Subtitle, TrackChoice};
    pipeline::init().unwrap();
    let temp = |name: &str| {
        std::env::temp_dir().join(format!("nd-captions-{}-{name}", std::process::id()))
    };
    let (lines, film) = (temp("line.srt"), temp("film.mp4"));
    std::fs::write(&lines, "1\n00:00:00,000 --> 00:00:05,000\nTEXT\n").unwrap();
    let description = format!(
        "qtmux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=150 ! video/x-raw,width=160,height=90,framerate=30/1 \
         ! x264enc speed-preset=ultrafast ! mux. \
         appsrc name=captions format=time \
         caps=closedcaption/x-cea-608,format=s334-1a,framerate=30/1 ! mux.caption_0 \
         filesrc location=\"{}\" ! subparse ! mux.",
        film.display(),
        lines.display()
    );
    test_support::write_with(&description, |writer| {
        let captions = writer.by_name("captions").unwrap();
        for frame in 0..150 {
            // CTA-608's "resume caption loading", in its first field.
            let mut caption = gst::Buffer::from_slice([0x80, 0x94, 0x20]);
            let buffer = caption.get_mut().unwrap();
            buffer.set_pts(gst::ClockTime::from_mseconds(frame * 1000 / 30));
            buffer.set_duration(gst::ClockTime::from_mseconds(1000 / 30));
            let pushed: gst::FlowReturn = captions.emit_by_name("push-buffer", &[&caption]);
            assert_eq!(pushed, gst::FlowReturn::Ok);
        }
        let ended: gst::FlowReturn = captions.emit_by_name("end-of-stream", &[]);
        assert_eq!(ended, gst::FlowReturn::Ok);
    });
    let tracks = TrackChoice {
        audio: None,
        subtitle: Some(Subtitle::Track(1)),
        ..TrackChoice::default()
    };
    assert_eq!(play_tracks(&film, tracks, 0.0), (None, "TEXT".into()));
    for path in [lines, film] {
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
    let drawn = drawn_lines(&guard);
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
    play(&guard);
    let samples = tone(&guard, if tracks.audio.is_some() { 30 } else { 3 });
    let start = gst::ClockTime::try_from_seconds_f64(seconds).expect("the start is a time");
    let text = line_shown(&drawn, start).expect("a subtitle must be on the picture");
    drop(guard);
    (samples.map(|samples| pitch(&samples)), text)
}

/// A line drawn on the picture: its text, when it shows and stops showing on
/// the picture's clock, and the start of the segment it came under.
type DrawnLine = (
    String,
    Option<gst::ClockTime>,
    Option<gst::ClockTime>,
    Option<gst::ClockTime>,
);

/// The lines that reach the subtitle overlay.
fn drawn_lines(guard: &PipelineGuard) -> std::sync::mpsc::Receiver<DrawnLine> {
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
    drawn
}

/// The line on the picture a quarter second in, under the segment `start`
/// set: the preroll sends lines under the file's first segment, and the seek
/// flushes them.
fn line_shown(
    drawn: &std::sync::mpsc::Receiver<DrawnLine>,
    start: gst::ClockTime,
) -> Option<String> {
    let moment = gst::ClockTime::from_mseconds(250);
    while let Ok((line, from, until, segment_start)) =
        drawn.recv_timeout(std::time::Duration::from_secs(5))
    {
        if segment_start == Some(start)
            && from.is_some_and(|from| from <= moment)
            && until.is_some_and(|until| moment < until)
        {
            return Some(line);
        }
    }
    None
}

/// Half a second of sound from its first loud sample, or `None` when
/// `seconds` hold none. The mixer sends silence until the file's sound
/// arrives, later on a loaded machine.
fn tone(guard: &PipelineGuard, seconds: usize) -> Option<Vec<i16>> {
    let loud = |sample: &i16| sample.unsigned_abs() >= 1000;
    let mut samples = Vec::new();
    while samples.len() < 48_000 * seconds
        && samples
            .iter()
            .position(loud)
            .is_none_or(|first| samples.len() < first + 48_000 / 2)
    {
        // The film may end first.
        let Some(sample) = pull(guard, "sound", 5) else {
            break;
        };
        let map = sample
            .buffer()
            .and_then(|buffer| buffer.map_readable().ok())
            .expect("a sound sample is readable");
        let values = map.as_slice().as_chunks::<2>().0.iter();
        samples.extend(values.map(|bytes| i16::from_le_bytes(*bytes)));
    }
    let first = samples.iter().position(loud)?;
    Some(samples.split_off(first))
}

/// Which of the film's tones `samples` hold, told by its strength at each
/// pitch rather than by counting.
fn pitch(samples: &[i16]) -> u32 {
    let (low, high) = (strength(samples, 440.0), strength(samples, 880.0));
    if low > 10.0 * high {
        440
    } else if high > 10.0 * low {
        880
    } else {
        panic!("neither tone stands out: 440 Hz at {low}, 880 Hz at {high}");
    }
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
