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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;

pub use sound_pass::SoundPass;

mod sound_pass;

/// The shortest segment: key frames closer than this share one.
const MIN_SEGMENT: u64 = 4_000_000_000;
/// The largest segment made, a guard against a file whose key frames are
/// minutes apart.
const MAX_SEGMENT_BYTES: usize = 256 << 20;
/// The queues of a segment's tracks hold up to its size whatever the time:
/// a file that interleaves its sound seconds away from the picture would
/// fill a queue bounded in time before the muxer had both.
const QUEUE: &str = "max-size-buffers=0 max-size-time=0 max-size-bytes=268435456";
/// Silence where a track starts late, pauses or ends early: a receiver waits
/// for sound it does not get. Until [`settle_gap_filler`], only Matroska's
/// rounding of times to the millisecond is tolerated.
const FILL_GAPS: &str = "audiorate name=gaps tolerance=2000000";
/// From an audio track of any format to raw sound.
const DECODE_SOUND: &str = "decodebin name=decoder ! audioconvert ! audioresample";
/// How far a track's times may stray before samples are added or dropped:
/// recorders stamp sound some milliseconds off, and each correction clicks.
const SOUND_JITTER: u64 = 40_000_000;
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
/// How much of the film past a cut's end is read, in nanoseconds: the encoder
/// gives a frame only once it has the next.
const READ_PAST_END: u64 = 1_000_000_000;
/// How long a pull waits before the cut checks for errors and cancellation.
const PULL_SLICE: Duration = Duration::from_millis(200);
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
            None => None,
            Some((place, track)) => {
                let caps = track.caps()?;
                let stream = caps.structure(0)?;
                Some(
                    match (stream.name().as_str(), stream.get::<i32>("mpegversion")) {
                        ("audio/mpeg", Ok(2 | 4)) => RemuxSound::Copied {
                            place,
                            parser: "aacparse",
                            format: SoundFormat::of_track(stream)?,
                        },
                        ("audio/mpeg", Ok(1)) if crate::media::mp3_or_aac(stream) => {
                            RemuxSound::Copied {
                                place,
                                parser: "mpegaudioparse",
                                format: SoundFormat::of_track(stream)?,
                            }
                        }
                        _ if can_encode_to_aac(&caps) => RemuxSound::Encoded { place },
                        _ => return None,
                    },
                )
            }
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
        let longest = self
            .segments
            .iter()
            .map(|(start, end)| end.saturating_sub(*start))
            .max()
            .unwrap_or(0);
        let mut playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:{}\n",
            seconds(longest).ceil()
        );
        for (index, (start, end)) in self.segments.iter().enumerate() {
            playlist.push_str(&format!(
                "#EXTINF:{:.3},\n{index}.ts\n",
                seconds(end.saturating_sub(*start))
            ));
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
        let &(start, end) = self
            .segments
            .get(index)
            .ok_or_else(|| crate::NdError::Unsupported(format!("no segment {index}")))?;
        if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return Err(crate::NdError::Unsupported(format!(
                "{}: not a regular file",
                path.display()
            )));
        }
        // From the segment before: the picture's decode times and the sound
        // encoder reach this segment's start as they do when the film runs
        // on, so one segment joins the last.
        let warm_up = index
            .checked_sub(1)
            .and_then(|before| self.segments.get(before))
            .map_or(start, |(before, _)| *before);
        // The film may end that much after its length (see `new`).
        let film_end = self
            .segments
            .last()
            .map_or(end, |(_, end)| end.saturating_add(self.lead));
        let last = index + 1 == self.segments.len();
        let span = Span {
            warm_up,
            start,
            end: if last { film_end } else { end },
        };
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
                sound_pass.take(place, span, film_end.saturating_add(READ_PAST_END))?
            && let Some(segment) = cut(Some(CutSound::Pass(&mut run)))?
        {
            // Nothing follows the last segment: the film is let go of.
            if !last {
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
}

/// The times of one cut, in nanoseconds: `[start, end)` is kept, and the film
/// is read from `warm_up` on.
#[derive(Clone, Copy)]
struct Span {
    warm_up: u64,
    start: u64,
    end: u64,
}

/// The sound of one segment.
enum CutSound<'a> {
    /// The next frames of the film's encoded sound.
    Pass(&'a mut sound_pass::Running),
    /// The film's track, read for this segment alone.
    Track(&'a RemuxSound),
    /// Encoded silence, where the film's track has nothing.
    Silence(SoundFormat),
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

/// Cuts `span` of `path` into MPEG-TS, before `deadline`. `None` when
/// `sound` has nothing in the span, or its run cannot go on.
fn cut_segment(
    path: &Path,
    mut sound: Option<CutSound>,
    span: Span,
    cancel: &AtomicBool,
    deadline: Instant,
) -> crate::Result<Option<Vec<u8>>> {
    let Span {
        warm_up,
        start,
        end,
    } = span;
    let to = end.saturating_add(READ_PAST_END);
    let gst_error = |err: &dyn std::fmt::Display| crate::NdError::Gst(err.to_string());
    let sound_branch = match sound {
        None => String::new(),
        Some(CutSound::Pass(_)) => {
            "appsrc name=sound-out format=time max-bytes=0 ! mux. ".to_owned()
        }
        Some(CutSound::Track(RemuxSound::Copied { place, parser, .. })) => {
            format!(
                "demux.audio_{place} ! queue name=sound {QUEUE} ! {parser} name=sound-out ! mux. "
            )
        }
        Some(CutSound::Track(RemuxSound::Encoded { place })) => format!(
            "demux.audio_{place} ! queue name=sound {QUEUE} ! {DECODE_SOUND} ! {FILL_GAPS} ! {} ! mux. ",
            SoundFormat::ENCODED.to_aac()
        ),
        Some(CutSound::Silence(format)) => format!(
            "audiotestsrc wave=silence samplesperbuffer=1024 timestamp-offset={warm_up} \
             num-buffers={} ! {} ! mux. ",
            u128::from(end.saturating_sub(warm_up)) * u128::from(format.rate)
                / 1_000_000_000
                / AAC_FRAME
                + 2,
            format.to_aac()
        ),
    };
    let description = format!(
        "filesrc name=source ! matroskademux name=demux \
         demux.video_0 ! queue name=picture {QUEUE} ! h264parse config-interval=-1 \
         ! h264timestamper ! capsfilter name=picture-out \
           caps=video/x-h264,stream-format=byte-stream,alignment=au ! mux. \
         {sound_branch}mpegtsmux name=mux ! appsink name=segment sync=false"
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|err| gst_error(&err))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| crate::NdError::Gst("a segment description is a pipeline".into()))?;
    let guard = crate::pipeline::PipelineGuard::new(pipeline);
    let pipeline = guard.pipeline();
    let element = |name: &str| element(pipeline, name);
    // As a property, so a file name that is not UTF-8 opens as it is.
    element("source")?.set_property("location", path);
    // Before the other probes, which must count only what follows the seek.
    let (opening, film_start) = mpsc::sync_channel(1);
    for name in ["picture", "sound"] {
        let Some(queue) = pipeline.by_name(name) else {
            continue;
        };
        if let Some(pad) = queue.static_pad("src") {
            keep_film_time(&pad, warm_up, to);
        }
        if let Some(pad) = queue.static_pad("sink") {
            let decoded = matches!(sound, Some(CutSound::Track(RemuxSound::Encoded { .. })));
            drop_until_flushed(&pad, &opening, name == "sound" && decoded);
        }
    }
    let decoded = pipeline
        .by_name("gaps")
        .map(|gaps| settle_gap_filler(&gaps));
    // The tracks left out stay unlinked: the demuxer goes on with the linked
    // ones, where a sink for each would hold it while the pipeline pauses.
    end_at_next_segment(&element("picture")?, start, end);
    // An AAC encoder starts with 1024 samples of its own, which MPEG-TS has no
    // field to tell a player to skip: the encoded sound is stamped that much
    // earlier, or it plays behind the picture.
    let encoded = match sound {
        Some(CutSound::Silence(format)) => Some(format),
        Some(CutSound::Pass(_) | CutSound::Track(RemuxSound::Encoded { .. })) => {
            Some(SoundFormat::ENCODED)
        }
        _ => None,
    };
    if let Some(format) = encoded
        && !matches!(sound, Some(CutSound::Pass(_)))
    {
        align_sound_frames(&element("sound-frames")?, format);
    }
    let sound_delay = encoded.map_or(gst::ClockTime::ZERO, |format| format.time_of(AAC_FRAME));
    let kept = start_at_segment(
        &element("picture-out")?,
        element("sound-out").ok().as_ref(),
        sound_delay,
        start,
        end,
    );
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|err| gst_error(&err))?;
    let sink = element("segment")?;
    let bus = bus(pipeline)?;
    // MP3 has no silence to put in its place: that track goes on as it is.
    let silence_fits = matches!(
        sound,
        Some(
            CutSound::Pass(_)
                | CutSound::Track(
                    RemuxSound::Encoded { .. }
                        | RemuxSound::Copied {
                            parser: "aacparse",
                            ..
                        }
                )
        )
    ) && gst::ElementFactory::find("avenc_aac").is_some();
    // Ends the cut on an error; `false` when what failed is a sound decoder
    // that had nothing to give: the first packet of a track may only prime it.
    let running = || -> crate::Result<bool> {
        if let Some((error, source)) = crate::pipeline::file_error(&bus, path) {
            let in_decoder =
                pipeline
                    .by_name("decoder")
                    .zip(source)
                    .is_some_and(|(decoder, source)| {
                        source == decoder || source.has_as_ancestor(&decoder)
                    });
            let starved = decoded
                .as_ref()
                .is_some_and(|decoded| !decoded.load(Ordering::Relaxed));
            return if in_decoder && starved {
                Ok(false)
            } else {
                Err(error)
            };
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::NdError::Unsupported(format!(
                "{}: the segment is no longer wanted",
                path.display()
            )));
        }
        if Instant::now() > deadline {
            return Err(crate::NdError::Gst(format!(
                "{}: the segment did not end in time",
                path.display()
            )));
        }
        Ok(true)
    };
    // First: until it is moved, the run reads the film as fast as it can.
    if let Some(CutSound::Pass(pass)) = &mut sound
        && !pass.open(&running)?
    {
        return Ok(None);
    }
    if !seek_from_opening(pipeline, &film_start, warm_up, to, &running)? {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    // Adds what the muxer has ready within `wait`: `false` for nothing.
    let mut collect = |wait: gst::ClockTime| -> crate::Result<bool> {
        let Some(sample) = sink.emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&wait])
        else {
            return Ok(false);
        };
        if let Some(map) = sample
            .buffer()
            .and_then(|buffer| buffer.map_readable().ok())
        {
            bytes.extend_from_slice(&map);
        }
        if bytes.len() > MAX_SEGMENT_BYTES {
            return Err(crate::NdError::Unsupported(format!(
                "{}: a segment over {MAX_SEGMENT_BYTES} bytes",
                path.display()
            )));
        }
        Ok(true)
    };
    if let Some(CutSound::Pass(pass)) = &mut sound {
        let mut wanted = || {
            while collect(gst::ClockTime::ZERO)? {}
            running()
        };
        if !pass.feed(&element("sound-out")?, span, &mut wanted)? {
            return Ok(None);
        }
    }
    let slice = gst::ClockTime::try_from(PULL_SLICE).unwrap_or_default();
    while !sink.property::<bool>("eos") {
        if !running()? {
            return Ok(None);
        }
        collect(slice)?;
    }
    if !running()? || (silence_fits && !kept.sound.load(Ordering::Relaxed)) {
        return Ok(None);
    }
    if !kept.picture.load(Ordering::Relaxed) {
        return Err(crate::NdError::Gst(format!(
            "{}: the segment holds no picture",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

fn element(pipeline: &gst::Pipeline, name: &str) -> crate::Result<gst::Element> {
    pipeline
        .by_name(name)
        .ok_or_else(|| crate::NdError::Gst(format!("segment element {name} is missing")))
}

fn bus(pipeline: &gst::Pipeline) -> crate::Result<gst::Bus> {
    pipeline
        .bus()
        .ok_or_else(|| crate::NdError::Gst("the pipeline has no bus".into()))
}

/// Once `film_start` gives the film's first timestamp, has the demuxer read
/// from `from` to `to`, in nanoseconds of the film. `false` as soon as
/// `running` says so.
fn seek_from_opening(
    pipeline: &gst::Pipeline,
    film_start: &mpsc::Receiver<gst::ClockTime>,
    from: u64,
    to: u64,
    running: &dyn Fn() -> crate::Result<bool>,
) -> crate::Result<bool> {
    let film_start = loop {
        if !running()? {
            return Ok(false);
        }
        if let Ok(film_start) = film_start.recv_timeout(PULL_SLICE) {
            break film_start;
        }
    };
    // The demuxer counts a seek from the film's first timestamp, where the
    // file's index, and so the plan, gives the timestamps themselves.
    let from_film_start =
        |time: u64| gst::ClockTime::from_nseconds(time).saturating_sub(film_start);
    let seek = gst::event::Seek::new(
        1.0,
        gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
        gst::SeekType::Set,
        from_film_start(from),
        gst::SeekType::Set,
        from_film_start(to),
    );
    if !element(pipeline, "demux")?.send_event(seek) {
        return Err(crate::NdError::Gst(
            "the demuxer refused the segment's seek".into(),
        ));
    }
    Ok(true)
}

/// Widens the gap filler's tolerance to [`SOUND_JITTER`] once its first sound
/// has set where the segment's sound starts, which must be exact. Tells
/// whether there was any.
fn settle_gap_filler(gaps: &gst::Element) -> Arc<AtomicBool> {
    let started = Arc::new(AtomicBool::new(false));
    if let Some(pad) = gaps.static_pad("src") {
        let started = started.clone();
        let gaps = gaps.downgrade();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            started.store(true, Ordering::Relaxed);
            if let Some(gaps) = gaps.upgrade() {
                gaps.set_property("tolerance", SOUND_JITTER);
            }
            gst::PadProbeReturn::Remove
        });
    }
    started
}

/// Drops what a track sends before the cut's flushing seek. `opening` gets the
/// film's first timestamp, known once the demuxer has read the header and sent
/// a track's first buffer.
///
/// The demuxer is let read the header first because a seek it gets before
/// lands wrong in films whose clusters have size fields of different lengths.
/// What it sends meanwhile must not reach the AAC encoder, which cannot be
/// flushed.
///
/// `drop_gaps` keeps the demuxer's gap events from a decoder: `vorbisdec`
/// fails on one that comes before its first sound, and [`FILL_GAPS`] puts
/// silence there anyway.
fn drop_until_flushed(pad: &gst::Pad, opening: &mpsc::SyncSender<gst::ClockTime>, drop_gaps: bool) {
    let opening = opening.clone();
    let flushed = AtomicBool::new(false);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::EVENT_DOWNSTREAM
            | gst::PadProbeType::EVENT_FLUSH,
        move |pad, info| {
            match &info.data {
                Some(gst::PadProbeData::Event(event)) => match event.type_() {
                    gst::EventType::FlushStop => flushed.store(true, Ordering::Relaxed),
                    gst::EventType::Eos if !flushed.load(Ordering::Relaxed) => {
                        return gst::PadProbeReturn::Drop;
                    }
                    gst::EventType::Gap if drop_gaps => return gst::PadProbeReturn::Drop,
                    _ => {}
                },
                Some(gst::PadProbeData::Buffer(_)) if !flushed.load(Ordering::Relaxed) => {
                    tell_film_start(pad, &opening);
                    return gst::PadProbeReturn::Drop;
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}

/// Sends the film's first timestamp, from the segment of a demuxer's `pad`
/// before any seek.
fn tell_film_start(pad: &gst::Pad, opening: &mpsc::SyncSender<gst::ClockTime>) {
    let film_start = pad
        .sticky_event::<gst::event::Segment>(0)
        .and_then(|event| {
            let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
            segment.start()?.checked_sub(segment.time()?)
        });
    // Full: another buffer told it first.
    let _ = opening.try_send(film_start.unwrap_or_default());
}

/// Starts the AAC encoder on a 1024-sample frame boundary of the film, so
/// every cut frames the sound alike and one segment's sound ends where the
/// next one's starts, whatever point each cut began decoding at.
fn align_sound_frames(converter: &gst::Element, format: SoundFormat) {
    let Some(pad) = converter.static_pad("sink") else {
        return;
    };
    let aligned = AtomicBool::new(false);
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if aligned.load(Ordering::Relaxed) {
            return gst::PadProbeReturn::Ok;
        }
        let Some(segment) = pad
            .sticky_event::<gst::event::Segment>(0)
            .and_then(|event| event.segment().downcast_ref::<gst::ClockTime>().cloned())
        else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let Some((pts, shown)) = buffer
            .pts()
            .and_then(|pts| Some((pts, segment.to_stream_time(pts)?)))
        else {
            return gst::PadProbeReturn::Ok;
        };
        let sample =
            (u128::from(shown.nseconds()) * u128::from(format.rate) + 500_000_000) / 1_000_000_000;
        let skip = (AAC_FRAME - sample % AAC_FRAME) % AAC_FRAME;
        let Ok(skip_bytes) = usize::try_from(skip * format.sample_bytes()) else {
            return gst::PadProbeReturn::Drop;
        };
        if skip_bytes >= buffer.size() {
            return gst::PadProbeReturn::Drop;
        }
        aligned.store(true, Ordering::Relaxed);
        if skip_bytes == 0 {
            return gst::PadProbeReturn::Ok;
        }
        let Ok(mut rest) = buffer.copy_region(gst::BufferCopyFlags::all(), skip_bytes..) else {
            return gst::PadProbeReturn::Drop;
        };
        let skipped = format.time_of(skip);
        if let Some(rest) = rest.get_mut() {
            rest.set_pts(pts + skipped);
            rest.set_duration(
                buffer
                    .duration()
                    .map(|duration| duration.saturating_sub(skipped)),
            );
        }
        *buffer = rest;
        gst::PadProbeReturn::Ok
    });
}

/// Makes the demuxer's segments count from the film's start, so the muxer
/// stamps the film's timestamps and not ones counted from the seek. They stop
/// at `to` and start no later than `from`, in nanoseconds: the demuxer holds
/// them to the film's first timestamp and the length the file states, and the
/// gap filler puts silence only inside them.
fn keep_film_time(pad: &gst::Pad, from: u64, to: u64) {
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::PadProbeData::Event(event)) = &mut info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Segment(segment) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(mut segment) = segment.segment().downcast_ref::<gst::ClockTime>().cloned() else {
            return gst::PadProbeReturn::Ok;
        };
        let start = segment
            .start()
            .min(Some(gst::ClockTime::from_nseconds(from)));
        segment.set_start(start);
        segment.set_base(segment.start());
        segment.set_time(segment.start());
        segment.set_stop(gst::ClockTime::from_nseconds(to));
        *event = gst::event::Segment::builder(&segment)
            .seqnum(event.seqnum())
            .build();
        gst::PadProbeReturn::Ok
    });
}

/// Whether a cut kept anything of each track.
#[derive(Default)]
struct Kept {
    picture: Arc<AtomicBool>,
    sound: Arc<AtomicBool>,
}

/// Drops what was read only to warm up: pictures decoded before the key
/// frame shown at `start`, and sound frames whose middle falls outside
/// `[start, end)`, so each frame plays in one segment however its start was
/// rounded. Pictures go by decode
/// order, as [`end_at_next_segment`] cuts them: those decoded after the key
/// frame but shown before it belong here. Sound is stamped `sound_delay`
/// earlier first. Times are read through each pad's segment:
/// `h264timestamper` moves its timestamps 1000 hours on so that decode times
/// before zero stay positive.
fn start_at_segment(
    picture: &gst::Element,
    sound: Option<&gst::Element>,
    sound_delay: gst::ClockTime,
    start: u64,
    end: u64,
) -> Kept {
    let kept = Kept::default();
    let start = gst::ClockTime::from_nseconds(start);
    let end = gst::ClockTime::from_nseconds(end);
    let drop_early = |sound: bool| {
        let (delay, started) = if sound {
            (sound_delay, kept.sound.clone())
        } else {
            (gst::ClockTime::ZERO, kept.picture.clone())
        };
        move |pad: &gst::Pad, info: &mut gst::PadProbeInfo| {
            let Some(segment) = pad.sticky_event::<gst::event::Segment>(0) else {
                return gst::PadProbeReturn::Ok;
            };
            let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>().cloned() else {
                return gst::PadProbeReturn::Ok;
            };
            // Whether the buffer stays, after it is stamped `delay` earlier;
            // one stamped before the segment's start is the encoder's own.
            let keep = |buffer: &mut gst::BufferRef| {
                let Some(pts) = buffer.pts() else {
                    return true;
                };
                let Some(pts) = pts
                    .checked_sub(delay)
                    .filter(|pts| *pts >= segment.start().unwrap_or(gst::ClockTime::ZERO))
                else {
                    return false;
                };
                buffer.set_pts(pts);
                if let Some(dts) = buffer.dts() {
                    buffer.set_dts(dts.checked_sub(delay));
                }
                let Some(shown) = segment.to_stream_time(pts) else {
                    return true;
                };
                if sound {
                    // The microsecond settles a middle right on a bound, which
                    // rounding puts on either side of it in two cuts.
                    let middle = shown
                        + buffer.duration().unwrap_or(gst::ClockTime::ZERO) / 2
                        + gst::ClockTime::from_useconds(1);
                    let plays = middle >= start && middle < end;
                    if plays {
                        started.store(true, Ordering::Relaxed);
                    }
                    return plays;
                }
                let starts = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
                    && shown + gst::ClockTime::from_mseconds(1) >= start;
                if starts {
                    started.store(true, Ordering::Relaxed);
                }
                started.load(Ordering::Relaxed)
            };
            match &mut info.data {
                Some(gst::PadProbeData::BufferList(list)) => {
                    list.make_mut().foreach_mut(|mut buffer, _| {
                        let kept = keep(buffer.make_mut());
                        std::ops::ControlFlow::Continue(kept.then_some(buffer))
                    });
                    gst::PadProbeReturn::Ok
                }
                Some(gst::PadProbeData::Buffer(buffer)) => {
                    if keep(buffer.make_mut()) {
                        gst::PadProbeReturn::Ok
                    } else {
                        gst::PadProbeReturn::Drop
                    }
                }
                _ => gst::PadProbeReturn::Ok,
            }
        }
    };
    let types = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
    if let Some(pad) = picture.static_pad("src") {
        pad.add_probe(types, drop_early(false));
    }
    if let Some(pad) = sound.and_then(|sound| sound.static_pad("src")) {
        pad.add_probe(types, drop_early(true));
    }
    kept
}

/// Drops the picture that belongs to the next segment: from its key frame on,
/// in decoding order.
fn end_at_next_segment(picture: &gst::Element, start: u64, end: u64) {
    let end_time = gst::ClockTime::from_nseconds(end);
    let start_time = gst::ClockTime::from_nseconds(start);
    if let Some(pad) = picture.static_pad("sink") {
        let ended = AtomicBool::new(false);
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let Some(buffer) = info.buffer() else {
                return gst::PadProbeReturn::Ok;
            };
            let next_key_frame = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
                && buffer.pts().is_some_and(|pts| {
                    pts > start_time && pts + gst::ClockTime::from_mseconds(1) >= end_time
                });
            if next_key_frame {
                ended.store(true, Ordering::Relaxed);
            }
            if ended.load(Ordering::Relaxed) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    #[test]
    fn segments_start_at_key_frames_four_seconds_apart() {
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
            lead: 0,
            sound: None,
        };
        assert_eq!(
            plan.playlist(),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:5\n#EXTINF:5.000,\n0.ts\n#EXTINF:4.500,\n1.ts\n#EXT-X-ENDLIST\n"
        );
    }
}
