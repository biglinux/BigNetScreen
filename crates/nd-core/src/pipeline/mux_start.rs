//! The start of a multiplexed stream, held until the muxer knows every track.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gst::prelude::*;
use gstreamer as gst;

/// The transport-stream muxer of the DLNA, Cast HTTP and Miracast pipelines.
pub const MUX_NAME: &str = "mux";
/// How long the picture of a share waits for its sound to begin.
pub(super) const SOUND_LIMIT_SECONDS: u32 = 10;

/// Holds the tracks at the transport-stream muxer ([`MUX_NAME`]) until every track
/// has caps there, so its first program table lists them all.
///
/// Every multiplexed path needs it (DLNA, the Cast fallback, Miracast): a
/// file's tracks are decoded at their own pace, and a 60 Hz screen's picture
/// reaches the muxer before its sound. A picture whose sound does not come
/// within `sound_limit` seconds of playing ends the pipeline with an error.
pub(super) fn start_mux_with_every_track(pipeline: &gst::Pipeline, sound_limit: u32) {
    let Some(mux) = pipeline.by_name(MUX_NAME) else {
        return;
    };
    let held = Arc::new(Mutex::new(Vec::new()));
    let waiting = Arc::new(AtomicBool::new(false));
    for pad in mux.sink_pads() {
        let release = held.clone();
        let waiting = waiting.clone();
        let mux = mux.downgrade();
        let id = pad.add_probe(
            gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |pad, _| {
                let Some(mux) = mux.upgrade() else {
                    return gst::PadProbeReturn::Ok;
                };
                if !has_every_track(&mux) {
                    if is_picture(pad) && !waiting.swap(true, Ordering::Relaxed) {
                        report_missing_sound(&mux, sound_limit);
                    }
                    return gst::PadProbeReturn::Ok;
                }
                let held: Vec<(gst::glib::WeakRef<gst::Pad>, gst::PadProbeId)> =
                    std::mem::take(&mut *release.lock().unwrap_or_else(PoisonError::into_inner));
                for (other, id) in held {
                    if let Some(other) = other.upgrade()
                        && &other != pad
                    {
                        other.remove_probe(id);
                    }
                }
                gst::PadProbeReturn::Remove
            },
        );
        if let Some(id) = id {
            held.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((pad.downgrade(), id));
        }
    }
}

fn has_every_track(mux: &gst::Element) -> bool {
    mux.sink_pads().iter().all(|pad| pad.has_current_caps())
}

fn is_picture(pad: &gst::Pad) -> bool {
    pad.current_caps()
        .and_then(|caps| Some(caps.structure(0)?.name().starts_with("video/")))
        .unwrap_or(false)
}

/// Posts an error on `mux` once it has played `seconds` without its sound
/// track. Paused time does not count: a live sound source gives nothing then.
fn report_missing_sound(mux: &gst::Element, seconds: u32) {
    let clock = gst::SystemClock::obtain();
    let next = clock.new_single_shot_id(clock.time() + gst::ClockTime::SECOND);
    let mux = mux.downgrade();
    let scheduled = next.wait_async(move |_, _, _| {
        let Some(mux) = mux.upgrade().filter(|mux| !has_every_track(mux)) else {
            return;
        };
        let left = seconds - u32::from(mux.current_state() == gst::State::Playing);
        if left > 0 {
            report_missing_sound(&mux, left);
        } else {
            gst::element_error!(
                mux,
                gst::StreamError::Failed,
                ("the sound source of this share gives no sound")
            );
        }
    });
    if let Err(err) = scheduled {
        tracing::warn!(%err, "a missing sound source would go unnoticed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{PipelineGuard, init};

    #[test]
    fn silent_sound_source_is_reported() {
        init().unwrap();
        let guard = PipelineGuard::new(
            gst::parse::launch(
                "mpegtsmux name=mux ! fakesink \
                 videotestsrc is-live=true ! video/x-raw,width=320,height=240 \
                 ! x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! mux. \
                 audiotestsrc is-live=true ! valve drop=true ! avenc_aac ! aacparse ! mux.",
            )
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap(),
        );
        let pipeline = guard.pipeline();
        start_mux_with_every_track(pipeline, 1);
        let bus = pipeline.bus().unwrap();
        let next_error = |seconds| {
            bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(seconds),
                &[gst::MessageType::Error],
            )
        };
        pipeline.set_state(gst::State::Paused).unwrap();
        assert!(next_error(2).is_none(), "nothing plays while paused");
        pipeline.set_state(gst::State::Playing).unwrap();
        let error = next_error(5).expect("the picture would wait for ever");
        assert_eq!(
            error.src(),
            pipeline.by_name(MUX_NAME).as_ref().map(|m| m.upcast_ref())
        );
    }
}
