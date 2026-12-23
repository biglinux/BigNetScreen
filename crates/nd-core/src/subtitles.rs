//! How a film's subtitles look on the receiver, as the player that sent it
//! draws them, and the text form a Chromecast draws itself.
//!
//! The player keeps mpv's subtitle settings; [`SubtitleStyle`] carries them.
//! Sizes and margins are mpv's scaled pixels: a 720-line picture's pixels, so
//! the same setting covers the same share of any screen.

pub(crate) mod cues;
mod demuxed;
mod mp4;

use std::sync::atomic::AtomicBool;

use gst::prelude::*;
use gstreamer as gst;

/// The size mpv calls 100%.
pub const NORMAL_SIZE: u32 = 36;
/// The largest size and margin taken: a third of the picture.
const MAX_SCALED: u32 = 240;
/// The thickest outline and the farthest shadow taken, in scaled pixels.
const MAX_EDGE: f64 = 20.0;
/// The longest font name taken.
const MAX_FONT_NAME: usize = 128;

/// A color as `0xAARRGGBB`, the order of mpv's `#AARRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Argb(pub u32);

impl Argb {
    /// Reads mpv's `#AARRGGBB` or `#RRGGBB` (opaque).
    pub fn parse(text: &str) -> Option<Self> {
        let hex = text.strip_prefix('#')?;
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let value = u32::from_str_radix(hex, 16).ok()?;
        match hex.len() {
            8 => Some(Self(value)),
            6 => Some(Self(0xFF00_0000 | value)),
            _ => None,
        }
    }

    pub fn alpha(self) -> u8 {
        self.0.to_be_bytes()[0]
    }

    /// CSS's `#RRGGBBAA`, the order Cast's text track style takes.
    pub fn css(self) -> String {
        let [alpha, red, green, blue] = self.0.to_be_bytes();
        format!("#{red:02X}{green:02X}{blue:02X}{alpha:02X}")
    }
}

/// What sits behind the letters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    /// A line around each letter, and a shadow under it.
    Outline,
    /// One box behind the lines, in the shadow color.
    Box,
}

/// The look of subtitle text, from the player's `sub-*` settings.
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleStyle {
    /// A font family; empty for the receiver's own sans-serif.
    pub font: String,
    /// Scaled pixels, [`NORMAL_SIZE`] at 100%.
    pub size: u32,
    pub bold: bool,
    pub color: Argb,
    pub backdrop: Backdrop,
    /// Scaled pixels; 0 draws no outline.
    pub outline_size: f64,
    pub outline_color: Argb,
    /// Scaled pixels; 0 draws no shadow.
    pub shadow_offset: f64,
    pub shadow_color: Argb,
    /// Distance from the bottom of the picture, in scaled pixels.
    pub margin: u32,
}

impl Default for SubtitleStyle {
    /// The player's own default, "Classic".
    fn default() -> Self {
        Self {
            font: String::new(),
            size: NORMAL_SIZE,
            bold: false,
            color: Argb(0xFFFF_FFFF),
            backdrop: Backdrop::Outline,
            outline_size: 2.5,
            outline_color: Argb(0xFF00_0000),
            shadow_offset: 0.0,
            shadow_color: Argb(0x8000_0000),
            margin: 22,
        }
    }
}

/// A style value a caller sent that is out of range or of the wrong form.
#[derive(Debug, PartialEq, Eq)]
pub struct StyleError(pub String);

impl std::fmt::Display for StyleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl SubtitleStyle {
    /// Sets the setting `key` from a caller's value: `font` (text), `size`
    /// and `margin` (scaled pixels), `bold`, `color`, `outline-color` and
    /// `shadow-color` (`#AARRGGBB`), `backdrop` (`outline` or `box`),
    /// `outline-size` and `shadow-offset` (scaled pixels). An unknown key is
    /// left out: a newer player may know more.
    ///
    /// # Errors
    ///
    /// A known key's value has the wrong type or is out of range.
    pub fn set(&mut self, key: &str, value: StyleValue<'_>) -> Result<(), StyleError> {
        let invalid = || StyleError(format!("subtitle style {key}: {value:?} is out of range"));
        let color = |text: &str| Argb::parse(text).ok_or_else(invalid);
        let scaled = |number: i64| {
            u32::try_from(number)
                .ok()
                .filter(|n| *n <= MAX_SCALED)
                .ok_or_else(invalid)
        };
        let edge = |number: f64| {
            Some(number)
                .filter(|n| (0.0..=MAX_EDGE).contains(n))
                .ok_or_else(invalid)
        };
        match (key, value) {
            ("font", StyleValue::Text(font)) if font.len() <= MAX_FONT_NAME => {
                font.clone_into(&mut self.font);
            }
            ("size", StyleValue::Integer(size)) => {
                self.size =
                    scaled(size).and_then(|n| Some(n).filter(|n| *n > 0).ok_or_else(invalid))?;
            }
            ("margin", StyleValue::Integer(margin)) => self.margin = scaled(margin)?,
            ("bold", StyleValue::Flag(bold)) => self.bold = bold,
            ("color", StyleValue::Text(text)) => self.color = color(text)?,
            ("outline-color", StyleValue::Text(text)) => self.outline_color = color(text)?,
            ("shadow-color", StyleValue::Text(text)) => self.shadow_color = color(text)?,
            ("backdrop", StyleValue::Text("outline")) => self.backdrop = Backdrop::Outline,
            ("backdrop", StyleValue::Text("box")) => self.backdrop = Backdrop::Box,
            ("outline-size", StyleValue::Number(size)) => self.outline_size = edge(size)?,
            ("shadow-offset", StyleValue::Number(offset)) => self.shadow_offset = edge(offset)?,
            (
                "font" | "size" | "margin" | "bold" | "color" | "outline-color" | "shadow-color"
                | "backdrop" | "outline-size" | "shadow-offset",
                _,
            ) => return Err(invalid()),
            _ => {}
        }
        Ok(())
    }

    /// The Pango font of a `textoverlay` with `auto-resize`, which scales a
    /// 640-pixel-wide picture's font to the picture's width: 640 wide is 360
    /// lines at 16:9, half of mpv's 720.
    pub fn font_description(&self) -> String {
        let family = if self.font.is_empty() {
            "Sans"
        } else {
            &self.font
        };
        let weight = if self.bold { " Bold" } else { "" };
        format!("{family}{weight} {}px", self.size.div_ceil(2))
    }

    /// Draws text the decoder or a subtitle file hands to `overlay`, a
    /// `textoverlay`, in this style. Its font follows the picture's width,
    /// which on a 16:9 picture is the share of the height mpv keeps.
    pub fn style_text_overlay(&self, overlay: &gst::Element) {
        overlay.set_property("font-desc", self.font_description());
        overlay.set_property("auto-resize", true);
        overlay.set_property("color", self.color.0);
        let boxed = self.backdrop == Backdrop::Box;
        overlay.set_property("draw-outline", !boxed && self.outline_size > 0.0);
        overlay.set_property("outline-color", self.outline_color.0);
        overlay.set_property("draw-shadow", !boxed && self.shadow_offset > 0.0);
        overlay.set_property("shaded-background", boxed);
        if boxed {
            // The box's darkness, from the shadow color's opacity.
            overlay.set_property("shading-value", u32::from(self.shadow_color.alpha().max(1)));
        }
        overlay.set_property_from_str("valignment", "bottom");
        overlay.set_property_from_str("halignment", "center");
        // The margin follows the picture as the font does, set once the
        // picture's width is known.
        let margin = self.margin;
        if let Some(pad) = overlay.static_pad("video_sink") {
            let weak = overlay.downgrade();
            pad.connect_notify(Some("caps"), move |pad, _| {
                let width = pad
                    .current_caps()
                    .and_then(|caps| caps.structure(0)?.get::<i32>("width").ok());
                if let (Some(overlay), Some(width)) = (weak.upgrade(), width) {
                    let lines = i64::from(width) * 9 / 16;
                    let pixels = i64::from(margin) * lines / 720;
                    overlay.set_property("ypad", i32::try_from(pixels).unwrap_or(i32::MAX));
                }
            });
        }
    }
}

/// A value of a [`SubtitleStyle`] setting as a caller sent it.
#[derive(Clone, Copy, Debug)]
pub enum StyleValue<'a> {
    Text(&'a str),
    Integer(i64),
    Number(f64),
    Flag(bool),
}

/// The largest subtitle file read; a film's subtitles are a few hundred
/// kilobytes.
pub const MAX_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;

/// A subtitle file in WebVTT, the text form a Chromecast draws over a film
/// it plays itself. `subparse` reads it, so every format the decoding path
/// draws converts. Blocking.
///
/// # Errors
///
/// The file cannot be read, or holds no subtitles `subparse` understands.
pub fn webvtt(path: &std::path::Path) -> crate::Result<String> {
    let refused = |why: &str| crate::NdError::Unsupported(format!("{}: {why}", path.display()));
    crate::pipeline::init()?;
    let metadata = std::fs::metadata(path).map_err(|err| refused(&err.to_string()))?;
    if !metadata.is_file() {
        return Err(refused("not a file"));
    }
    if metadata.len() > MAX_SUBTITLE_BYTES {
        return Err(refused("too large for a subtitle file"));
    }
    let (guard, sink) =
        subtitle_converter(path).map_err(|err| crate::NdError::Gst(err.to_string()))?;
    let bus = guard
        .pipeline()
        .bus()
        .ok_or_else(|| crate::NdError::Gst("the pipeline has no bus".into()))?;
    let failure = || crate::pipeline::file_error(&bus, path).map(|(error, _)| error);
    let mut text = String::new();
    // Only the end of the file ends it: a slow disk gives no sample for a while.
    while !sink.property::<bool>("eos") {
        if let Some(error) = failure() {
            return Err(error);
        }
        let Some(sample) = sink.emit_by_name::<Option<gst::Sample>>(
            "try-pull-sample",
            &[&gst::ClockTime::from_mseconds(500)],
        ) else {
            continue;
        };
        let Some(map) = sample
            .buffer()
            .and_then(|buffer| buffer.map_readable().ok())
        else {
            continue;
        };
        text.push_str(&String::from_utf8_lossy(&map));
        // WebVTT adds a few bytes a line to what it converts.
        if text.len() as u64 > MAX_SUBTITLE_BYTES * 2 {
            return Err(refused("too much text for subtitles"));
        }
    }
    if let Some(error) = failure() {
        return Err(error);
    }
    if !text.contains("-->") {
        return Err(refused("no subtitles in it"));
    }
    if !text.starts_with("WEBVTT") {
        text.insert_str(0, "WEBVTT\n\n");
    }
    Ok(text)
}

/// A pipeline turning the subtitle file `path` into WebVTT, already playing,
/// and the sink the text ends in.
fn subtitle_converter(
    path: &std::path::Path,
) -> Result<(crate::pipeline::PipelineGuard, gst::Element), gst::glib::BoolError> {
    let guard = crate::pipeline::PipelineGuard::new(gst::Pipeline::new());
    let pipeline = guard.pipeline();
    let source = gst::ElementFactory::make("filesrc")
        .property("location", path)
        .build()?;
    let parser = gst::ElementFactory::make("subparse").build()?;
    let encoder = gst::ElementFactory::make("webvttenc").build()?;
    let sink = gst::ElementFactory::make("appsink")
        .property("sync", false)
        .build()?;
    let chain = [&source, &parser, &encoder, &sink];
    pipeline.add_many(chain)?;
    gst::Element::link_many(chain)?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|err| gst::glib::bool_error!("{err}"))?;
    Ok((guard, sink))
}

/// The containers whose subtitle tracks [`embedded_webvtt`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    Matroska,
    Mp4,
}

impl Container {
    /// Told by the file's first bytes: an EBML header, or an `ftyp` box.
    fn of(file: &std::fs::File) -> Option<Self> {
        use std::os::unix::fs::FileExt;
        let mut start = [0; 8];
        file.read_exact_at(&mut start, 0).ok()?;
        match start {
            [0x1A, 0x45, 0xDF, 0xA3, ..] => Some(Self::Matroska),
            [_, _, _, _, b'f', b't', b'y', b'p'] => Some(Self::Mp4),
            _ => None,
        }
    }
}

/// The `place`-th subtitle track of a Matroska or MP4 file in WebVTT. The
/// file's index leads to the track's lines where it lists them; otherwise the
/// whole file is read, which takes as long as copying it, until `cancel` is
/// set. Blocking.
///
/// # Errors
///
/// The file is neither Matroska nor MP4, cannot be read, the track holds no
/// text, or `cancel` was set.
pub fn embedded_webvtt(
    path: &std::path::Path,
    place: u32,
    cancel: &AtomicBool,
) -> crate::Result<String> {
    let unreadable =
        |why: String| crate::NdError::Unsupported(format!("{}: {why}", path.display()));
    // Opening a FIFO would wait for a writer.
    let metadata = std::fs::metadata(path).map_err(|err| unreadable(err.to_string()))?;
    if !metadata.is_file() {
        return Err(unreadable("not a regular file".into()));
    }
    let file = std::fs::File::open(path).map_err(|err| unreadable(err.to_string()))?;
    let container = Container::of(&file)
        .ok_or_else(|| unreadable("neither a Matroska nor an MP4 file".into()))?;
    let indexed = match container {
        Container::Matroska => crate::matroska::subtitle_cues(&file, place),
        Container::Mp4 => mp4::mp4_cues(&file, place),
    };
    let lines = match indexed {
        Some(lines) => lines,
        None => demuxed::demuxed_cues(path, container, place, cancel)?,
    };
    if lines.iter().all(|cue| cue.text.trim().is_empty()) {
        return Err(unreadable(format!("subtitle track {place} holds no text")));
    }
    Ok(cues::webvtt(lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    const MAIN_TRACK: &str = "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nFirst <i>line</i>\n\n00:00:04.000 --> 00:00:05.000\nSecond &amp; last\n";
    const OTHER_TRACK: &str = "WEBVTT\n\n00:00:00.500 --> 00:00:01.500\nOther track\n";

    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::Path::new(FIXTURES).join(name)
    }

    #[test]
    fn indexed_tracks_use_the_index() {
        for name in ["subtitles-indexed.mkv", "subtitles.mp4"] {
            let path = fixture(name);
            let read = |place| embedded_webvtt(&path, place, &AtomicBool::new(false));
            let file = std::fs::File::open(&path).unwrap();
            let indexed = match Container::of(&file) {
                Some(Container::Matroska) => crate::matroska::subtitle_cues(&file, 1),
                Some(Container::Mp4) => mp4::mp4_cues(&file, 1),
                None => panic!("{name} is a fixture of a known container"),
            };
            assert!(indexed.is_some(), "{name}: the index leads to the lines");
            // MP4 text keeps italics in style records, which are not read.
            let main = match name {
                "subtitles.mp4" => MAIN_TRACK.replace("<i>line</i>", "line"),
                _ => MAIN_TRACK.to_owned(),
            };
            assert_eq!(read(1).unwrap(), main, "{name}");
            assert_eq!(read(0).unwrap(), OTHER_TRACK, "{name}");
            assert!(read(2).is_err(), "{name}: no third track");
        }
    }

    /// The place of a track is the demuxer's, which counts DVD pictures and
    /// closed captions among the subtitles.
    #[test]
    fn picture_track_keeps_its_place() {
        let whole = std::fs::read(fixture("subtitles.mp4")).unwrap();
        let handler = whole.windows(4).position(|kind| kind == b"sbtl").unwrap();
        let path = std::env::temp_dir().join(format!("nd-pictures-{}", std::process::id()));
        for kind in [b"subp", b"clcp"] {
            let mut film = whole.clone();
            film[handler..handler + 4].copy_from_slice(kind);
            std::fs::write(&path, film).unwrap();
            let read = embedded_webvtt(&path, 0, &AtomicBool::new(false));
            assert_eq!(read.unwrap(), OTHER_TRACK);
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// GStreamer's Matroska muxer indexes no subtitle blocks: the whole file
    /// is read, with the same lines.
    #[test]
    fn unindexed_tracks_are_demuxed() {
        crate::pipeline::init().unwrap();
        let dir = std::env::temp_dir();
        let lines = dir.join(format!("nd-unindexed-{}.srt", std::process::id()));
        let film = dir.join(format!("nd-unindexed-{}.mkv", std::process::id()));
        std::fs::write(
            &lines,
            "1\n00:00:01,000 --> 00:00:02,500\nFirst <i>line</i>\n\n2\n00:00:04,000 --> 00:00:05,000\nSecond & last\n",
        )
        .unwrap();
        crate::pipeline::write_test_media(&format!(
            "matroskamux name=mux ! filesink location=\"{}\" \
             videotestsrc num-buffers=12 ! video/x-raw,width=16,height=16,framerate=2/1 \
             ! vp8enc deadline=1 ! mux. filesrc location=\"{}\" ! subparse ! mux.",
            film.display(),
            lines.display()
        ));
        let file = std::fs::File::open(&film).unwrap();
        assert!(
            crate::matroska::subtitle_cues(&file, 0).is_none(),
            "no index to the lines"
        );
        let read = embedded_webvtt(&film, 0, &AtomicBool::new(false));
        let cancelled = embedded_webvtt(&film, 0, &AtomicBool::new(true));
        std::fs::remove_file(&film).unwrap();
        std::fs::remove_file(&lines).unwrap();
        assert!(matches!(cancelled, Err(crate::NdError::Unsupported(_))));
        // GStreamer's muxer drops the italics when it writes the line.
        assert_eq!(read.unwrap(), MAIN_TRACK.replace("<i>line</i>", "line"));
    }

    /// Every truncation of the fixtures and every byte of their headers set
    /// to each of three values reads as lines, nothing or an error, never a
    /// panic or a hang.
    #[test]
    fn damaged_files_are_refused() {
        let scratch = std::env::temp_dir().join(format!("nd-damaged-{}", std::process::id()));
        for name in ["subtitles-indexed.mkv", "subtitles.mp4"] {
            let bytes = std::fs::read(fixture(name)).unwrap();
            let read = |damaged: &[u8]| {
                std::fs::write(&scratch, damaged).unwrap();
                let file = std::fs::File::open(&scratch).unwrap();
                let _ = crate::matroska::subtitle_cues(&file, 1);
                let _ = crate::matroska::video_keyframes(&file, 0);
                let _ = mp4::mp4_cues(&file, 1);
            };
            for length in 0..bytes.len() {
                read(bytes.get(..length).unwrap());
            }
            for at in 0..bytes.len() {
                for value in [0x00, 0x7F, 0xFF] {
                    let mut damaged = bytes.clone();
                    if let Some(byte) = damaged.get_mut(at) {
                        *byte = value;
                    }
                    read(&damaged);
                }
            }
        }
        std::fs::remove_file(&scratch).unwrap();
    }

    #[test]
    fn unusable_subtitle_file_refused() {
        use crate::NdError;
        let scratch = std::env::temp_dir().join(format!("nd-unusable-{}", std::process::id()));
        std::fs::create_dir(&scratch).unwrap();
        let prose = scratch.join("prose.srt");
        std::fs::write(&prose, "no line has a time\n").unwrap();

        // Refused before GStreamer opens it, which on a FIFO would never end.
        assert!(matches!(webvtt(&scratch), Err(NdError::Unsupported(_))));
        for container in [Container::Matroska, Container::Mp4] {
            let read = |path| demuxed::demuxed_cues(path, container, 0, &AtomicBool::new(false));
            assert!(matches!(read(&scratch), Err(NdError::Unsupported(_))));
            assert!(matches!(read(&prose), Err(NdError::Gst(_))));
        }
        assert!(webvtt(&prose).is_err());
        let long = scratch.join("long.srt");
        std::fs::write(&long, "1\n00:00:00,000 --> 00:00:01,000\nline\n\n").unwrap();
        let file = std::fs::File::options().write(true).open(&long).unwrap();
        file.set_len(MAX_SUBTITLE_BYTES + 1).unwrap();
        assert!(matches!(webvtt(&long), Err(NdError::Unsupported(_))));
        let fifo = scratch.join("film.mkv");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        assert!(embedded_webvtt(&fifo, 0, &AtomicBool::new(false)).is_err());
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn colors_read_as_mpv_writes_them() {
        assert_eq!(Argb::parse("#80000000"), Some(Argb(0x8000_0000)));
        assert_eq!(Argb::parse("#FFE14D"), Some(Argb(0xFFFF_E14D)));
        assert_eq!(
            Argb::parse("#ffffe14d").map(Argb::css).as_deref(),
            Some("#FFE14DFF")
        );
        for text in ["FFFFFF", "#FFF", "#GGGGGGGG", "#+FFFFFFF", "", "#"] {
            assert_eq!(Argb::parse(text), None, "{text}");
        }
    }

    #[test]
    fn style_takes_valid_settings() {
        let mut style = SubtitleStyle::default();
        style.set("size", StyleValue::Integer(48)).unwrap();
        style.set("backdrop", StyleValue::Text("box")).unwrap();
        style
            .set("shadow-color", StyleValue::Text("#C0000000"))
            .unwrap();
        style.set("bold", StyleValue::Flag(true)).unwrap();
        style.set("added-later", StyleValue::Flag(true)).unwrap();
        assert_eq!(style.size, 48);
        assert_eq!(style.backdrop, Backdrop::Box);
        assert_eq!(style.shadow_color, Argb(0xC000_0000));
        assert!(style.bold);
    }

    #[test]
    fn style_refuses_bad_settings() {
        let mut style = SubtitleStyle::default();
        for (key, value) in [
            ("size", StyleValue::Integer(0)),
            ("size", StyleValue::Integer(241)),
            ("margin", StyleValue::Integer(-1)),
            ("color", StyleValue::Text("white")),
            ("backdrop", StyleValue::Text("glow")),
            ("outline-size", StyleValue::Number(f64::NAN)),
            ("shadow-offset", StyleValue::Number(21.0)),
            ("bold", StyleValue::Text("yes")),
            ("font", StyleValue::Text(&"x".repeat(129))),
        ] {
            assert!(style.set(key, value).is_err(), "{key} {value:?}");
        }
        assert_eq!(
            style,
            SubtitleStyle::default(),
            "a refused value changes nothing"
        );
    }
}
