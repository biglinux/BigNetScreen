//! The thread behind each mirroring track: it pulls frames through its
//! [`StreamSender`], serves the receiver's repair requests, forces key frames
//! and, for video, follows the link with the encoder's bitrate and, in the
//! low-latency profile, with the playout delay.
//!
//! One thread per track: draining both `appsink`s on one thread ties Opus,
//! with a frame every 10 ms, to the video cadence and chops the sound.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use tokio::sync::{oneshot, watch};

use nd_core::pipeline::{self, H264Encoder};
use nd_core::{NdError, Result};

use super::feedback::NackBatch;
use super::sender::{
    KEY_FRAME_REQUEST_INTERVAL, PLAYOUT_CHANGE_FRAMES, PLAYOUT_CHANGE_TIMEOUT,
    RECEIVER_SILENCE_TIMEOUT, StreamSender,
};
use crate::playout::PlayoutControl;
use crate::rate;

/// How long a track may go without its first encoded frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// How often each thread logs what it sent.
const STATS_INTERVAL: Duration = Duration::from_secs(5);
/// How often a track at its end looks for a seek back, and serves repairs of
/// its last frames, while another track plays on.
const ENDED_INTERVAL: Duration = Duration::from_millis(100);
/// How much longer than its playout delay a receiver is given to acknowledge
/// the last frames of a track.
const LAST_ACK_TIMEOUT: Duration = Duration::from_secs(1);
/// NACK entries taken from the inbox per turn.
const MAX_NACKS_PER_TURN: usize = 256;

/// What the threads of one session share with each other and with the
/// session task.
#[derive(Clone)]
pub(super) struct SessionSignals {
    /// Set when the session ends; every thread and the pacer stop.
    pub(super) stop: Arc<AtomicBool>,
    /// Feedback packets accepted from the receiver: its sign of life.
    pub(super) receiver_alive: Arc<AtomicU64>,
    /// The receiver asked for a key frame.
    pub(super) key_frame_wanted: Arc<AtomicBool>,
    /// Whether the receiver has acknowledged a picture.
    pub(super) picture_shown: watch::Sender<bool>,
    /// The session's outcome; the first thread to finish or fail sets it.
    outcome: Arc<Mutex<Option<oneshot::Sender<Result<()>>>>>,
    /// Tracks not played out; the last to be reports success.
    running: Arc<AtomicUsize>,
}

impl SessionSignals {
    pub(super) fn new(
        stop: Arc<AtomicBool>,
        tracks: usize,
    ) -> (Self, oneshot::Receiver<Result<()>>) {
        let (outcome, finished) = oneshot::channel();
        let signals = Self {
            stop,
            receiver_alive: Arc::default(),
            key_frame_wanted: Arc::default(),
            picture_shown: watch::Sender::new(false),
            outcome: Arc::new(Mutex::new(Some(outcome))),
            running: Arc::new(AtomicUsize::new(tracks)),
        };
        (signals, finished)
    }

    fn fail(&self, err: NdError) {
        self.finish(Err(err));
    }

    fn track_played_out(&self) {
        if self.running.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.finish(Ok(()));
        }
    }

    fn track_resumed(&self) {
        self.running.fetch_add(1, Ordering::AcqRel);
    }

    fn finish(&self, result: Result<()>) {
        let outcome = self
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(outcome) = outcome {
            let _ = outcome.send(result);
        }
    }
}

/// What only the video thread does: forcing key frames, retuning the encoder,
/// and reporting where frames are lost before the network.
pub(super) struct VideoControl {
    /// The video `appsink`; the force-key-unit event travels upstream from it.
    element: Option<gst::Element>,
    pipeline: gst::Pipeline,
    encoder: H264Encoder,
    ceiling_kbps: u32,
    rate: rate::RateControl,
    baseline: rate::Baseline,
    last_rate: Instant,
    last_key_frame: Option<Instant>,
    /// Buffers counted at the capture source and after the encoder.
    captured: Option<Arc<AtomicU64>>,
    encoded: Option<Arc<AtomicU64>>,
    counted: (u64, u64),
    /// Moves the playout delay, in the low-latency profile.
    playout: Option<PlayoutControl>,
    /// The session's playout delay, shared with every track's sender.
    playout_delay_ms: Arc<AtomicU32>,
    /// When the delay the receiver reports first differed from the
    /// session's, and the video frame id then.
    playout_change_sent: Option<(Instant, u32)>,
}

impl VideoControl {
    /// `ceiling_kbps` is the bitrate agreed with the receiver; adaptation
    /// only ever goes below it.
    pub(super) fn new(
        pipeline: &gst::Pipeline,
        encoder: H264Encoder,
        ceiling_kbps: u32,
        playout: Option<PlayoutControl>,
        playout_delay_ms: Arc<AtomicU32>,
    ) -> Self {
        Self {
            element: pipeline.by_name(pipeline::MIRROR_VIDEO_SINK),
            pipeline: pipeline.clone(),
            encoder,
            ceiling_kbps,
            rate: rate::RateControl::new(ceiling_kbps),
            baseline: rate::Baseline::default(),
            last_rate: Instant::now(),
            last_key_frame: None,
            captured: pipeline::count_buffers(pipeline, pipeline::CAPTURE_SOURCE_NAME),
            encoded: pipeline::count_buffers(pipeline, pipeline::ENCODER_NAME),
            counted: (0, 0),
            playout,
            playout_delay_ms,
            playout_change_sent: None,
        }
    }

    /// Forces an IDR when this track needs one to resync, at once, or when
    /// the receiver asked, no more often than [`KEY_FRAME_REQUEST_INTERVAL`].
    fn request_key_frame(&mut self, resync: bool, signals: &SessionSignals) {
        let asked = || {
            self.last_key_frame
                .is_none_or(|at| at.elapsed() >= KEY_FRAME_REQUEST_INTERVAL)
                && signals.key_frame_wanted.swap(false, Ordering::Relaxed)
        };
        if !resync && !asked() {
            return;
        }
        // One key frame answers both.
        signals.key_frame_wanted.store(false, Ordering::Relaxed);
        self.last_key_frame = Some(Instant::now());
        if let Some(element) = &self.element {
            tracing::info!(resync, "forcing a key frame");
            let _ = element.send_event(pipeline::force_key_unit());
        }
    }

    fn adapt_bitrate(&mut self, sender: &StreamSender, packets_resent: u64) {
        if self.last_rate.elapsed() < rate::UPDATE_INTERVAL {
            return;
        }
        self.last_rate = Instant::now();
        let seen =
            self.baseline
                .advance(sender.stats.packets, packets_resent, sender.frames_dropped);
        if let Some(kbps) = self.rate.observe(seen) {
            let applied = pipeline::set_encoder_bitrate(&self.pipeline, self.encoder, kbps);
            tracing::info!(
                kbps,
                ceiling_kbps = self.ceiling_kbps,
                applied,
                resent = seen.packets_resent,
                of = seen.packets_sent,
                dropped = seen.frames_dropped,
                "bitrate adjusted to what the link is carrying"
            );
        }
        self.adapt_playout_delay(sender, seen.congested());
    }

    /// One window of the low-latency playout delay: waits while the receiver
    /// has not applied the last change, then lets [`PlayoutControl`] decide.
    fn adapt_playout_delay(&mut self, sender: &StreamSender, congested: bool) {
        let worst_ack = sender
            .checkpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_worst_ack();
        let Some(playout) = &mut self.playout else {
            return;
        };
        let (applied, round_trip) = {
            let link = sender.link.lock().unwrap_or_else(PoisonError::into_inner);
            (link.receiver_delay_ms(), link.round_trip())
        };
        let Some(applied) = applied.map(u32::from) else {
            return;
        };
        let wanted = self.playout_delay_ms.load(Ordering::Relaxed);
        if applied != wanted {
            let (since, first_frame) = *self
                .playout_change_sent
                .get_or_insert((Instant::now(), sender.frame_id));
            if since.elapsed() > PLAYOUT_CHANGE_TIMEOUT
                && sender.frame_id.saturating_sub(first_frame) >= PLAYOUT_CHANGE_FRAMES
            {
                tracing::warn!(
                    wanted_ms = wanted,
                    applied_ms = applied,
                    "the receiver does not apply playout delay changes; keeping its delay"
                );
                self.playout_delay_ms.store(applied, Ordering::Relaxed);
                self.playout = None;
                self.playout_change_sent = None;
            }
            return;
        }
        self.playout_change_sent = None;
        if let Some(target_ms) = playout.observe(worst_ack, congested, Instant::now()) {
            self.playout_delay_ms.store(target_ms, Ordering::Relaxed);
            self.playout_change_sent = Some((Instant::now(), sender.frame_id));
            tracing::info!(
                target_ms,
                from_ms = applied,
                worst_ack_ms = worst_ack.map(|wait| wait.as_millis()),
                round_trip_ms = round_trip.map(|rtt| rtt.as_millis()),
                congested,
                "playout delay moved with the link"
            );
        }
    }

    /// Where the frames come from and where they stop: the far end cannot
    /// tell a compositor producing few frames from an encoder that cannot
    /// keep up.
    fn log_throughput(&mut self, frames_sent: u64, seconds: u64) {
        let read = |counter: &Option<Arc<AtomicU64>>| {
            counter
                .as_ref()
                .map_or(0, |count| count.load(Ordering::Relaxed))
        };
        let (captured, encoded) = (read(&self.captured), read(&self.encoded));
        tracing::info!(
            captured_fps = (captured - self.counted.0) / seconds,
            encoded_fps = (encoded - self.counted.1) / seconds,
            sent_fps = frames_sent / seconds,
            "pipeline throughput"
        );
        self.counted = (captured, encoded);
    }
}

/// One track's thread state.
pub(super) struct Worker {
    sender: StreamSender,
    nacks: Receiver<NackBatch>,
    signals: SessionSignals,
    video: Option<VideoControl>,
    /// When the stream reached its end, which a seek back undoes.
    ended: Option<Instant>,
    played_out: bool,
    nacks_seen: u64,
    packets_resent: u64,
    /// Requested packets not resent: sent too recently for the request.
    nacks_stale: u64,
    /// When it began to wait for frames: at the start, or after a seek back.
    started: Instant,
    last_stats: Instant,
    /// The receiver's sign of life as last read, and when it last moved.
    last_alive: (u64, Instant),
}

impl Worker {
    pub(super) fn new(
        sender: StreamSender,
        nacks: Receiver<NackBatch>,
        signals: SessionSignals,
        video: Option<VideoControl>,
    ) -> Self {
        let alive = signals.receiver_alive.load(Ordering::Relaxed);
        Self {
            sender,
            nacks,
            signals,
            video,
            ended: None,
            played_out: false,
            nacks_seen: 0,
            packets_resent: 0,
            nacks_stale: 0,
            started: Instant::now(),
            last_stats: Instant::now(),
            last_alive: (alive, Instant::now()),
        }
    }

    /// Streams until the session stops or something fails; a failure becomes
    /// the session's outcome, and so does the last track once played out. One
    /// that is before another waits for a seek back.
    pub(super) fn run(mut self) {
        while !self.signals.stop.load(Ordering::Acquire) {
            // Also while waiting for samples or ACKs, and before the first RTP
            // packet, as Open Screen's sender does.
            self.sender.send_report_if_due();
            self.sender.probe_stalled_receiver();
            if self.ended.is_none()
                && self.sender.frame_id == 0
                && self.started.elapsed() > FIRST_FRAME_TIMEOUT
            {
                self.signals.fail(NdError::Gst(format!(
                    "no encoded frames arrived within {} seconds",
                    FIRST_FRAME_TIMEOUT.as_secs()
                )));
                return;
            }
            self.serve_repairs();
            if self.receiver_went_quiet() {
                self.signals
                    .fail(NdError::Protocol("the receiver stopped responding".into()));
                return;
            }
            let resync = self.sender.take_key_frame_request();
            if let Some(video) = &mut self.video {
                video.request_key_frame(resync, &self.signals);
            }
            match self.sender.pump() {
                Ok(playing) => self.set_ended(!playing),
                Err(err) => {
                    self.signals.fail(err);
                    return;
                }
            }
            if self.ended.is_some() {
                std::thread::sleep(ENDED_INTERVAL);
                continue;
            }
            if let Some(video) = &mut self.video {
                video.adapt_bitrate(&self.sender, self.packets_resent);
            }
            self.log_stats_if_due();
        }
    }

    fn set_ended(&mut self, ended: bool) {
        if !ended {
            if self.ended.take().is_some() {
                self.started = Instant::now();
            }
            if std::mem::take(&mut self.played_out) {
                self.signals.track_resumed();
            }
            return;
        }
        let since = self.ended.get_or_insert_with(Instant::now).elapsed();
        if !self.played_out && self.receiver_played_out(since) {
            self.played_out = true;
            self.signals.track_played_out();
        }
    }

    /// Whether the receiver has shown the last frame, `since` the end of the
    /// stream: it holds each one for the playout delay.
    fn receiver_played_out(&self, since: Duration) -> bool {
        let delay = self.sender.playout_delay();
        since >= delay && (self.sender.unacked_frames() == 0 || since >= delay + LAST_ACK_TIMEOUT)
    }

    /// Takes the NACKs that arrived and resends one burst of repairs, queued
    /// ones included.
    fn serve_repairs(&mut self) {
        let mut pending = Vec::new();
        let mut requests = 0;
        while let Ok(batch) = self.nacks.try_recv() {
            requests += batch.nacks.len();
            pending.push(batch);
            if requests > MAX_NACKS_PER_TURN {
                break;
            }
        }
        self.nacks_seen += requests as u64;
        let outcome = self.sender.retransmit(&pending);
        self.packets_resent += outcome.sent as u64;
        self.nacks_stale += outcome.stale as u64;
    }

    /// The receiver talks constantly; [`RECEIVER_SILENCE_TIMEOUT`] without a
    /// word means the session ended on its side.
    fn receiver_went_quiet(&mut self) -> bool {
        let seen = self.signals.receiver_alive.load(Ordering::Relaxed);
        if seen != self.last_alive.0 {
            self.last_alive = (seen, Instant::now());
            return false;
        }
        self.last_alive.1.elapsed() > RECEIVER_SILENCE_TIMEOUT
    }

    /// One line per track every [`STATS_INTERVAL`]. Read it as:
    ///
    /// - `fps` below the configured rate: the capture or the encoder is not
    ///   producing frames;
    /// - `pts_jumps`: the gaps are in the source timestamps, so the frames
    ///   were never made;
    /// - `worst_send_ms` high with `pts_jumps` at zero: the pacer holding
    ///   sends back, unless it keeps climbing;
    /// - `dropped`/`window_full` climbing: the receiver is behind and flow
    ///   control skips frames;
    /// - `in_flight_full` climbing: video waited longer for acknowledgements
    ///   than the playout delay leaves room for, and frames were dropped
    ///   rather than shown late;
    /// - `resent` climbing: the link is losing packets; `stale` counts
    ///   requests for packets still on their way, not resent.
    fn log_stats_if_due(&mut self) {
        let window = self.last_stats.elapsed();
        if window < STATS_INTERVAL {
            return;
        }
        let seconds = window.as_secs().max(1);
        let (frames, pts_jumps, worst_jump, worst_send) = self.sender.flow.take();
        tracing::debug!(
            stream = self.sender.label(),
            fps = frames / seconds,
            pts_jumps,
            worst_jump_ms = worst_jump,
            worst_send_ms = worst_send,
            dropped = self.sender.frames_dropped,
            window_full = self.sender.dropped_window,
            in_flight_full = self.sender.dropped_in_flight,
            unacked = self.sender.unacked_frames(),
            nacks = self.nacks_seen,
            resent = self.packets_resent,
            stale = self.nacks_stale,
            "backlog control"
        );
        if let Some(video) = &mut self.video {
            video.log_throughput(frames, seconds);
        }
        self.last_stats = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::super::sender::tests::{push, track_sender};
    use super::*;

    /// A film may bring one track to its end with nothing in it.
    #[test]
    fn ended_track_waits_for_the_other() {
        let (sender, frames, _peer, pipeline) = track_sender(true);
        frames.end_of_stream().unwrap();
        let (signals, mut finished) = SessionSignals::new(Arc::default(), 2);
        let (_nacks, inbox) = std::sync::mpsc::sync_channel(1);
        let mut worker = Worker::new(sender, inbox, signals.clone(), None);
        // The first frame's limit passes once the end is known.
        let known = Duration::from_millis(500);
        worker.started = (Instant::now() + known)
            .checked_sub(FIRST_FRAME_TIMEOUT)
            .unwrap();
        let thread = std::thread::spawn(move || worker.run());
        std::thread::sleep(known * 2);
        assert!(finished.try_recv().is_err(), "the other track plays on");
        signals.track_played_out();
        assert!(matches!(finished.try_recv(), Ok(Ok(()))));
        signals.stop.store(true, Ordering::Release);
        thread.join().unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// The receiver holds the last picture for its delay, and may lack a part.
    #[test]
    fn last_picture_is_played_out() {
        let (sender, _frames, _peer, pipeline) = track_sender(true);
        let delay = sender.playout_delay();
        let checkpoint = sender.checkpoint.clone();
        checkpoint.lock().unwrap().sent(0);
        let (signals, _finished) = SessionSignals::new(Arc::default(), 1);
        let (_nacks, inbox) = std::sync::mpsc::sync_channel(1);
        let worker = Worker::new(sender, inbox, signals, None);
        assert!(!worker.receiver_played_out(delay), "it lacks the picture");
        assert!(worker.receiver_played_out(delay + LAST_ACK_TIMEOUT));
        checkpoint.lock().unwrap().acknowledge(0, None);
        assert!(!worker.receiver_played_out(delay / 2), "it holds it");
        assert!(worker.receiver_played_out(delay));
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// The next film would cut the picture the receiver still holds.
    #[test]
    fn stream_ends_once_shown() {
        let (sender, frames, _peer, pipeline) = track_sender(true);
        let delay = sender.playout_delay();
        push(&frames, 0, true);
        frames.end_of_stream().unwrap();
        let (signals, mut finished) = SessionSignals::new(Arc::default(), 1);
        let (_nacks, inbox) = std::sync::mpsc::sync_channel(1);
        let begun = Instant::now();
        let worker = Worker::new(sender, inbox, signals.clone(), None);
        let thread = std::thread::spawn(move || worker.run());
        let mut outcome = finished.try_recv();
        while outcome.is_err() && begun.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
            outcome = finished.try_recv();
        }
        let ended = begun.elapsed();
        signals.stop.store(true, Ordering::Release);
        thread.join().unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(matches!(outcome, Ok(Ok(()))));
        // Nobody acknowledged the picture.
        let shown = delay + LAST_ACK_TIMEOUT;
        assert!(
            ended >= shown && ended < Duration::from_secs(5),
            "{ended:?}"
        );
    }

    fn long_ago(limit: Duration) -> Instant {
        Instant::now()
            .checked_sub(limit + Duration::from_millis(1))
            .unwrap()
    }

    #[test]
    fn key_frames_keep_their_distance() {
        let (_sender, _frames, _peer, pipeline) = track_sender(true);
        let forced = Arc::new(AtomicUsize::new(0));
        let seen = forced.clone();
        let sink = pipeline.by_name(pipeline::MIRROR_VIDEO_SINK).unwrap();
        sink.static_pad("sink").unwrap().add_probe(
            gst::PadProbeType::EVENT_UPSTREAM,
            move |_, _| {
                seen.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            },
        );
        let mut video =
            VideoControl::new(&pipeline, H264Encoder::X264, 4_000, None, Arc::default());
        let (signals, _finished) = SessionSignals::new(Arc::default(), 1);
        let mut request = |resync: bool, since_last: Option<Instant>| {
            signals.key_frame_wanted.store(true, Ordering::Relaxed);
            video.last_key_frame = since_last;
            video.request_key_frame(resync, &signals);
            (
                forced.swap(0, Ordering::Relaxed),
                signals.key_frame_wanted.load(Ordering::Relaxed),
            )
        };
        // How many were forced, and whether the receiver's request still waits.
        assert_eq!(request(false, None), (1, false));
        assert_eq!(request(false, Some(Instant::now())), (0, true));
        let earlier = long_ago(KEY_FRAME_REQUEST_INTERVAL);
        assert_eq!(request(false, Some(earlier)), (1, false));
        assert_eq!(
            request(true, Some(Instant::now())),
            (1, false),
            "one key frame answers both"
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn ignored_delay_change_is_given_up() {
        let (mut sender, _frames, _peer, pipeline) = track_sender(true);
        sender.link.lock().unwrap().set_receiver_delay(400);
        let wanted = Arc::new(AtomicU32::new(200));
        let playout = PlayoutControl::new(400, None, Instant::now());
        let mut video = VideoControl::new(
            &pipeline,
            H264Encoder::X264,
            4_000,
            Some(playout),
            wanted.clone(),
        );
        for (since, frames, delay) in [
            (Instant::now(), PLAYOUT_CHANGE_FRAMES, 200),
            (
                long_ago(PLAYOUT_CHANGE_TIMEOUT),
                PLAYOUT_CHANGE_FRAMES - 1,
                200,
            ),
            (long_ago(PLAYOUT_CHANGE_TIMEOUT), PLAYOUT_CHANGE_FRAMES, 400),
        ] {
            video.playout_change_sent = Some((since, 0));
            sender.frame_id = frames;
            video.adapt_playout_delay(&sender, false);
            assert_eq!(wanted.load(Ordering::Relaxed), delay, "{frames} frames");
            assert_eq!(video.playout.is_none(), delay == 400, "{frames} frames");
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// A receiver that never speaks, or an encoder that gives nothing, ends
    /// the session once its limit passes.
    #[test]
    fn dead_session_ends_at_its_limits() {
        for (silent, started, expected) in [
            (true, Instant::now(), "stopped responding"),
            (false, long_ago(FIRST_FRAME_TIMEOUT), "no encoded frames"),
        ] {
            let (sender, _frames, _peer, pipeline) = track_sender(true);
            let (signals, mut finished) = SessionSignals::new(Arc::default(), 1);
            let (_nacks, inbox) = std::sync::mpsc::sync_channel(1);
            let mut worker = Worker::new(sender, inbox, signals, None);
            worker.started = started;
            if silent {
                worker.last_alive.1 = long_ago(RECEIVER_SILENCE_TIMEOUT);
            }
            let stop = worker.signals.stop.clone();
            let thread = std::thread::spawn(move || worker.run());
            let deadline = Instant::now() + Duration::from_secs(2);
            let outcome = loop {
                if let Ok(outcome) = finished.try_recv() {
                    break outcome;
                }
                if Instant::now() > deadline {
                    stop.store(true, Ordering::Release);
                    panic!("the session went on, expected: {expected}");
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            thread.join().unwrap();
            let err = outcome.unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            pipeline.set_state(gst::State::Null).unwrap();
        }
    }
}
