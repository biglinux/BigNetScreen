//! A Matroska film whose picture a Chromecast decodes, sent in a container
//! the Chromecast opens: HLS of MPEG-TS segments.
//!
//! The picture is copied, never encoded again, and so is AAC or MP3 sound;
//! any other sound (AC3, DTS, Opus…) is the only part encoded, to AAC.
//! Matroska stores only when each picture shows, and `h264timestamper` gives
//! back when it decodes, which MPEG-TS needs for pictures shown out of order.
//! The segments start at the key frames the file's Cues list, so the
//! playlist gives the receiver the film's length and lets it seek, and each
//! segment is cut from the file when the receiver asks for it.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use gstreamer as gst;

use cut::{CutSound, READ_PAST_END, Span, cut_segment};
pub use sound_pass::SoundPass;

mod cut;
mod sound_pass;

/// The shortest segment: key frames closer than this share one.
const MIN_SEGMENT: u64 = 4_000_000_000;
/// The samples of one AAC frame.
const AAC_FRAME: u128 = 1024;
/// What every cut runs, sound parsers included: a machine without one keeps
/// the film on the decoding path.
const CUT_ELEMENTS: [&str; 7] = [
    "matroskademux",
    "h264parse",
    "h264timestamper",
    "mpegtsmux",
    "aacparse",
    "mpegaudioparse",
    "audiorate",
];
/// How long a segment may take to cut.
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(30);

/// The sound of a film sent as segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemuxSound {
    /// The `place`-th audio track, copied through `parser`.
    Copied {
        place: u32,
        parser: &'static str,
        format: SoundFormat,
    },
    /// The `place`-th audio track, encoded to AAC.
    Encoded { place: u32 },
}

impl RemuxSound {
    /// What becomes of the `place`-th audio track, of format `caps`; `None`
    /// when it needs encoding this machine cannot do.
    fn of_track(place: u32, caps: &gst::Caps) -> Option<Self> {
        let stream = caps.structure(0)?;
        let parser = match (stream.name().as_str(), stream.get::<i32>("mpegversion")) {
            ("audio/mpeg", Ok(2 | 4)) => "aacparse",
            ("audio/mpeg", Ok(1)) if crate::media::mp3_or_aac(stream) => "mpegaudioparse",
            _ => return can_encode_to_aac(caps).then_some(Self::Encoded { place }),
        };
        Some(Self::Copied {
            place,
            parser,
            format: SoundFormat::of_track(stream)?,
        })
    }
}

/// What AAC sound is encoded from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoundFormat {
    pub rate: u32,
    pub channels: u32,
}

impl SoundFormat {
    /// What a track is encoded at.
    const ENCODED: Self = Self {
        rate: 48_000,
        channels: 2,
    };

    fn of_track(stream: &gst::StructureRef) -> Option<Self> {
        let positive = |field| u32::try_from(stream.get::<i32>(field).ok()?).ok();
        Some(Self {
            rate: positive("rate").filter(|rate| *rate > 0)?,
            channels: positive("channels").filter(|channels| *channels > 0)?,
        })
    }

    /// From raw sound to AAC.
    fn to_aac(self) -> String {
        format!(
            "audio/x-raw,format=F32LE,layout=interleaved,rate={},channels={} \
             ! audioconvert name=sound-frames ! avenc_aac bitrate=192000 \
             ! aacparse name=sound-out",
            self.rate, self.channels
        )
    }

    /// The bytes of one `F32LE` sample of every channel.
    fn sample_bytes(self) -> u128 {
        u128::from(self.channels) * 4
    }

    /// The time `samples` last.
    fn time_of(self, samples: u128) -> gst::ClockTime {
        let nanoseconds = samples * 1_000_000_000 / u128::from(self.rate);
        gst::ClockTime::from_nseconds(u64::try_from(nanoseconds).unwrap_or(u64::MAX))
    }
}

/// How a film is sent as segments: where each starts and ends, in
/// nanoseconds, and what becomes of its sound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemuxPlan {
    segments: Vec<(u64, u64)>,
    /// When the film's picture starts.
    lead: u64,
    sound: Option<RemuxSound>,
}

impl RemuxPlan {
    /// The plan for sending `path` with its `audio`-th audio track, or none.
    /// A track the file lacks sends no sound. Blocking.
    ///
    /// `None` when the file is not Matroska with Cues for its picture, when
    /// its picture starts too late for the first segment to hold any, goes on
    /// past the file's length or is one not every Chromecast decodes
    /// (`media::cast_plays_stream`), or when its sound needs encoding this
    /// machine cannot do.
    pub fn new(path: &Path, audio: Option<u32>) -> Option<Self> {
        use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
        // A file swapped for a FIFO would block the open and every cut.
        if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return None;
        }
        let file = std::fs::File::open(path).ok()?;
        let (keyframes, duration) = crate::matroska::video_keyframes(&file, MIN_SEGMENT)?;
        let lead = *keyframes.first()?;
        // Some muxers count the length from the first picture, not from zero.
        let end = duration.saturating_add(lead);
        if lead >= MIN_SEGMENT || *keyframes.last()? >= end {
            return None;
        }
        let discovered =
            crate::media::discover(&crate::media::MediaSource::File(path.to_path_buf()))?;
        let [picture] = discovered.video_streams().try_into().ok()?;
        let picture = picture.caps()?;
        let picture = picture.structure(0)?;
        if picture.name() != "video/x-h264"
            || !crate::media::cast_plays_stream(picture)
            || !CUT_ELEMENTS
                .iter()
                .all(|name| gst::ElementFactory::find(name).is_some())
        {
            return None;
        }
        let track = audio.and_then(|place| {
            let track = discovered
                .audio_streams()
                .into_iter()
                .nth(usize::try_from(place).ok()?)?;
            Some((place, track))
        });
        let sound = match track {
            Some((place, track)) => Some(RemuxSound::of_track(place, &track.caps()?)?),
            None => None,
        };
        Some(Self {
            segments: segments(&keyframes, duration)?,
            lead,
            sound,
        })
    }

    /// What becomes of the sound; `None` for a film sent without it.
    pub fn sound(&self) -> Option<&RemuxSound> {
        self.sound.as_ref()
    }

    /// The HLS media playlist, segments named `0.ts`, `1.ts`…
    pub fn playlist(&self) -> String {
        let seconds = |nanoseconds: u64| nanoseconds as f64 / 1e9;
        let lengths: Vec<u64> = (0..self.segments.len())
            .filter_map(|index| self.span(index))
            .map(|span| span.end.saturating_sub(span.start))
            .collect();
        let longest = lengths.iter().copied().max().unwrap_or(0);
        let mut playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:{}\n",
            seconds(longest).ceil()
        );
        for (index, length) in lengths.into_iter().enumerate() {
            playlist.push_str(&format!("#EXTINF:{:.3},\n{index}.ts\n", seconds(length)));
        }
        playlist.push_str("#EXT-X-ENDLIST\n");
        playlist
    }

    /// The `index`-th segment of `path`: its picture from the key frame it
    /// starts at up to the next segment's, its sound for the same time, in
    /// MPEG-TS on the film's own timeline. Blocking.
    ///
    /// Encoded sound goes on from the segment `sound_pass` last served.
    /// `cancel` stops the cut once it is set, as when the receiver gives up
    /// the request.
    ///
    /// # Errors
    ///
    /// No such segment, the file cannot be cut within 30 s,
    /// or `cancel` was set.
    pub fn segment(
        &self,
        path: &Path,
        index: usize,
        sound_pass: &SoundPass,
        cancel: &AtomicBool,
    ) -> crate::Result<Vec<u8>> {
        let span = self
            .span(index)
            .ok_or_else(|| crate::NdError::Unsupported(format!("no segment {index}")))?;
        if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return Err(crate::NdError::Unsupported(format!(
                "{}: not a regular file",
                path.display()
            )));
        }
        let deadline = Instant::now() + SEGMENT_TIMEOUT;
        let cut = |sound: Option<CutSound>| cut_segment(path, sound, span, cancel, deadline);
        crate::pipeline::init()?;
        let place = match self.sound {
            Some(RemuxSound::Encoded { place: track }) => Some(sound_pass::Place {
                path: path.to_path_buf(),
                track,
                index,
            }),
            _ => None,
        };
        if let Some(place) = &place
            && let Some(mut run) =
                sound_pass.take(place, span, self.film_end().saturating_add(READ_PAST_END))?
            && let Some(segment) = cut(Some(CutSound::Pass(&mut run)))?
        {
            if index + 1 == self.segments.len() {
                sound_pass.end(place.clone());
            } else {
                sound_pass.keep(run);
            }
            return Ok(segment);
        }
        if let Some(segment) = cut(self.sound.as_ref().map(CutSound::Track))? {
            return Ok(segment);
        }
        // Part of a film without its sound: the receiver still expects every
        // segment to have the same tracks.
        tracing::debug!(index, "no sound in this segment; sending silence");
        if let Some(place) = place {
            sound_pass.note_silence(place);
        }
        let format = match self.sound {
            Some(RemuxSound::Copied { format, .. }) => format,
            _ => SoundFormat::ENCODED,
        };
        cut(Some(CutSound::Silence(format)))?
            .ok_or_else(|| crate::NdError::Gst("silence was not encoded".into()))
    }

    /// What to cut for the `index`-th segment.
    fn span(&self, index: usize) -> Option<Span> {
        let &(start, end) = self.segments.get(index)?;
        // From the segment before: the picture's decode times and the sound
        // encoder reach this segment's start as they do when the film runs
        // on, so one segment joins the last.
        let warm_up = index
            .checked_sub(1)
            .and_then(|before| self.segments.get(before))
            .map_or(start, |(before, _)| *before);
        let last = index + 1 == self.segments.len();
        Some(Span {
            warm_up,
            start,
            end: if last { self.film_end() } else { end },
        })
    }

    /// Where the last picture ends: the film may go on past its length by the
    /// time it starts at (see [`Self::new`]).
    fn film_end(&self) -> u64 {
        let length = self.segments.last().map_or(0, |(_, end)| *end);
        length.saturating_add(self.lead)
    }
}

/// Whether this machine decodes `caps` and encodes AAC, which encoded sound
/// needs: without them every segment would fail to cut, where the decoding
/// path still plays the film.
fn can_encode_to_aac(caps: &gst::Caps) -> bool {
    gst::ElementFactory::find("avenc_aac").is_some()
        && gst::ElementFactory::factories_with_type(
            gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_AUDIO,
            gst::Rank::MARGINAL,
        )
        .iter()
        .any(|factory| factory.can_sink_any_caps(caps))
}

/// Segment bounds at the key frames, none shorter than [`MIN_SEGMENT`] but
/// the last, which ends with the film.
fn segments(keyframes: &[u64], duration: u64) -> Option<Vec<(u64, u64)>> {
    let mut starts = vec![0u64];
    for &time in keyframes {
        if time < duration && time.saturating_sub(*starts.last()?) >= MIN_SEGMENT {
            starts.push(time);
        }
    }
    let mut segments: Vec<(u64, u64)> = starts.windows(2).map(|pair| (pair[0], pair[1])).collect();
    segments.push((*starts.last()?, duration));
    Some(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn segments_start_at_key_frames() {
        let keyframes = [0, 2, 5, 6, 9, 13, 14].map(|s| s * SECOND);
        assert_eq!(
            segments(&keyframes, 15 * SECOND).unwrap(),
            [(0, 5), (5, 9), (9, 13), (13, 15)].map(|(a, b)| (a * SECOND, b * SECOND))
        );
    }

    #[test]
    fn playlist_lists_every_segment() {
        let plan = RemuxPlan {
            segments: vec![(0, 5 * SECOND), (5 * SECOND, 9_500_000_000)],
            // The last segment runs that much longer than the film's length.
            lead: 1_000_000_000,
            sound: None,
        };
        assert_eq!(
            plan.playlist(),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:6\n#EXTINF:5.000,\n0.ts\n#EXTINF:5.500,\n1.ts\n#EXT-X-ENDLIST\n"
        );
    }
}
