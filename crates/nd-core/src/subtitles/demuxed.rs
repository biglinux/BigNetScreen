//! A subtitle track read by demuxing the whole file, for files whose index
//! does not lead to its blocks. The pictures and sounds are demuxed and
//! dropped, never decoded, so the cost is reading the file once.

use std::sync::atomic::{AtomicBool, Ordering};

use gst::prelude::*;
use gstreamer as gst;

use super::cues::{Cue, Lines, MAX_CUES, ass_text, plain_text};
use super::{Container, MAX_SUBTITLE_BYTES};

/// The lines of the `place`-th subtitle track of a Matroska or MP4 file.
/// Blocking: it reads the whole file.
pub(super) fn demuxed_cues(
    path: &std::path::Path,
    container: Container,
    place: u32,
    cancel: &AtomicBool,
) -> crate::Result<Vec<Cue>> {
    crate::pipeline::init()?;
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(crate::NdError::Unsupported(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    let (guard, lines) =
        track_reader(path, container, place).map_err(|err| crate::NdError::Gst(err.to_string()))?;
    let mut cues = Lines::default();
    let bus = guard
        .pipeline()
        .bus()
        .ok_or_else(|| crate::NdError::Gst("the pipeline has no bus".into()))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::NdError::Unsupported(format!(
                "{}: the subtitles are not wanted any more",
                path.display()
            )));
        }
        let sample = lines.emit_by_name::<Option<gst::Sample>>(
            "try-pull-sample",
            &[&gst::ClockTime::from_mseconds(500)],
        );
        if let Some((error, _)) = crate::pipeline::file_error(&bus, path) {
            return Err(error);
        }
        let Some(sample) = sample else {
            if lines.property::<bool>("eos") {
                break;
            }
            continue;
        };
        if let Some(cue) = cue_of(&sample, container)
            && cues.push(cue).is_none()
        {
            return Err(crate::NdError::Unsupported(format!(
                "{}: over {MAX_CUES} subtitle lines or {MAX_SUBTITLE_BYTES} bytes",
                path.display()
            )));
        }
    }
    Ok(cues.into_cues())
}

/// A pipeline reading `path`, already playing, and the sink its `place`-th
/// subtitle track ends in.
fn track_reader(
    path: &std::path::Path,
    container: Container,
    place: u32,
) -> Result<(crate::pipeline::PipelineGuard, gst::Element), gst::glib::BoolError> {
    let demuxer = match container {
        Container::Matroska => "matroskademux",
        Container::Mp4 => "qtdemux",
    };
    let guard = crate::pipeline::PipelineGuard::new(gst::Pipeline::new());
    let pipeline = guard.pipeline();
    let source = gst::ElementFactory::make("filesrc")
        .property("location", path)
        .build()?;
    let demuxer = gst::ElementFactory::make(demuxer).build()?;
    let lines = gst::ElementFactory::make("appsink")
        .property("sync", false)
        .build()?;
    pipeline.add_many([&source, &demuxer, &lines])?;
    source.link(&demuxer)?;
    let wanted = format!("subtitle_{place}");
    let weak = pipeline.downgrade();
    let sink = lines.clone();
    demuxer.connect_pad_added(move |_, pad| {
        let target = if pad.name() == wanted.as_str() {
            sink.static_pad("sink")
        } else {
            weak.upgrade()
                .and_then(|pipeline| discarding_pad(&pipeline))
        };
        if let Some(target) = target
            && let Err(err) = pad.link(&target)
        {
            tracing::warn!(%err, pad = %pad.name(), "a demuxed track could not be linked");
        }
    });
    // A track the file lacks leaves the sink unlinked: it is ended once the
    // demuxer has shown every track, as it would be at the file's end.
    let sink = lines.clone();
    demuxer.connect_no_more_pads(move |_| {
        if let Some(pad) = sink.static_pad("sink")
            && !pad.is_linked()
        {
            pad.send_event(gst::event::Eos::new());
        }
    });
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|err| gst::glib::bool_error!("{err}"))?;
    Ok((guard, lines))
}

/// Where a track nobody asked for goes.
fn discarding_pad(pipeline: &gst::Pipeline) -> Option<gst::Pad> {
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .ok()?;
    pipeline.add(&sink).ok()?;
    sink.sync_state_with_parent().ok()?;
    sink.static_pad("sink")
}

/// The line `sample` holds, or `None` when it shows nothing.
fn cue_of(sample: &gst::Sample, container: Container) -> Option<Cue> {
    let buffer = sample.buffer()?;
    let map = buffer.map_readable().ok()?;
    // Matroska's timestamps are the ones its index gives.
    let segment = sample
        .segment()
        .filter(|_| matches!(container, Container::Mp4))
        .and_then(|segment| segment.downcast_ref::<gst::ClockTime>());
    let (start, end) = shown(segment, buffer.pts()?, buffer.duration())?;
    let text = String::from_utf8_lossy(&map);
    let format = sample.caps()?.structure(0);
    let text = match format.map(|s| s.name().as_str()) {
        Some("application/x-ass" | "application/x-ssa") => plain_text(&ass_text(&text)),
        _ if format.and_then(|s| s.get::<&str>("format").ok()) == Some("pango-markup") => {
            plain_text(&crate::xml::unescape(&text))
        }
        _ => plain_text(&text),
    };
    Some(Cue {
        start: start.nseconds(),
        end: end.map(gst::ClockTime::nseconds),
        text,
    })
}

/// When a line at `pts` shows, or `None` when its `segment` leaves it out: an
/// MP4 edit list moves and cuts a track's lines through its segments.
fn shown(
    segment: Option<&gst::FormattedSegment<gst::ClockTime>>,
    pts: gst::ClockTime,
    duration: Option<gst::ClockTime>,
) -> Option<(gst::ClockTime, Option<gst::ClockTime>)> {
    let end = duration.map(|duration| pts.saturating_add(duration));
    let Some(segment) = segment else {
        return Some((pts, end));
    };
    let (start, cut) = segment.clip(pts, end)?;
    Some((
        segment.to_stream_time(start?)?,
        end.and(cut).and_then(|end| segment.to_stream_time(end)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ISO/IEC 14496-12, 8.6.6: an edit with a media time of 1.5 s plays the
    /// track from there.
    #[test]
    fn edited_line_is_moved_and_cut() {
        crate::pipeline::init().unwrap();
        let time = gst::ClockTime::from_mseconds;
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(time(1500));
        segment.set_time(time(0));
        let line = |pts, duration: Option<u64>| {
            shown(Some(&segment), time(pts), duration.map(time))
                .map(|(start, end)| (start.mseconds(), end.map(gst::ClockTime::mseconds)))
        };
        assert_eq!(line(0, Some(1000)), None);
        assert_eq!(line(1000, Some(1500)), Some((0, Some(1000))));
        assert_eq!(line(4000, Some(1000)), Some((2500, Some(3500))));
        assert_eq!(line(4000, None), Some((2500, None)));
    }
}
