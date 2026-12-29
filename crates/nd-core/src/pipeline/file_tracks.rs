//! The tracks a file is sent with besides its own.
//!
//! A song is sent with a drawn picture and a film with live silence under its
//! sound ([`super::source`]). Both are live, so they are ended here with the
//! file, and a sound branch the file never fills is taken out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gst::prelude::*;
use gstreamer as gst;

use super::source::{
    FILE_AUDIO_QUEUE_NAME, FILE_DECODER_NAME, FILE_MIXER_NAME, FILE_PHOTO_NAME, FILE_PICTURE_NAME,
    FILE_SILENCE_NAME,
};

/// Ends the synthetic tracks of a file once every decoded track has ended.
///
/// A file's silence and drawn picture are live sources that never end by
/// themselves; without this a song or a film with no audio track would never
/// reach end of stream. A decoded file with no
/// audio leaves `file-audio-queue` unlinked, and its branch leaves the mixer
/// ([`drop_unfed_sound`]). A photo is held on screen by `imagefreeze` and
/// never ends.
pub(super) fn finish_file_sources(pipeline: &gst::Pipeline) {
    let Some(decoder) = pipeline.by_name(FILE_DECODER_NAME) else {
        return;
    };
    if let Some(queue) = pipeline.by_name(FILE_AUDIO_QUEUE_NAME) {
        let weak = queue.downgrade();
        decoder.connect_no_more_pads(move |decoder| {
            if let Some(queue) = weak.upgrade()
                && queue.static_pad("sink").is_some_and(|pad| !pad.is_linked())
                && let Some(pipeline) = decoder.parent().and_downcast::<gst::Pipeline>()
            {
                // Before the decoder is ready, so that a seek finds it gone.
                drop_unfed_sound(&pipeline, &queue);
            }
        });
    }
    if pipeline.by_name(FILE_PHOTO_NAME).is_some() {
        return;
    }
    let remaining = Arc::new(AtomicUsize::new(0));
    let weak = pipeline.downgrade();
    decoder.connect_pad_added(move |_, pad| {
        remaining.fetch_add(1, Ordering::SeqCst);
        let remaining = remaining.clone();
        let weak = weak.clone();
        let ended = AtomicBool::new(false);
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if info
                .event()
                .is_some_and(|event| event.type_() == gst::EventType::Eos)
                && !ended.swap(true, Ordering::SeqCst)
                && remaining.fetch_sub(1, Ordering::SeqCst) == 1
                && let Some(pipeline) = weak.upgrade()
            {
                pipeline.call_async(|pipeline| {
                    for name in [FILE_SILENCE_NAME, FILE_PICTURE_NAME] {
                        if let Some(source) = pipeline.by_name(name) {
                            source.send_event(gst::event::Eos::new());
                        }
                    }
                });
            }
            gst::PadProbeReturn::Ok
        });
    });
}

/// Takes the branch from `queue` to the file mixer out of `pipeline` and
/// releases its mixer input. An input nothing feeds would never end, and a
/// seek through the mixer would wait on it for a flush that never comes.
fn drop_unfed_sound(pipeline: &gst::Pipeline, queue: &gst::Element) {
    let mut branch = Vec::new();
    let mut element = queue.clone();
    let mixer_input = loop {
        let Some(peer) = element.static_pad("src").and_then(|pad| pad.peer()) else {
            return;
        };
        let Some(next) = peer.parent_element() else {
            return;
        };
        branch.push(element);
        if next.name() == FILE_MIXER_NAME {
            break (next, peer);
        }
        element = next;
    };
    let (mixer, input) = mixer_input;
    if let Some(last) = branch.last().and_then(|e| e.static_pad("src"))
        && let Err(err) = last.unlink(&input)
    {
        tracing::warn!(%err, "the unfed sound branch stays linked to the mixer");
        return;
    }
    mixer.release_request_pad(&input);
    for element in branch {
        // Or the pipeline's own change of state could set it running again.
        element.set_locked_state(true);
        if let Err(err) = element.set_state(gst::State::Null) {
            tracing::warn!(%err, element = %element.name(), "an unfed sound element did not stop");
        }
        if let Err(err) = pipeline.remove(&element) {
            tracing::warn!(%err, element = %element.name(), "an unfed sound element stays in the pipeline");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::source::quoted;
    use crate::pipeline::{PipelineGuard, init, stop};
    use crate::test_media;

    /// Freed while its queue still runs, a branch takes the process with it.
    #[test]
    fn unfed_sound_stays_stopped() {
        init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "audiotestsrc is-live=true ! audiomixer name={FILE_MIXER_NAME} ! fakesink \
             queue name={FILE_AUDIO_QUEUE_NAME} ! audioconvert ! {FILE_MIXER_NAME}."
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let queue = pipeline.by_name(FILE_AUDIO_QUEUE_NAME).unwrap();
        let stopping = queue.clone();
        let (stops, stopped) = std::sync::mpsc::channel();
        pipeline.bus().unwrap().set_sync_handler(move |_, message| {
            // The queue holds its state lock here: the pipeline's own change
            // reaches it meanwhile.
            if let gst::MessageView::StateChanged(change) = message.view()
                && message.src() == Some(stopping.upcast_ref())
                && change.current() < change.old()
            {
                let _ = stops.send(());
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            gst::BusSyncReply::Drop
        });
        pipeline.set_state(gst::State::Paused).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| drop_unfed_sound(&pipeline, &queue));
            stopped.recv().unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
        });
        let (_, state, _) = queue.state(gst::ClockTime::from_seconds(5));
        // Before the check: a queue freed running ends the test run.
        let _ = queue.set_state(gst::State::Null);
        stop(&pipeline);
        assert_eq!(state, gst::State::Null);
        assert!(queue.parent().is_none());
    }

    /// A mixer with an input nothing feeds refuses a seek.
    #[test]
    fn unfed_sound_leaves_before_preroll() {
        init().unwrap();
        let path = std::env::temp_dir().join(format!("nd-unfed-{}.mkv", std::process::id()));
        test_media::write(&format!(
            "videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48 ! matroskamux \
             ! filesink location={}",
            quoted(&path)
        ));
        let pipeline = gst::parse::launch(&format!(
            "filesrc location={} ! decodebin name={FILE_DECODER_NAME} \
             {FILE_DECODER_NAME}. ! queue ! fakesink \
             audiotestsrc is-live=true ! audiomixer name={FILE_MIXER_NAME} ! fakesink \
             queue name={FILE_AUDIO_QUEUE_NAME} ! audioconvert ! {FILE_MIXER_NAME}.",
            quoted(&path)
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let _guard = PipelineGuard::new(pipeline.clone());
        finish_file_sources(&pipeline);
        let queue = pipeline.by_name(FILE_AUDIO_QUEUE_NAME).unwrap();
        let (ready, known) = std::sync::mpsc::channel();
        pipeline
            .by_name(FILE_DECODER_NAME)
            .unwrap()
            .connect_no_more_pads(move |_| ready.send(queue.parent().is_none()).unwrap());
        pipeline.set_state(gst::State::Paused).unwrap();
        let gone = known.recv_timeout(std::time::Duration::from_secs(20));
        std::fs::remove_file(path).unwrap();
        assert_eq!(gone, Ok(true));
    }
}
