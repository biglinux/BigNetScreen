//! What a file or a URL contains, read from its headers: its picture's size
//! and rate, its length, and which receivers play its streams as they are.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gstreamer::{self as gst, prelude::*};

use super::MediaSource;

/// The largest frame a television is sent: 4K UHD.
pub(super) const TV_FRAME_MAX: (u32, u32) = (3840, 2160);

/// The frame a television is sent this file in.
///
/// Always 16:9, black bars included: a television stretches whatever frame it
/// gets over its whole screen. `height` picks the frame; 0 asks for the file's
/// own size, the smallest 16:9 frame that holds its picture, so nothing is
/// scaled that did not need to be. `None` when the file has no picture or
/// could not be read in time. Blocking: it reads the file's headers.
pub fn tv_frame(source: &MediaSource, height: u32) -> Option<(u32, u32)> {
    if height > 0 {
        return Some(frame_of_height(height));
    }
    picture_size(source).map(frame_holding)
}

/// The smallest 16:9 frame that holds a picture of this size.
fn frame_holding((width, height): (u32, u32)) -> (u32, u32) {
    let holding = (u64::from(width) * 9).div_ceil(16);
    frame_of_height(height.max(u32::try_from(holding).unwrap_or(u32::MAX)))
}

fn frame_of_height(height: u32) -> (u32, u32) {
    let height = height.clamp(2, TV_FRAME_MAX.1) & !1;
    ((height * 16 / 9 + 1) & !1, height)
}

/// The size the file's picture is shown at, pixel shape included.
fn picture_size(source: &MediaSource) -> Option<(u32, u32)> {
    let discovered = discover(source)?;
    let video = discovered.video_streams().into_iter().next()?;
    let par = video.par();
    let (numer, denom) = (
        u64::try_from(par.numer()).ok().filter(|n| *n > 0)?,
        u64::try_from(par.denom()).ok().filter(|d| *d > 0)?,
    );
    let width = u32::try_from(u64::from(video.width()) * numer / denom).ok()?;
    Some((width, video.height())).filter(|&(w, h)| w > 0 && h > 0)
}

/// How many pictures a second the file shows, rounded up; `None` for a
/// still picture, sound alone or a file that could not be read. Blocking.
pub fn frame_rate(source: &MediaSource) -> Option<u32> {
    let video = discover(source)?.video_streams().into_iter().next()?;
    let rate = video.framerate();
    let (numer, denom) = (
        u32::try_from(rate.numer()).ok().filter(|n| *n > 0)?,
        u32::try_from(rate.denom()).ok().filter(|d| *d > 0)?,
    );
    Some(numer.div_ceil(denom))
}

/// How long the file plays, read from its headers. Blocking.
pub fn duration(source: &MediaSource) -> Option<f64> {
    discover(source)?
        .duration()
        .map(|duration| duration.seconds_f64())
        .filter(|seconds| *seconds > 0.0)
}

/// Whether every Cast receiver plays every stream of the file as it is, by
/// Google's list for the oldest of them: 8-bit H.264 up to High at level 4.1
/// or VP8, both up to 1080p, and AAC, MP3, Opus, Vorbis, FLAC or PCM sound. A
/// receiver cannot be asked what it decodes, so VP9, HEVC and larger
/// pictures, which only newer ones play, are decoded here. The container is
/// no guide: a `.webm` may carry AV1. `None` when the file could not be read.
/// Blocking.
pub fn cast_plays_streams(source: &MediaSource) -> Option<bool> {
    use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
    let discovered = discover(source)?;
    let video = discovered.video_streams().into_iter().map(|s| s.caps());
    let audio = discovered.audio_streams().into_iter().map(|s| s.caps());
    Some(video.chain(audio).all(|caps| {
        caps.and_then(|caps| caps.structure(0).map(cast_plays_stream))
            .unwrap_or(false)
    }))
}

/// Whether the file's `place`-th subtitle track is text, which a receiver can
/// be sent as text, rather than pictures (DVD, DVB, Blu-ray), which are
/// drawn into the picture. `None` when the file could not be read or has no
/// such track. Blocking.
pub fn subtitle_is_text(source: &MediaSource, place: u32) -> Option<bool> {
    use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
    let discovered = discover(source)?;
    let track = discovered
        .subtitle_streams()
        .into_iter()
        .nth(usize::try_from(place).ok()?)?;
    let caps = track.caps()?;
    let name = caps.structure(0)?.name();
    Some(
        name.starts_with("text/")
            || matches!(name.as_str(), "application/x-ass" | "application/x-ssa"),
    )
}

/// A film's streams in the terms DLNA names its MP4 profiles by
/// (`AVC_MP4_HP_HD_AAC`): the H.264 profile, whether the picture is HD, and
/// the sound a receiver plays first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcFilm {
    pub profile: AvcProfile,
    /// Taller than standard definition's 576 lines.
    pub hd: bool,
    /// `None` for a film without sound.
    pub audio: Option<FilmAudio>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvcProfile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilmAudio {
    Aac,
    Mp3,
}

/// Describes a film that a DLNA profile can name: one 8-bit H.264 picture,
/// and AAC or MP3 as its first sound, the formats every television listing
/// `video/mp4` decodes. `None` for anything else, or a file that could not
/// be read. Blocking.
pub fn avc_film(source: &MediaSource) -> Option<AvcFilm> {
    use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
    let discovered = discover(source)?;
    let [video] = discovered.video_streams().try_into().ok()?;
    let caps = video.caps()?;
    let picture = caps.structure(0)?;
    if picture.name() != "video/x-h264"
        || picture
            .get::<u32>("bit-depth-luma")
            .is_ok_and(|depth| depth != 8)
    {
        return None;
    }
    let profile = match picture.get::<&str>("profile").ok()? {
        "baseline" | "constrained-baseline" => AvcProfile::Baseline,
        "main" => AvcProfile::Main,
        "high" | "progressive-high" | "constrained-high" => AvcProfile::High,
        _ => return None,
    };
    let audio = match discovered.audio_streams().first() {
        None => None,
        Some(sound) => {
            let caps = sound.caps()?;
            let sound = caps.structure(0)?;
            match (sound.name().as_str(), sound.get::<i32>("mpegversion")) {
                ("audio/mpeg", Ok(2 | 4)) => Some(FilmAudio::Aac),
                ("audio/mpeg", Ok(1)) if mp3_or_aac(sound) => Some(FilmAudio::Mp3),
                _ => return None,
            }
        }
    };
    Some(AvcFilm {
        profile,
        hd: video.height() > 576,
        audio,
    })
}

pub(crate) fn cast_plays_stream(stream: &gst::StructureRef) -> bool {
    match stream.name().as_str() {
        "video/x-h264" => avc_every_cast_plays(stream) && within_full_hd(stream),
        "video/x-vp8" => within_full_hd(stream),
        "audio/x-opus" | "audio/x-vorbis" | "audio/x-flac" | "audio/x-raw" => true,
        "audio/mpeg" => mp3_or_aac(stream),
        _ => false,
    }
}

/// 8-bit H.264 up to High profile at level 4.1, which a first Chromecast
/// decodes.
fn avc_every_cast_plays(stream: &gst::StructureRef) -> bool {
    let profile = stream.get::<&str>("profile").is_ok_and(|profile| {
        matches!(
            profile,
            "baseline"
                | "constrained-baseline"
                | "main"
                | "high"
                | "progressive-high"
                | "constrained-high"
        )
    });
    let eight_bit = stream
        .get::<u32>("bit-depth-luma")
        .map_or(true, |depth| depth == 8);
    let level = stream
        .get::<&str>("level")
        .ok()
        .and_then(|level| {
            let (major, minor) = level.split_once('.').unwrap_or((level, "0"));
            Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
        })
        .is_some_and(|level| level <= (4, 1));
    profile && eight_bit && level
}

/// At most 1920 by 1080 pixels, either way round.
fn within_full_hd(stream: &gst::StructureRef) -> bool {
    match (stream.get::<i32>("width"), stream.get::<i32>("height")) {
        (Ok(width), Ok(height)) => {
            let (long, short) = (width.max(height), width.min(height));
            long <= 1920 && short <= 1080
        }
        _ => false,
    }
}

/// MPEG-1 layer 3 (MP3), or AAC; layer 2 is not played.
pub(crate) fn mp3_or_aac(stream: &gst::StructureRef) -> bool {
    match stream.get::<i32>("mpegversion") {
        Ok(1) => stream.get::<i32>("layer").map_or(true, |layer| layer == 3),
        Ok(2 | 4) => true,
        _ => false,
    }
}

/// What GStreamer can tell of a file without playing it; up to five seconds,
/// twice for one whose picture only the graphics card decodes.
pub(crate) fn discover(source: &MediaSource) -> Option<gstreamer_pbutils::DiscovererInfo> {
    crate::pipeline::init().ok()?;
    let uri = match source {
        MediaSource::File(path) => gst::glib::filename_to_uri(path, None).ok()?.to_string(),
        MediaSource::Url(uri) => uri.clone(),
    };
    let timeout = gst::ClockTime::from_seconds(5);
    let discoverer = gstreamer_pbutils::Discoverer::new(timeout).ok()?;
    let skipped = Arc::new(AtomicBool::new(false));
    let in_setup = skipped.clone();
    discoverer.connect_source_setup(move |_, source| {
        if let Some(decoder) = source.parent() {
            skip_hardware_decoders(&decoder, in_setup.clone());
        }
    });
    let described = discoverer.discover_uri(&uri).ok();
    let undecoded = described.as_ref().is_none_or(|info| {
        info.result() == gstreamer_pbutils::DiscovererResult::MissingPlugins
            && info.video_streams().is_empty()
    });
    if !undecoded || !skipped.load(Ordering::Relaxed) {
        return described;
    }
    let discoverer = gstreamer_pbutils::Discoverer::new(timeout).ok()?;
    discoverer.discover_uri(&uri).ok()
}

/// Leaves the graphics card alone while a file is only described: opening its
/// decoder takes longer than reading the file, and one file waits for another.
/// `skipped` tells whether there was one.
fn skip_hardware_decoders(uridecodebin: &gst::Object, skipped: Arc<AtomicBool>) {
    uridecodebin.connect("autoplug-select", false, move |arguments| {
        let hardware = arguments[3]
            .get::<gst::ElementFactory>()
            .is_ok_and(|factory| factory.has_type(gst::ElementFactoryType::HARDWARE));
        skipped.fetch_or(hardware, Ordering::Relaxed);
        let answers = gst::glib::Type::from_name("GstAutoplugSelectResult")
            .and_then(gst::glib::EnumClass::with_type)?;
        answers.to_value_by_nick(if hardware { "skip" } else { "try" })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle: Google's Cast media list for the first Chromecast.
    #[test]
    fn every_cast_plays_full_hd_h264() {
        crate::pipeline::init().unwrap();
        let h264 = |profile: &str, level: &str, depth: u32, width: i32, height: i32| {
            gst::Structure::builder("video/x-h264")
                .field("profile", profile)
                .field("level", level)
                .field("bit-depth-luma", depth)
                .field("width", width)
                .field("height", height)
                .build()
        };
        assert!(cast_plays_stream(&h264("high", "4.1", 8, 1920, 1080)));
        assert!(cast_plays_stream(&h264("main", "4", 8, 1912, 816)));
        assert!(cast_plays_stream(&h264("high", "3.1", 8, 720, 1280)));
        for (stream, why) in [
            (h264("high", "4.2", 8, 1920, 1080), "level 4.2"),
            (h264("high", "4.1", 10, 1920, 1080), "10 bits"),
            (h264("high", "4.1", 8, 3840, 1080), "4K wide"),
            (h264("high", "4.1", 8, 1920, 1200), "over 1080 lines"),
            (h264("high-4:4:4", "4", 8, 1280, 720), "4:4:4"),
        ] {
            assert!(!cast_plays_stream(&stream), "{why}");
        }
        let vp9 = gst::Structure::builder("video/x-vp9")
            .field("width", 1280i32)
            .field("height", 720i32)
            .build();
        assert!(!cast_plays_stream(&vp9), "VP9 is newer receivers' only");
        for (layer, played) in [(2, false), (3, true)] {
            let mpeg = gst::Structure::builder("audio/mpeg")
                .field("mpegversion", 1i32)
                .field("layer", layer)
                .build();
            assert_eq!(cast_plays_stream(&mpeg), played, "MPEG-1 layer {layer}");
        }
    }

    #[test]
    fn file_streams_are_read() {
        crate::pipeline::init().unwrap();
        let dir = std::env::temp_dir();
        let played = dir.join(format!("bns-codecs-vp8-{}.webm", std::process::id()));
        let unplayed = dir.join(format!("bns-codecs-theora-{}.mkv", std::process::id()));
        let film = dir.join(format!("bns-codecs-h264-{}.mp4", std::process::id()));
        let deep = dir.join(format!("bns-codecs-h264-10bit-{}.mp4", std::process::id()));
        let h264 =
            |format| format!("videoconvert ! video/x-raw,format={format} ! x264enc ! h264parse");
        for (path, mux, video, audio) in [
            (&played, "webmmux", "vp8enc deadline=1".into(), "vorbisenc"),
            (&unplayed, "matroskamux", "theoraenc".into(), "vorbisenc"),
            (&film, "mp4mux", h264("I420"), "avenc_aac ! aacparse"),
            (&deep, "mp4mux", h264("I420_10LE"), "avenc_aac ! aacparse"),
        ] {
            crate::pipeline::write_test_media(&format!(
                "{mux} name=mux ! filesink location=\"{}\" videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48,framerate=10/1 ! {video} ! mux. audiotestsrc num-buffers=10 ! {audio} ! mux.",
                path.display()
            ));
        }
        assert_eq!(
            cast_plays_streams(&MediaSource::File(played.clone())),
            Some(true)
        );
        assert_eq!(
            cast_plays_streams(&MediaSource::File(unplayed.clone())),
            Some(false)
        );
        assert_eq!(
            cast_plays_streams(&MediaSource::File(dir.join("bns-missing.webm"))),
            None
        );
        // DLNA names an H.264 film with AAC, and has no MP4 profile for VP8
        // with Vorbis, though both reach a Chromecast as they are.
        assert_eq!(
            avc_film(&MediaSource::File(film.clone())),
            Some(AvcFilm {
                profile: AvcProfile::High,
                hd: false,
                audio: Some(FilmAudio::Aac),
            })
        );
        assert_eq!(
            cast_plays_streams(&MediaSource::File(film.clone())),
            Some(true)
        );
        assert_eq!(avc_film(&MediaSource::File(played.clone())), None);
        // No DLNA profile names 10-bit H.264, which few televisions decode.
        assert_eq!(avc_film(&MediaSource::File(deep.clone())), None);
        // Ten frames a second, as the fixture was written.
        assert_eq!(frame_rate(&MediaSource::File(played.clone())), Some(10));
        for path in [played, unplayed, film, deep] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn tv_frame_is_16_by_9() {
        let file = MediaSource::File("/nonexistent.mkv".into());
        for (height, frame) in [
            (720, (1280, 720)),
            (1080, (1920, 1080)),
            (1440, (2560, 1440)),
            (2160, (3840, 2160)),
            (480, (854, 480)),
        ] {
            assert_eq!(tv_frame(&file, height), Some(frame), "{height}");
        }
        // A 2.39:1 film keeps its width; a 4:3 one keeps its height; nothing
        // grows past 4K.
        assert_eq!(frame_holding((1920, 802)), (1920, 1080));
        assert_eq!(frame_holding((1440, 1080)), (1920, 1080));
        assert_eq!(frame_holding((4096, 2160)), (3840, 2160));
        // A width read from a hostile header must not overflow the arithmetic.
        assert_eq!(frame_holding((u32::MAX, 1)), (3840, 2160));
    }
}
