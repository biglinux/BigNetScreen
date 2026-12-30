//! Films sent as segments, cut from files encoded for the test.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use gst::prelude::*;
use gstreamer as gst;
use nd_core::pipeline;
use nd_core::remux::{RemuxPlan, RemuxSound, SoundFormat, SoundPass};
use nd_core::test_support::{self, launch, play};

use support::{first_pmt_stream_types, pull};

mod support;

/// A Matroska film with H.264 is sent as segments of MPEG-TS: the picture
/// copied, AAC sound copied and Vorbis sound encoded, each segment starting at a
/// key frame on the film's own timeline.
#[test]
fn matroska_film_is_cut_into_segments() {
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-{}.mkv", std::process::id()));
    test_support::write(&format!(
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-sync-{}.mkv", std::process::id()));
    test_support::write(&format!(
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
    let guard = launch(&description);
    play(&guard);
    let first_picture = pull(&guard, "picture", 10)
        .and_then(|sample| sample.buffer().and_then(|buffer| buffer.pts()))
        .expect("the file has a picture");
    let mut ticks = Vec::new();
    let mut last_loud: Option<f64> = None;
    while let Some(sample) = pull(&guard, "sound", 10) {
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-join-{}.mkv", std::process::id()));
    test_support::write(&format!(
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

/// A film the oldest Chromecast cannot decode stays on the path that decodes
/// it here.
#[test]
fn undecodable_film_has_no_plan() {
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-undecodable-{}", std::process::id()));
    let planned = [
        "video/x-raw,format=I420 ! x264enc ! h264parse",
        "video/x-raw,format=I420_10LE ! x264enc ! h264parse",
        "video/x-raw,format=I420 ! vp8enc deadline=1",
    ]
    .map(|picture| {
        test_support::write(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=30 ! video/x-raw,width=64,height=48,framerate=30/1 \
             ! videoconvert ! {picture} ! mux.",
            film.display()
        ));
        RemuxPlan::new(&film, None).is_some()
    });
    std::fs::remove_file(&film).unwrap();
    assert_eq!(planned, [true, false, false], "8 bits, 10 bits, VP8");
}

#[test]
fn abandoned_or_swapped_cut_is_refused() {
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-short-{}.mkv", std::process::id()));
    let write = |film_start: u64, sound: &str| {
        test_support::write(&format!(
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
        let cuts = every_segment(&film);
        std::fs::remove_file(&film).unwrap();
        let case = format!("start {film_start}, {sound}");
        let pictures: Vec<usize> = cuts.iter().map(|cut| pes_times(cut, 0xE0).len()).collect();
        assert_eq!(pictures.iter().sum::<usize>(), 250, "{case}: {pictures:?}");
        let heard: Vec<Vec<u64>> = cuts.iter().map(|cut| pes_times(cut, 0xC0)).collect();
        assert!(heard.iter().all(|frames| !frames.is_empty()), "{case}");
        if sound == encoded {
            // As long as the picture, from zero to where its last one ends.
            sound_lasts(&heard.concat(), 25.0 + film_start as f64 / 1e9, &case);
        }
        let tracks = first_pmt_stream_types(&cuts[0]).expect("a segment has a program table");
        assert_eq!(tracks.len(), 2);
        for cut in &cuts {
            assert_eq!(
                first_pmt_stream_types(cut).as_ref(),
                Some(&tracks),
                "{case}"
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

/// The segments of `film` with its first sound track, cut one after another.
fn every_segment(film: &std::path::Path) -> Vec<Vec<u8>> {
    let plan = RemuxPlan::new(film, Some(0)).expect("an H.264 film has a plan");
    let sound_pass = SoundPass::default();
    (0..plan.playlist().matches(".ts\n").count())
        .map(|index| {
            plan.segment(film, index, &sound_pass, &AtomicBool::new(false))
                .unwrap_or_else(|err| panic!("segment {index}: {err}"))
        })
        .collect()
}

/// Checks that AAC frames at 48 kHz, starting at `times`, fill `seconds`
/// without a gap.
fn sound_lasts(times: &[u64], seconds: f64, case: &str) {
    assert!(
        times.windows(2).all(|pair| pair[1] - pair[0] <= 1921),
        "{case}: a gap over one AAC frame of sound"
    );
    let frames = times.len();
    assert!(
        frames as f64 >= seconds * 48_000.0 / 1024.0 - 2.0,
        "{case}: {frames} frames"
    );
}

/// Every segment a late track sounds in has its sound, not the silence of
/// the others, and that silence is of the track's own format.
#[test]
fn late_sound_is_heard() {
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
        test_support::write(&format!(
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-empty-{}.mkv", std::process::id()));
    test_support::write_with(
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-uneven-{}.mkv", std::process::id()));
    let cut = film.with_extension("ts");
    test_support::write_with(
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
                if late.fetch_not(Ordering::Relaxed)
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
        test_support::write(&format!(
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

/// EBU R37 lets sound be 40 ms early. The packets lost here last 12 ms each,
/// which a resampler from 44.1 kHz takes for uneven times.
#[test]
fn lost_packets_keep_picture_time() {
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-lossy-{}.mkv", std::process::id()));
    test_support::write_with(
        &format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=15 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
             ! x264enc bframes=2 ! h264parse ! mux. \
             filesrc location=\"{}/tests/fixtures/ticks-44100.dts\" ! dcaparse name=sound ! mux.",
            film.display(),
            env!("CARGO_MANIFEST_DIR"),
        ),
        |writer| {
            let sound = writer.by_name("sound").unwrap().static_pad("src").unwrap();
            let packets = AtomicU32::new(0);
            sound.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                match packets.fetch_add(1, Ordering::Relaxed) {
                    10 | 20 | 30 | 40 | 50 => gst::PadProbeReturn::Drop,
                    _ => gst::PadProbeReturn::Ok,
                }
            });
        },
    );
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    let segment = plan.segment(&film, 0, &SoundPass::default(), &AtomicBool::new(false));
    std::fs::remove_file(&film).unwrap();
    let cut = film.with_extension("ts");
    std::fs::write(&cut, segment.expect("the segment is cut")).unwrap();
    let heard = ticks_after_first_picture(&cut, "tsdemux", "aacparse ! avdec_aac !");
    std::fs::remove_file(&cut).unwrap();
    // The recording ticks each second, the first time before any loss.
    let [first, last] = heard[..] else {
        panic!("two ticks: {heard:?}");
    };
    let early = first + 1.0 - last;
    assert!((-0.004..0.044).contains(&early), "{early} s early");
}

/// The AAC sound of `file` as a decoder plays it, in one channel.
fn decoded_sound(file: &std::path::Path) -> Vec<f32> {
    let guard = launch(&format!(
        "filesrc location=\"{}\" ! aacparse ! avdec_aac ! audioconvert \
         ! audio/x-raw,format=F32LE,channels=1 ! appsink name=sound sync=false",
        file.display()
    ));
    play(&guard);
    let mut samples = Vec::new();
    while let Some(sample) = pull(&guard, "sound", 10) {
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-lone-{}.mkv", std::process::id()));
    test_support::write(&format!(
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
    pipeline::init().unwrap();
    let film = std::env::temp_dir().join(format!("nd-remux-bound-{}.mkv", std::process::id()));
    test_support::write(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers=160 ! video/x-raw,width=64,height=64,framerate=10/1,format=I420 \
         ! x264enc key-int-max=40 bframes=2 ! h264parse ! mux. \
         audiotestsrc num-buffers=750 ! audio/x-raw,rate=48000,channels=2 ! avenc_ac3 ! ac3parse ! mux.",
        film.display(),
    ));
    let plan = RemuxPlan::new(&film, Some(0)).expect("an H.264 film has a plan");
    // Each from a run of its own, as after a seek.
    let [before, after] = [2, 3].map(|index| {
        let cut = plan
            .segment(&film, index, &SoundPass::default(), &AtomicBool::new(false))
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
