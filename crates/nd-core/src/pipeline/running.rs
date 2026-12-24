//! Starting and stopping a pipeline that several threads hold.

use gst::prelude::*;
use gstreamer as gst;

use crate::{NdError, Result};

/// How long [`stop`] waits for the elements to let go.
const STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Takes `pipeline` to `Playing` on a blocking thread: `pipewiresrc` can hold
/// the state change while it connects to its stream.
///
/// # Errors
///
/// [`NdError::Gst`] when an element refuses to start, or [`stop`] came first.
pub async fn play(pipeline: &gst::Pipeline) -> Result<()> {
    let starting = pipeline.clone();
    tokio::task::spawn_blocking(move || change_state(&starting, gst::State::Playing))
        .await
        .map_err(|err| NdError::Gst(err.to_string()))?
}

/// Takes `pipeline` to `state`, unless [`stop`] took it first: set going again
/// after that, it would be freed while it runs.
pub(crate) fn change_state(pipeline: &gst::Pipeline, state: gst::State) -> Result<()> {
    let changed = pipeline.set_state(state);
    if pipeline.is_locked_state() {
        release(pipeline);
        return Err(NdError::Gst("the stream was stopped".into()));
    }
    changed
        .map(|_| ())
        .map_err(|err| NdError::Gst(err.to_string()))
}

/// Takes `pipeline` to `Null`. `pipewiresrc` holds that for half a minute
/// when its node was gone at the start: past `STOP_LIMIT` the rest happens
/// on a thread of its own. The locked state, which has no other meaning
/// without a parent, tells [`change_state`] that it comes too late.
pub fn stop(pipeline: &gst::Pipeline) {
    pipeline.set_locked_state(true);
    let owned = pipeline.clone();
    let (stopped, done) = std::sync::mpsc::channel();
    let stopping = std::thread::Builder::new()
        .name("pipeline-stop".into())
        .spawn(move || {
            release(&owned);
            let _ = stopped.send(());
        });
    if stopping.is_err() {
        release(pipeline);
    } else if done.recv_timeout(STOP_LIMIT).is_err() {
        tracing::info!("the pipeline is still stopping");
    }
}

/// Takes `pipeline` to `Null`. An element that fails on its own thread
/// meanwhile, as when a web address answers with an error, aborts the change
/// halfway: the second request finds that failure over.
fn release(pipeline: &gst::Pipeline) {
    for _ in 0..2 {
        let _ = pipeline.set_state(gst::State::Null);
        if pipeline.current_state() == gst::State::Null {
            return;
        }
    }
    tracing::warn!("the pipeline did not reach NULL");
}

/// Takes the pipeline to `Null` when it goes out of scope.
///
/// A pipeline dropped while `Playing` logs a GStreamer critical warning and
/// leaves its elements running. Tied to a scope, the teardown also runs on an early `?`
/// return and when a cancelled future is dropped mid-await.
#[derive(Debug)]
pub struct PipelineGuard {
    pipeline: gst::Pipeline,
    armed: bool,
}

impl PipelineGuard {
    pub fn new(pipeline: gst::Pipeline) -> Self {
        Self {
            pipeline,
            armed: true,
        }
    }

    /// Transfer teardown to an owner that already retains the pipeline.
    pub fn disarm(mut self) {
        self.armed = false;
    }

    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }
}

impl Drop for PipelineGuard {
    fn drop(&mut self) {
        if self.armed {
            stop(&self.pipeline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{build_pipeline, init};

    #[test]
    fn stuck_pipeline_stops_in_bounded_time() {
        init().unwrap();
        let (pipeline, _events) = build_pipeline("fakesrc ! fakesink", 0).unwrap();
        let guard = PipelineGuard::new(pipeline.clone());
        let bus = pipeline.bus().unwrap();
        bus.unset_sync_handler();
        bus.set_sync_handler(|_, _| {
            std::thread::sleep(STOP_LIMIT * 2);
            gst::BusSyncReply::Drop
        });
        let start = std::time::Instant::now();
        drop(guard);
        assert!(start.elapsed() < STOP_LIMIT * 3 / 2);
    }

    /// The live source takes the pipeline to `Paused` while the inner bin,
    /// like a film from the web, waits for data; the bin fails before and
    /// during the stop.
    #[test]
    fn stop_survives_a_failing_element() {
        init().unwrap();
        let description = "fakesrc is-live=true ! fakesink bin.( name=waiting fakesink )";
        let (pipeline, _events) = build_pipeline(description, 0).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        assert_eq!(pipeline.current_state(), gst::State::Paused);
        let bus = pipeline.bus().unwrap();
        bus.unset_sync_handler();
        let waiting = pipeline.by_name("waiting").unwrap();
        waiting.abort_state();
        pipeline.abort_state();
        let waiting = waiting.downgrade();
        let failed = std::sync::Once::new();
        bus.set_sync_handler(move |_, message| {
            let waiting = waiting.upgrade().unwrap();
            if message
                .src()
                .is_some_and(|from| from.has_as_parent(&waiting))
            {
                failed.call_once(|| waiting.abort_state());
            }
            gst::BusSyncReply::Drop
        });
        stop(&pipeline);
        assert_eq!(pipeline.current_state(), gst::State::Null);
    }

    /// A cancelled session leaves the thread `play` started behind.
    #[tokio::test]
    async fn late_start_leaves_it_stopped() {
        init().unwrap();
        let pipeline = gst::parse::launch("videotestsrc is-live=true ! fakesink")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        stop(&pipeline);
        let started = play(&pipeline).await;
        let (_, state, _) = pipeline.state(gst::ClockTime::ZERO);
        // Before the check: a pipeline freed running ends the test run.
        let _ = pipeline.set_state(gst::State::Null);
        assert_eq!(state, gst::State::Null);
        assert!(started.is_err());
    }
}
