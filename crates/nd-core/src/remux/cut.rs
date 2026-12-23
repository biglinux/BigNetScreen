//! Cutting one segment of a film: its pipeline, and the probes that hold the
//! picture and the sound to the segment's bounds.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;

use super::{AAC_FRAME, RemuxSound, SoundFormat, sound_pass};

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
pub(super) const FILL_GAPS: &str = "audiorate name=gaps tolerance=2000000";
/// From an audio track of any format to raw sound.
pub(super) const DECODE_SOUND: &str = "decodebin name=decoder ! audioconvert ! audioresample";
/// How far a track's times may stray before samples are added or dropped:
/// recorders stamp sound some milliseconds off, and each correction clicks.
const SOUND_JITTER: u64 = 40_000_000;
/// How much of the film past a cut's end is read, in nanoseconds: the encoder
/// gives a frame only once it has the next.
pub(super) const READ_PAST_END: u64 = 1_000_000_000;
/// How long a pull waits before the cut checks for errors and cancellation.
const PULL_SLICE: Duration = Duration::from_millis(200);

/// The times of one cut, in nanoseconds: `[start, end)` is kept, and the film
/// is read from `warm_up` on.
#[derive(Clone, Copy)]
pub(super) struct Span {
    pub warm_up: u64,
    pub start: u64,
    pub end: u64,
}

/// The sound of one segment.
pub(super) enum CutSound<'a> {
    /// The next frames of the film's encoded sound.
    Pass(&'a mut sound_pass::Running),
    /// The film's track, read for this segment alone.
    Track(&'a RemuxSound),
    /// Encoded silence, where the film's track has nothing.
    Silence(SoundFormat),
}

/// Cuts `span` of `path` into MPEG-TS, before `deadline`. `None` when
/// `sound` has nothing in the span, or its run cannot go on.
pub(super) fn cut_segment(
    path: &Path,
    mut sound: Option<CutSound>,
    span: Span,
    cancel: &AtomicBool,
    deadline: Instant,
) -> crate::Result<Option<Vec<u8>>> {
    let to = span.end.saturating_add(READ_PAST_END);
    let (mut cut, film_start) = Cut::start(path, sound.as_ref(), span, cancel, deadline)?;
    // First: until it is moved, the run reads the film as fast as it can.
    if let Some(CutSound::Pass(pass)) = &mut sound
        && !pass.open(&|| cut.running())?
    {
        return Ok(None);
    }
    let running = || cut.running();
    if !seek_from_opening(
        cut.guard.pipeline(),
        &film_start,
        span.warm_up,
        to,
        &running,
    )? {
        return Ok(None);
    }
    if let Some(CutSound::Pass(pass)) = &mut sound {
        let frames = element(cut.guard.pipeline(), "sound-out")?;
        let mut wanted = || {
            while cut.collect(gst::ClockTime::ZERO)? {}
            cut.running()
        };
        if !pass.feed(&frames, span, &mut wanted)? {
            return Ok(None);
        }
    }
    let slice = gst::ClockTime::try_from(PULL_SLICE).unwrap_or_default();
    while !cut.sink.property::<bool>("eos") {
        if !cut.running()? {
            return Ok(None);
        }
        cut.collect(slice)?;
    }
    let silent = !cut.kept.sound.load(Ordering::Relaxed);
    if !cut.running()? || (silent && silence_fits(sound.as_ref())) {
        return Ok(None);
    }
    if !cut.kept.picture.load(Ordering::Relaxed) {
        return Err(crate::NdError::Gst(format!(
            "{}: the segment holds no picture",
            path.display()
        )));
    }
    Ok(Some(cut.bytes))
}

/// A cut under way.
struct Cut<'a> {
    path: &'a Path,
    guard: crate::pipeline::PipelineGuard,
    sink: gst::Element,
    bus: gst::Bus,
    /// Whether the film's sound decoder gave anything, for a cut with one.
    decoded: Option<Arc<AtomicBool>>,
    kept: Kept,
    cancel: &'a AtomicBool,
    deadline: Instant,
    bytes: Vec<u8>,
}

impl<'a> Cut<'a> {
    /// Sets the cut's pipeline playing, and gives where the film's first
    /// timestamp comes out.
    fn start(
        path: &'a Path,
        sound: Option<&CutSound>,
        span: Span,
        cancel: &'a AtomicBool,
        deadline: Instant,
    ) -> crate::Result<(Self, mpsc::Receiver<gst::ClockTime>)> {
        let Span {
            warm_up,
            start,
            end,
        } = span;
        let gst_error = |err: &dyn std::fmt::Display| crate::NdError::Gst(err.to_string());
        let pipeline = gst::parse::launch(&description(sound, span))
            .map_err(|err| gst_error(&err))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| crate::NdError::Gst("a segment description is a pipeline".into()))?;
        let guard = crate::pipeline::PipelineGuard::new(pipeline);
        let pipeline = guard.pipeline();
        let element = |name: &str| element(pipeline, name);
        // As a property, so a file name that is not UTF-8 opens as it is.
        element("source")?.set_property("location", path);
        // Before the other probes, which must count only what follows the seek.
        let decodes = matches!(sound, Some(CutSound::Track(RemuxSound::Encoded { .. })));
        let film_start = read_from_seek(pipeline, warm_up, end, decodes);
        let decoded = pipeline
            .by_name("gaps")
            .map(|gaps| settle_gap_filler(&gaps));
        // The tracks left out stay unlinked: the demuxer goes on with the linked
        // ones, where a sink for each would hold it while the pipeline pauses.
        end_at_next_segment(&element("picture")?, start, end);
        let encoded = encoded_format(sound);
        if let Some(format) = encoded
            && !matches!(sound, Some(CutSound::Pass(_)))
        {
            align_sound_frames(&element("sound-frames")?, format);
        }
        // An AAC encoder starts with 1024 samples of its own, which MPEG-TS has
        // no field to tell a player to skip: the encoded sound is stamped that
        // much earlier, or it plays behind the picture.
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
        let cut = Self {
            path,
            sink: element("segment")?,
            bus: bus(pipeline)?,
            decoded,
            kept,
            cancel,
            deadline,
            bytes: Vec::new(),
            guard,
        };
        Ok((cut, film_start))
    }

    /// Ends the cut on an error; `false` when what failed is a sound decoder
    /// that had nothing to give: the first packet of a track may only prime it.
    fn running(&self) -> crate::Result<bool> {
        if let Some((error, source)) = crate::pipeline::file_error(&self.bus, self.path) {
            let in_decoder = self
                .guard
                .pipeline()
                .by_name("decoder")
                .zip(source)
                .is_some_and(|(decoder, source)| {
                    source == decoder || source.has_as_ancestor(&decoder)
                });
            let starved = self
                .decoded
                .as_ref()
                .is_some_and(|decoded| !decoded.load(Ordering::Relaxed));
            return if in_decoder && starved {
                Ok(false)
            } else {
                Err(error)
            };
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(crate::NdError::Unsupported(format!(
                "{}: the segment is no longer wanted",
                self.path.display()
            )));
        }
        if Instant::now() > self.deadline {
            return Err(crate::NdError::Gst(format!(
                "{}: the segment did not end in time",
                self.path.display()
            )));
        }
        Ok(true)
    }

    /// Adds what the muxer has ready within `wait`: `false` for nothing.
    fn collect(&mut self, wait: gst::ClockTime) -> crate::Result<bool> {
        let Some(sample) = self
            .sink
            .emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&wait])
        else {
            return Ok(false);
        };
        if let Some(map) = sample
            .buffer()
            .and_then(|buffer| buffer.map_readable().ok())
        {
            self.bytes.extend_from_slice(&map);
        }
        if self.bytes.len() > MAX_SEGMENT_BYTES {
            return Err(crate::NdError::Unsupported(format!(
                "{}: a segment over {MAX_SEGMENT_BYTES} bytes",
                self.path.display()
            )));
        }
        Ok(true)
    }
}

fn description(sound: Option<&CutSound>, span: Span) -> String {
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
            "audiotestsrc wave=silence samplesperbuffer=1024 timestamp-offset={} \
             num-buffers={} ! {} ! mux. ",
            span.warm_up,
            u128::from(span.end.saturating_sub(span.warm_up)) * u128::from(format.rate)
                / 1_000_000_000
                / AAC_FRAME
                + 2,
            format.to_aac()
        ),
    };
    format!(
        "filesrc name=source ! matroskademux name=demux \
         demux.video_0 ! queue name=picture {QUEUE} ! h264parse config-interval=-1 \
         ! h264timestamper ! capsfilter name=picture-out \
           caps=video/x-h264,stream-format=byte-stream,alignment=au ! mux. \
         {sound_branch}mpegtsmux name=mux ! appsink name=segment sync=false"
    )
}

/// What the sound of a cut that encodes its own is encoded from.
fn encoded_format(sound: Option<&CutSound>) -> Option<SoundFormat> {
    match sound {
        Some(CutSound::Silence(format)) => Some(*format),
        Some(CutSound::Pass(_) | CutSound::Track(RemuxSound::Encoded { .. })) => {
            Some(SoundFormat::ENCODED)
        }
        _ => None,
    }
}

/// Whether silence can take the place of `sound` where it has nothing. MP3
/// has none to put there: that track goes on as it is.
fn silence_fits(sound: Option<&CutSound>) -> bool {
    matches!(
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
    ) && gst::ElementFactory::find("avenc_aac").is_some()
}

/// Has the tracks of `pipeline` give only what follows the cut's seek, on the
/// film's own time from `warm_up` to past `end`. Returns where the film's first
/// timestamp comes out.
fn read_from_seek(
    pipeline: &gst::Pipeline,
    warm_up: u64,
    end: u64,
    decodes: bool,
) -> mpsc::Receiver<gst::ClockTime> {
    let (opening, film_start) = mpsc::sync_channel(1);
    for name in ["picture", "sound"] {
        let Some(queue) = pipeline.by_name(name) else {
            continue;
        };
        if let Some(pad) = queue.static_pad("src") {
            keep_film_time(&pad, warm_up, end.saturating_add(READ_PAST_END));
        }
        if let Some(pad) = queue.static_pad("sink") {
            drop_until_flushed(&pad, &opening, name == "sound" && decodes);
        }
    }
    film_start
}

pub(super) fn element(pipeline: &gst::Pipeline, name: &str) -> crate::Result<gst::Element> {
    pipeline
        .by_name(name)
        .ok_or_else(|| crate::NdError::Gst(format!("segment element {name} is missing")))
}

pub(super) fn bus(pipeline: &gst::Pipeline) -> crate::Result<gst::Bus> {
    pipeline
        .bus()
        .ok_or_else(|| crate::NdError::Gst("the pipeline has no bus".into()))
}

/// Once `film_start` gives the film's first timestamp, has the demuxer read
/// from `from` to `to`, in nanoseconds of the film. `false` as soon as
/// `running` says so.
pub(super) fn seek_from_opening(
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
pub(super) fn settle_gap_filler(gaps: &gst::Element) -> Arc<AtomicBool> {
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
pub(super) fn drop_until_flushed(
    pad: &gst::Pad,
    opening: &mpsc::SyncSender<gst::ClockTime>,
    drop_gaps: bool,
) {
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
pub(super) fn tell_film_start(pad: &gst::Pad, opening: &mpsc::SyncSender<gst::ClockTime>) {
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
pub(super) fn align_sound_frames(converter: &gst::Element, format: SoundFormat) {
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
pub(super) fn keep_film_time(pad: &gst::Pad, from: u64, to: u64) {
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
    if let Some(pad) = picture.static_pad("src") {
        let started = kept.picture.clone();
        drop_outside(&pad, gst::ClockTime::ZERO, move |buffer, shown| {
            if !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
                && shown + gst::ClockTime::from_mseconds(1) >= start
            {
                started.store(true, Ordering::Relaxed);
            }
            started.load(Ordering::Relaxed)
        });
    }
    if let Some(pad) = sound.and_then(|sound| sound.static_pad("src")) {
        let started = kept.sound.clone();
        drop_outside(&pad, sound_delay, move |buffer, shown| {
            // The microsecond settles a middle right on a bound, which
            // rounding puts on either side of it in two cuts.
            let middle = shown
                + buffer.duration().unwrap_or(gst::ClockTime::ZERO) / 2
                + gst::ClockTime::from_useconds(1);
            let plays = middle >= start && middle < end;
            if plays {
                started.store(true, Ordering::Relaxed);
            }
            plays
        });
    }
    kept
}

/// Stamps what crosses `pad` `delay` earlier and drops what `plays`, given
/// each buffer and when it shows, refuses. One stamped before the segment's
/// start is the encoder's own and goes too.
fn drop_outside(
    pad: &gst::Pad,
    delay: gst::ClockTime,
    plays: impl Fn(&gst::BufferRef, gst::ClockTime) -> bool + Send + Sync + 'static,
) {
    let types = gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST;
    pad.add_probe(types, move |pad, info| {
        let Some(segment) = pad
            .sticky_event::<gst::event::Segment>(0)
            .and_then(|event| event.segment().downcast_ref::<gst::ClockTime>().cloned())
        else {
            return gst::PadProbeReturn::Ok;
        };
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
            segment
                .to_stream_time(pts)
                .is_none_or(|shown| plays(buffer, shown))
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
    });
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
