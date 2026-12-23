//! The encoded sound of a film sent as segments, decoded and encoded in one
//! run while the receiver asks for one segment after another: begun again for
//! each segment, uneven track times would jump at every join.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use gst::prelude::*;
use gstreamer as gst;

use super::{
    AAC_FRAME, FILL_GAPS, SoundFormat, Span, align_sound_frames, drop_until_flushed,
    keep_film_time, seek_from_opening, settle_gap_filler,
};

/// How long a pull waits before the pass is checked for a pause or an error.
const PULL_SLICE: gst::ClockTime = gst::ClockTime::from_mseconds(20);

/// How far the film may run ahead of a track's sound before the track counts
/// as silent, in nanoseconds: a file may interleave them that far apart.
const INTERLEAVED: u64 = 3_000_000_000;
/// The event that tells, behind the sound read so far, the time of a picture.
const PICTURE_READ: &str = "picture-read";

/// The sound run of the film a server sends, kept from one
/// [`RemuxPlan::segment`](super::RemuxPlan::segment) to the next. It encodes
/// a few seconds ahead and then waits.
#[derive(Default)]
pub struct SoundPass(Mutex<Option<Running>>);

impl SoundPass {
    /// The run that goes on into segment `index`, or a new one. Taken out: a
    /// second cut at the same time starts its own.
    pub(super) fn take(
        &self,
        path: &Path,
        place: u32,
        index: usize,
        span: Span,
        film_end: u64,
    ) -> crate::Result<Running> {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut running) = kept
            && running.path == path
            && running.place == place
            && (running.index == index || running.index + 1 == index)
        {
            running.index = index;
            return Ok(running);
        }
        Running::start(path, place, index, span.warm_up, film_end)
    }

    pub(super) fn keep(&self, running: Running) {
        let replaced = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(running);
        // Stopping a pipeline waits for its threads: not under the lock.
        drop(replaced);
    }
}

pub(super) struct Running {
    path: PathBuf,
    place: u32,
    /// The segment last given its sound.
    index: usize,
    guard: crate::pipeline::PipelineGuard,
    sink: gst::Element,
    /// The film's first timestamp, and where to read from and to once it is
    /// known.
    opening: Option<(mpsc::Receiver<gst::ClockTime>, u64, u64)>,
    /// The time of the last key frame read, once the sound read before it is
    /// in the sink.
    film_read: Arc<AtomicU64>,
    /// The frames from the segment's start on: a receiver may ask for a
    /// segment again.
    held: VecDeque<gst::Buffer>,
    caps: Option<gst::Caps>,
}

impl Running {
    fn start(
        path: &Path,
        place: u32,
        index: usize,
        warm_up: u64,
        film_end: u64,
    ) -> crate::Result<Self> {
        let gst_error = |err: &dyn std::fmt::Display| crate::NdError::Gst(err.to_string());
        // Raw AAC: `aacparse` aborts the process when it is stopped while it
        // puts ADTS headers on.
        let pipeline = gst::parse::launch(&format!(
            "filesrc name=source ! matroskademux name=demux \
             demux.audio_{place} ! queue name=sound ! {} ! {FILL_GAPS} ! {} \
             ! audio/mpeg,stream-format=raw ! appsink name=frames sync=false max-buffers=400",
            super::DECODE_SOUND,
            SoundFormat::ENCODED.to_aac(),
        ))
        .map_err(|err| gst_error(&err))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| crate::NdError::Gst("a sound description is a pipeline".into()))?;
        let guard = crate::pipeline::PipelineGuard::new(pipeline);
        let pipeline = guard.pipeline();
        let element = |name: &str| super::element(pipeline, name);
        element("source")?.set_property("location", path);
        let (opening, film_start) = mpsc::sync_channel(1);
        let film_read = Arc::new(AtomicU64::new(0));
        let queue = element("sound")?;
        if let Some(pad) = queue.static_pad("sink") {
            drop_until_flushed(&pad, &opening, true);
            follow_pictures(&element("demux")?, &pad);
        }
        if let Some(pad) = queue.static_pad("src") {
            keep_film_time(&pad, film_end);
            note_pictures(&pad, film_read.clone());
        }
        settle_gap_filler(&element("gaps")?);
        align_sound_frames(&element("sound-frames")?, SoundFormat::ENCODED);
        let sink = element("frames")?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|err| gst_error(&err))?;
        Ok(Self {
            path: path.to_path_buf(),
            place,
            index,
            sink,
            opening: Some((film_start, warm_up, film_end)),
            film_read,
            held: VecDeque::new(),
            caps: None,
            guard,
        })
    }

    /// Moves a run just started to its first segment. `false` when the film
    /// cannot be read.
    pub(super) fn open(&mut self, wanted: &dyn Fn() -> crate::Result<bool>) -> crate::Result<bool> {
        let Some((film_start, from, to)) = self.opening.take() else {
            return Ok(true);
        };
        let running = || Ok(self.reads()? && wanted()?);
        if !seek_from_opening(self.guard.pipeline(), &film_start, from, to, &running)? {
            return Ok(false);
        }
        self.film_read.store(0, Ordering::Release);
        Ok(true)
    }

    /// Whether the film's sound is still read without an error.
    fn reads(&self) -> crate::Result<bool> {
        let bus = super::bus(self.guard.pipeline())?;
        let error = crate::pipeline::file_error(&bus, &self.path);
        if let Some((err, _)) = &error {
            tracing::debug!(%err, "the film's sound stopped");
        }
        Ok(error.is_none())
    }

    /// Pushes the frames of `span` into `frames`, an `appsrc`, and ends it,
    /// as long as `wanted`, called between frames, says so.
    /// `false` when the track has nothing up to the end of `span`, or cannot
    /// be read: the segment cut by itself tells which.
    pub(super) fn feed(
        &mut self,
        frames: &gst::Element,
        span: Span,
        wanted: &mut dyn FnMut() -> crate::Result<bool>,
    ) -> crate::Result<bool> {
        // Frames leave the encoder stamped one frame late, and the segment
        // drops those outside its own bounds.
        let start = gst::ClockTime::from_nseconds(span.start);
        let end = gst::ClockTime::from_nseconds(span.end) + SoundFormat::ENCODED.time_of(AAC_FRAME);
        self.held.retain(|frame| frame.pts() >= Some(start));
        // A frame refused is the cut's own failure, which its bus reports.
        let push = |frame: &gst::Buffer| {
            let _ = frames.emit_by_name::<gst::FlowReturn>("push-buffer", &[frame]);
        };
        if self.caps.is_some() {
            frames.set_property("caps", &self.caps);
        }
        self.held.iter().for_each(push);
        while self.held.back().and_then(|frame| frame.pts()) < Some(end) {
            if !self.reads()? || !wanted()? {
                return Ok(false);
            }
            // Read before the pull, which then sees all the sound before it.
            let film_read = self.film_read.load(Ordering::Acquire);
            let Some(sample) = self
                .sink
                .emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&PULL_SLICE])
            else {
                if self.sink.property::<bool>("eos") {
                    break;
                }
                if film_read >= span.end.saturating_add(INTERLEAVED) {
                    return Ok(false);
                }
                continue;
            };
            if self.caps.is_none() {
                self.caps = sample.caps_owned();
                frames.set_property("caps", &self.caps);
            }
            if let Some(frame) = sample.buffer_owned()
                && frame.pts() >= Some(start)
            {
                push(&frame);
                self.held.push_back(frame);
            }
        }
        let _ = frames.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]);
        Ok(true)
    }
}

/// Sends the time of each key frame `demux` reads down the `sound` pad. The
/// demuxer's own gap events do not serve: a track that has not started gets
/// none.
fn follow_pictures(demux: &gst::Element, sound: &gst::Pad) {
    let sound = sound.downgrade();
    demux.connect_pad_added(move |_, pad| {
        if pad.name() != "video_0" {
            return;
        }
        let sound = sound.clone();
        // The pad has no peer: its probes still run.
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(picture) = info.buffer()
                && !picture.flags().contains(gst::BufferFlags::DELTA_UNIT)
                && let Some(time) = picture.pts()
                && let Some(sound) = sound.upgrade()
            {
                let read = gst::Structure::builder(PICTURE_READ)
                    .field("time", time.nseconds())
                    .build();
                sound.send_event(gst::event::CustomDownstream::new(read));
            }
            gst::PadProbeReturn::Ok
        });
    });
}

/// Stores in `film_read` the times [`follow_pictures`] sent.
fn note_pictures(pad: &gst::Pad, film_read: Arc<AtomicU64>) {
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let time = info
            .event()
            .and_then(|event| event.structure())
            .filter(|structure| structure.name() == PICTURE_READ)
            .and_then(|structure| structure.get::<u64>("time").ok());
        let Some(time) = time else {
            return gst::PadProbeReturn::Ok;
        };
        film_read.store(time, Ordering::Release);
        gst::PadProbeReturn::Drop
    });
}
