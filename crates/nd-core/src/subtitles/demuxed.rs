//! A subtitle track read by demuxing the whole file, for files whose index
//! does not lead to its blocks. The pictures and sounds are demuxed and
//! dropped, never decoded, so the cost is reading the file once.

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
) -> crate::Result<Vec<Cue>> {
    crate::pipeline::init()?;
    let gst_error = |err: &dyn std::fmt::Display| crate::NdError::Gst(err.to_string());
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(crate::NdError::Unsupported(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    let demuxer = match container {
        Container::Matroska => "matroskademux",
        Container::Mp4 => "qtdemux",
    };
    let pipeline = gst::Pipeline::new();
    let source = gst::ElementFactory::make("filesrc")
        .property("location", path)
        .build()
        .map_err(|err| gst_error(&err))?;
    let demuxer = gst::ElementFactory::make(demuxer)
        .build()
        .map_err(|err| gst_error(&err))?;
    let lines = gst::ElementFactory::make("appsink")
        .property("sync", false)
        .build()
        .map_err(|err| gst_error(&err))?;
    pipeline
        .add_many([&source, &demuxer, &lines])
        .and_then(|()| source.link(&demuxer))
        .map_err(|err| gst_error(&err))?;
    let wanted = format!("subtitle_{place}");
    let weak = pipeline.downgrade();
    let sink = lines.clone();
    demuxer.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let target = if pad.name() == wanted.as_str() {
            sink.static_pad("sink")
        } else {
            let Ok(drop) = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
            else {
                return;
            };
            if pipeline.add(&drop).is_err() || drop.sync_state_with_parent().is_err() {
                return;
            }
            drop.static_pad("sink")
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
    let guard = crate::pipeline::PipelineGuard::new(pipeline);
    guard
        .pipeline()
        .set_state(gst::State::Playing)
        .map_err(|err| gst_error(&err))?;
    let mut cues = Lines::default();
    let bus = guard
        .pipeline()
        .bus()
        .ok_or_else(|| crate::NdError::Gst("the pipeline has no bus".into()))?;
    loop {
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
        let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else {
            continue;
        };
        let (Some(pts), Ok(map)) = (buffer.pts(), buffer.map_readable()) else {
            continue;
        };
        // Matroska's timestamps are the ones its index gives.
        let segment = sample
            .segment()
            .filter(|_| matches!(container, Container::Mp4))
            .and_then(|segment| segment.downcast_ref::<gst::ClockTime>());
        let Some((start, end)) = shown(segment, pts, buffer.duration()) else {
            continue;
        };
        let text = String::from_utf8_lossy(&map);
        let caps = caps.structure(0);
        let text = match caps.map(|s| s.name().as_str()) {
            Some("application/x-ass" | "application/x-ssa") => plain_text(&ass_text(&text)),
            _ if caps.and_then(|s| s.get::<&str>("format").ok()) == Some("pango-markup") => {
                plain_text(&unescape_markup(&text))
            }
            _ => plain_text(&text),
        };
        let taken = cues.push(Cue {
            start: start.nseconds(),
            end: end.map(gst::ClockTime::nseconds),
            text,
        });
        if taken.is_none() {
            return Err(crate::NdError::Unsupported(format!(
                "{}: over {MAX_CUES} subtitle lines or {MAX_SUBTITLE_BYTES} bytes",
                path.display()
            )));
        }
    }
    Ok(cues.into_cues())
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

/// Pango markup's text with its entities read back; the tags stay for
/// [`plain_text`] to keep or drop.
fn unescape_markup(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ISO/IEC 14496-12, 8.6.6: an edit with a media time of 1.5 s plays the
    /// track from there.
    #[test]
    fn edited_line_is_moved_and_cut() {
        gst::init().unwrap();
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
