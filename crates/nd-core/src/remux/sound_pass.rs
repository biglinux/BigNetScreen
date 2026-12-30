//! The encoded sound of a film sent as segments, decoded and encoded in one
//! run while the receiver asks for one segment after another: begun again for
//! each segment, uneven track times would jump at every join.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use gst::prelude::*;
use gstreamer as gst;

use super::cut::{
    self, DECODE_SOUND, FILL_GAPS, Span, align_sound_frames, drop_until_flushed, keep_film_time,
    seek_from_opening, settle_gap_filler, tell_film_start,
};
use super::{AAC_FRAME, SoundFormat};

/// How long a pull waits before the pass is checked for a pause or an error.
const FRAME_WAIT: gst::ClockTime = gst::ClockTime::from_mseconds(20);

/// How far the film may run ahead of a track's sound before the track counts
/// as silent, in nanoseconds: a file may interleave them that far apart.
const INTERLEAVED: u64 = 3_000_000_000;
/// The event that tells, behind the sound read so far, the time of a picture.
const PICTURE_READ: &str = "picture-read";

/// The sound run of the film a server sends, kept from one
/// [`RemuxPlan::segment`](super::RemuxPlan::segment) to the next. It encodes
/// a few seconds ahead and then waits.
#[derive(Default)]
pub struct SoundPass(Mutex<Option<Last>>);

/// How the last encoded segment got its sound.
enum Last {
    Run(Running),
    /// Its track had nothing there.
    Silent(Place),
    /// It was the film's last, after which its run was let go of.
    Ended(Place),
}

/// A segment of a film's sound.
#[derive(Clone)]
pub(super) struct Place {
    pub path: PathBuf,
    pub track: u32,
    pub index: usize,
}

impl Place {
    /// Whether `next` is the same segment or the one after.
    fn leads_to(&self, next: &Self) -> bool {
        self.same_track(next) && (self.index == next.index || self.index + 1 == next.index)
    }

    fn same_track(&self, other: &Self) -> bool {
        self.path == other.path && self.track == other.track
    }
}

impl SoundPass {
    /// The run that goes on into the segment at `place`, or a new one; `None`
    /// after a silent segment, where a run would read the film for nothing. It
    /// is taken out, so a second cut at the same time starts its own.
    pub(super) fn take(
        &self,
        place: &Place,
        span: Span,
        film_end: u64,
    ) -> crate::Result<Option<Running>> {
        let last = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        match last {
            Some(Last::Run(mut run)) if run.place.leads_to(place) => {
                run.place.index = place.index;
                return Ok(Some(run));
            }
            Some(Last::Silent(silent)) if silent.leads_to(place) => return Ok(None),
            _ => {}
        }
        Running::start(place, span.warm_up, film_end).map(Some)
    }

    /// Keeps `run` for the next segment, unless a cut that ran beside it got
    /// further.
    pub(super) fn keep(&self, run: Running) {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let further = match &*last {
            Some(Last::Run(other)) => Some(&other.place),
            Some(Last::Ended(place)) => Some(place),
            _ => None,
        };
        let outrun = further
            .is_some_and(|other| other.same_track(&run.place) && other.index > run.place.index);
        let left = if outrun {
            Some(Last::Run(run))
        } else {
            last.replace(Last::Run(run))
        };
        // Stopping a pipeline waits for its threads: not under the lock.
        drop(last);
        drop(left);
    }

    pub(super) fn note_silence(&self, place: Place) {
        self.note(Last::Silent(place));
    }

    /// Lets go of the film once its last segment, at `place`, is served.
    pub(super) fn end(&self, place: Place) {
        self.note(Last::Ended(place));
    }

    fn note(&self, segment: Last) {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let left = last.replace(segment);
        drop(last);
        drop(left);
    }
}

pub(super) struct Running {
    /// The segment last given its sound.
    place: Place,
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
    fn start(place: &Place, warm_up: u64, film_end: u64) -> crate::Result<Self> {
        let gst_error = |err: &dyn std::fmt::Display| crate::NdError::Gst(err.to_string());
        // Raw AAC: `aacparse` aborts the process when it is stopped while it
        // puts ADTS headers on.
        let pipeline = gst::parse::launch(&format!(
            "filesrc name=source ! matroskademux name=demux \
             demux.audio_{} ! queue name=sound ! {} ! {FILL_GAPS} ! {} \
             ! audio/mpeg,stream-format=raw ! appsink name=frames sync=false max-buffers=400",
            place.track,
            DECODE_SOUND,
            SoundFormat::ENCODED.to_aac(),
        ))
        .map_err(|err| gst_error(&err))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| crate::NdError::Gst("a sound description is a pipeline".into()))?;
        let guard = crate::pipeline::PipelineGuard::new(pipeline);
        let pipeline = guard.pipeline();
        let element = |name: &str| cut::element(pipeline, name);
        element("source")?.set_property("location", &place.path);
        let (opening, film_start) = mpsc::sync_channel(1);
        let film_read = Arc::new(AtomicU64::new(0));
        let queue = element("sound")?;
        if let Some(pad) = queue.static_pad("sink") {
            drop_until_flushed(&pad, &opening, true);
            follow_pictures(&element("demux")?, &pad, &opening);
        }
        if let Some(pad) = queue.static_pad("src") {
            keep_film_time(&pad, warm_up, film_end);
            note_pictures(&pad, film_read.clone());
        }
        settle_gap_filler(&element("gaps")?);
        align_sound_frames(&element("sound-frames")?, SoundFormat::ENCODED);
        let sink = element("frames")?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|err| gst_error(&err))?;
        Ok(Self {
            place: place.clone(),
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
        let bus = cut::bus(self.guard.pipeline())?;
        let error = crate::pipeline::file_error(&bus, &self.place.path);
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
                .emit_by_name::<Option<gst::Sample>>("try-pull-sample", &[&FRAME_WAIT])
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

/// Sends the time of each key frame `demux` reads down the `sound` pad, and
/// the film's first timestamp to `opening`, which a track that starts late
/// would tell too late. The demuxer's own gap events do not serve: such a
/// track gets none.
fn follow_pictures(
    demux: &gst::Element,
    sound: &gst::Pad,
    opening: &mpsc::SyncSender<gst::ClockTime>,
) {
    let sound = sound.downgrade();
    let opening = opening.clone();
    demux.connect_pad_added(move |_, pad| {
        if pad.name() != "video_0" {
            return;
        }
        let (sound, opening) = (sound.clone(), opening.clone());
        // The pad has no peer: its probes still run.
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(picture) = info.buffer()
                && !picture.flags().contains(gst::BufferFlags::DELTA_UNIT)
                && let Some(time) = picture.pts()
                && let Some(sound) = sound.upgrade()
            {
                tell_film_start(pad, &opening);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_beside_the_last_keeps_nothing() {
        crate::pipeline::init().unwrap();
        let path = std::env::temp_dir().join(format!("nd-sound-pass-{}.mkv", std::process::id()));
        crate::test_support::write(&format!(
            "audiotestsrc num-buffers=10 ! avenc_ac3 ! ac3parse ! matroskamux \
             ! filesink location=\"{}\"",
            path.display()
        ));
        let place = |index| Place {
            path: path.clone(),
            track: 0,
            index,
        };
        let run = |index| Running::start(&place(index), 0, 1_000_000_000).unwrap();
        let holds = |pass: &SoundPass| matches!(&*pass.0.lock().unwrap(), Some(Last::Run(_)));
        let pass = SoundPass::default();
        pass.keep(run(2));
        assert!(holds(&pass));
        pass.end(place(3));
        assert!(!holds(&pass), "the film's end lets go of the run");
        pass.keep(run(2));
        assert!(!holds(&pass), "a slower cut brings it back");
        std::fs::remove_file(&path).unwrap();
    }
}
