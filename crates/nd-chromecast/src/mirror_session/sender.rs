//! One mirroring track on the wire: encoded frames from an `appsink`,
//! encrypted and packetised into Cast RTP, kept until acknowledged for
//! retransmission, and described by RTCP sender reports.
//!
//! [`super::worker`] drives a [`StreamSender`] on its own thread; the ACK
//! window it consults is filled by [`super::feedback`].

use std::collections::{HashSet, VecDeque};
use std::net::UdpSocket;
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;

use nd_core::pacing::{BURST_BUDGET_BYTES, BURST_INTERVAL, BurstPacer};
use nd_core::pipeline::{MIRROR_AUDIO_SINK, MIRROR_VIDEO_SINK};
use nd_core::{NdError, Result};

use super::feedback::NackBatch;
use crate::flow::AckWindow;
use crate::link::Link;
use crate::mirror::{self, OfferedStream, StreamKeys};
use crate::rtcp::{SenderStats, build_sender_report, ntp_timestamp};
use crate::rtp::{Frame, Packetizer, encrypt_frame};

/// How long to wait for a frame before checking for cancellation.
const PULL_TIMEOUT: Duration = Duration::from_millis(20);
/// Packets waiting to be resent, across every NACK of the stream.
const MAX_REPAIR_QUEUE: usize = 4096;
/// The largest encoded frame sent; anything larger ends the session.
const MAX_ENCODED_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// How long, and over how many frames carrying it, the receiver may take to
/// report a playout delay change applied before the session stops asking for
/// it: a receiver that ignores the extension would otherwise get it on every
/// frame. Frames count because a still screen sends few.
pub(super) const PLAYOUT_CHANGE_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const PLAYOUT_CHANGE_FRAMES: u32 = 30;
/// The least time between requests for a key frame: the receiver keeps asking
/// while unhappy, and every key frame costs the encoder its budget.
pub(super) const KEY_FRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// The receiver silence that ends the session.
///
/// It talks constantly (reports and retransmission requests); when it stops,
/// the session ended on that end, and streaming on would send to a closed
/// port while the interface showed a working session.
pub(super) const RECEIVER_SILENCE_TIMEOUT: Duration = Duration::from_secs(8);
/// The interval between sender reports.
const RTCP_INTERVAL: Duration = Duration::from_millis(500);
/// How far video timestamps fall behind capture at first in a low-latency
/// session without audio, on a receiver that mirrors through Chromium
/// ([`crate::mirror::Playback::Chromium`]).
///
/// Chromium plays frames by their RTP timestamp against a clock it starts
/// when playback starts, so the time it takes to start stays as delay for the
/// whole session, and the clock only ever stops: every frame that arrives
/// late adds its lateness for good. Frames stamped behind that clock are
/// shown as soon as they are decoded. A receiver that schedules by the sender
/// report sees no change, since the report's RTP time moves with the frames'.
/// With audio the clock is the audio's, and slipping the picture alone would
/// move it ahead of the sound.
pub(super) const LOW_LATENCY_TIMESTAMP_SLIP: Duration = Duration::from_millis(400);
/// Past the slip, timestamps go on falling behind by this fraction of the
/// time between frames (0.5 %, 5 ms a second), which wins back within
/// seconds what a late frame later adds to Chromium's clock.
const TIMESTAMP_DRIFT_DIVISOR: u32 = 200;
/// When the slip starts, after the first frame: once the receiver plays.
const TIMESTAMP_SLIP_START: Duration = Duration::from_secs(2);
/// The least video allowed to wait for an acknowledgement: two 30 fps
/// frames and 15 ms of capture jitter, Open Screen's `kMinSenderInFlight`.
const MIN_IN_FLIGHT: Duration = Duration::from_micros(81_667);

/// The most video that may wait for an acknowledgement before new frames are
/// dropped, as Open Screen's `SenderImpl::GetMaxInFlightMediaDuration` bounds
/// it: two round trips, at least [`MIN_IN_FLIGHT`], at most two thirds of the
/// playout delay. Past it the receiver could only show the frame late, and
/// every later frame queues behind it: a stall that never catches up.
fn max_in_flight(round_trip: Option<Duration>, playout_delay_ms: u32) -> Duration {
    let ceiling = MIN_IN_FLIGHT.max(Duration::from_millis(u64::from(playout_delay_ms)) * 2 / 3);
    round_trip
        .map_or(Duration::ZERO, |rtt| rtt * 2)
        .clamp(MIN_IN_FLIGHT, ceiling)
}

/// Sender reports are on unless `BIGNETSCREEN_CAST_RTCP` turns them off for
/// diagnosis: a long-lived stream needs its A/V clock mapping.
fn rtcp_enabled() -> bool {
    resolve_rtcp_enabled(std::env::var("BIGNETSCREEN_CAST_RTCP").ok().as_deref())
}

fn resolve_rtcp_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

/// The encoded timestamp in the pipeline's running-time domain.
///
/// x264 and NVENC offset PTS by 1000 hours to allow negative DTS; sending that
/// raw value beside a running-time sender report desynchronises video and
/// audio.
fn sample_running_time(sample: &gst::Sample) -> Result<gst::ClockTime> {
    sample
        .buffer()
        .and_then(|buffer| buffer.pts())
        .and_then(|pts| {
            sample
                .segment()?
                .downcast_ref::<gst::ClockTime>()?
                .to_running_time(pts)
        })
        .ok_or_else(|| NdError::Gst("encoded frame has no valid running-time timestamp".into()))
}

/// A running time in a stream's RTP time base. The product is computed in
/// 128 bits: in 64 it overflows after about 57 hours at 90 kHz. The result
/// wraps at 32 bits as RTP timestamps do.
fn rtp_ticks(running_ns: u64, time_base: u32) -> u32 {
    (u128::from(running_ns) * u128::from(time_base) / 1_000_000_000) as u32
}

/// A frame kept for retransmission. Only the lookup of an incoming NACK uses
/// the wire id's low byte.
struct SentFrame {
    id: u32,
    /// The encrypted packets.
    packets: Vec<Vec<u8>>,
    /// When each packet last left, first send or repair: a request the
    /// receiver made before it could have seen that send is stale.
    packet_sent: Vec<Instant>,
}

/// Whether a send that failed lost its datagram as the network does, leaving
/// the receiver to ask for it: the socket's queue stayed full, or a route or
/// the receiver's port is gone for now. One that never comes back ends the
/// session through [`RECEIVER_SILENCE_TIMEOUT`].
fn lost_on_the_way(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        err.kind(),
        ErrorKind::WouldBlock
            | ErrorKind::ConnectionRefused
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkDown
    ) || err.raw_os_error() == Some(libc::ENOBUFS)
}

fn video_frame_interval(fps: u32) -> Duration {
    // Round up so timestamp rounding cannot turn two frames into a false gap.
    Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(fps.max(1))))
}

/// Streams one track (video or audio) from its `appsink` to the receiver.
///
/// It runs on a thread of its own ([`super::worker`]): `appsink` is a blocking
/// API, and Opus frames every 10 ms cannot wait on the video cadence.
pub(super) struct StreamSender {
    sink: gst_app::AppSink,
    packetizer: Packetizer,
    keys: StreamKeys,
    /// The socket shared by every stream in the session.
    ///
    /// The receiver learns the sender's address from the first packet and ties
    /// the session to that IP:port pair. One socket per stream would make
    /// video and audio arrive from different source ports, and the receiver
    /// would treat half the traffic as belonging to another session.
    socket: Arc<UdpSocket>,
    /// Keeps this stream's packets inside the burst ceiling.
    pacer: BurstPacer,
    repair_queue: VecDeque<(u32, usize)>,
    queued_repairs: HashSet<(u32, usize)>,
    time_base: u32,
    expected_frame_interval: Duration,
    pub(super) frame_id: u32,
    label: &'static str,
    /// The frames not acknowledged yet, for serving retransmission requests:
    /// the ACK window bounds them well inside the range of the wire's
    /// eight-bit frame id.
    history: VecDeque<SentFrame>,
    /// Expanded monotonic receiver checkpoint and the bounded sent window.
    pub(super) checkpoint: Arc<Mutex<AckWindow>>,
    /// The round trip and the receiver's playout delay, from its reports.
    /// Never locked together with `checkpoint`.
    pub(super) link: Arc<Mutex<Link>>,
    /// The playout delay the session wants, in ms, shared by its tracks.
    playout_delay_ms: Arc<AtomicU32>,
    /// The delay the OFFER asked for, until the session moves it.
    offered_delay_ms: Option<u32>,
    /// The delay being announced, since when and on how many frames.
    announced_delay: Option<(u32, Instant, u32)>,
    /// A sender report after every frame, so the receiver answers, and asks
    /// for what it lost, within a round trip.
    pub(super) report_every_frame: bool,
    /// A key frame this sender needs to resync. Only this track's thread may
    /// take it ([`Self::take_key_frame_request`]) and force the IDR.
    key_frame_request: bool,
    /// Waiting for that IDR: until it arrives every P-frame references frames
    /// that were dropped and never reached the receiver.
    resyncing: bool,
    resync_requested: Option<Instant>,
    /// Frames not sent: refused by a full ACK window, or video waiting for a
    /// key frame after such a refusal.
    pub(super) frames_dropped: u64,
    /// The part of `frames_dropped` refused by a full ACK window.
    pub(super) dropped_window: u64,
    /// The part refused by [`max_in_flight`].
    pub(super) dropped_in_flight: u64,
    pub(super) stats: SenderStats,
    /// Outgoing-flow diagnostics: discontinuity in the frames' timestamps (a
    /// hole born before the network) and the largest wall-clock gap between
    /// two sends (a late sender thread).
    pub(super) flow: FlowWatch,
    pub(super) clock_origin: SystemTime,
    /// The pipeline's base time when streaming began; see [`Self::session_time`].
    pub(super) base_origin: gst::ClockTime,
    pipeline: gst::Pipeline,
    last_report: Option<Instant>,
    has_media: bool,
    rtcp_enabled: bool,
    last_probe: Instant,
    /// How far video timestamps fall behind capture before they drift; see
    /// [`LOW_LATENCY_TIMESTAMP_SLIP`]. Zero leaves them alone.
    pub(super) timestamp_slip_target: Duration,
    /// How far they are behind now: the slip grows a little per frame.
    timestamp_slip: Duration,
    first_frame_sent: Option<Instant>,
    /// The previous frame's running time; for video it bounds the slip's step.
    last_pts: Option<gst::ClockTime>,
    /// What was captured before this running time is dropped: it piled up
    /// while the receiver negotiated, and a receiver that starts its clock on
    /// the first frame it gets would keep that backlog as delay.
    pub(super) capture_start: Option<gst::ClockTime>,
}

impl StreamSender {
    /// The `appsink` and label follow from the track itself, so a video
    /// frame can never go out under the audio SSRC.
    pub(super) fn new(
        pipeline: &gst::Pipeline,
        stream: &OfferedStream,
        socket: Arc<UdpSocket>,
        fps: u32,
        pacer: BurstPacer,
        playout_delay_ms: Arc<AtomicU32>,
    ) -> Result<Self> {
        let (element_name, label) = if stream.is_video {
            (MIRROR_VIDEO_SINK, "video")
        } else {
            (MIRROR_AUDIO_SINK, "audio")
        };
        let sink = pipeline
            .by_name(element_name)
            .ok_or_else(|| NdError::Gst(format!("element {element_name} not found")))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| NdError::Gst(format!("{element_name} is not an appsink")))?;

        Ok(Self {
            sink,
            packetizer: Packetizer::new(stream.ssrc, stream.payload_type),
            keys: stream.keys.clone(),
            socket,
            pacer,
            repair_queue: Default::default(),
            queued_repairs: Default::default(),
            time_base: if stream.is_video {
                mirror::VIDEO_TIME_BASE
            } else {
                mirror::AUDIO_TIME_BASE
            },
            expected_frame_interval: if stream.is_video {
                video_frame_interval(fps)
            } else {
                Duration::from_millis(10)
            },
            frame_id: 0,
            label,
            history: VecDeque::new(),
            checkpoint: Arc::default(),
            link: Arc::default(),
            offered_delay_ms: Some(playout_delay_ms.load(Ordering::Relaxed)),
            announced_delay: None,
            playout_delay_ms,
            report_every_frame: false,
            key_frame_request: false,
            resyncing: stream.is_video,
            resync_requested: None,
            frames_dropped: 0,
            dropped_window: 0,
            dropped_in_flight: 0,
            stats: SenderStats::default(),
            flow: FlowWatch::default(),
            clock_origin: SystemTime::UNIX_EPOCH,
            base_origin: gst::ClockTime::ZERO,
            pipeline: pipeline.clone(),
            last_report: None,
            has_media: false,
            rtcp_enabled: rtcp_enabled(),
            last_probe: Instant::now(),
            timestamp_slip_target: Duration::ZERO,
            timestamp_slip: Duration::ZERO,
            first_frame_sent: None,
            last_pts: None,
            capture_start: None,
        })
    }

    /// A running time on the session's timeline. A flushing seek restarts the
    /// running time at zero and moves the base time on by as much, so the sum
    /// keeps going forward and the receiver never sees time run backwards.
    fn session_time(&self, running: gst::ClockTime) -> gst::ClockTime {
        let moved = self
            .pipeline
            .base_time()
            .unwrap_or(gst::ClockTime::ZERO)
            .saturating_sub(self.base_origin);
        running + moved
    }

    /// Pulls one frame and sends it. `Ok(false)` at the end of the stream, which
    /// a flushing seek moves away from.
    pub(super) fn pump(&mut self) -> Result<bool> {
        let sample = match self.sink.try_pull_sample(gst::ClockTime::from_mseconds(
            PULL_TIMEOUT.as_millis() as u64,
        )) {
            Some(sample) => sample,
            None => {
                if self.sink.is_eos() {
                    return Ok(false);
                }
                return Ok(true); // there simply was no frame ready yet
            }
        };

        let buffer = sample
            .buffer()
            .ok_or_else(|| NdError::Gst("encoded Cast sample has no buffer".into()))?;
        let pts = self.session_time(sample_running_time(&sample)?);
        if self.capture_start.is_some_and(|start| pts < start) {
            return Ok(true);
        }

        let in_flight_limit = self.is_video().then(|| {
            let round_trip = self
                .link
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .round_trip();
            max_in_flight(round_trip, self.playout_delay_ms.load(Ordering::Relaxed))
        });
        let (window_full, in_flight_full) = {
            let window = self
                .checkpoint
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if window.pending() != 0 && window.last_progress.elapsed() > RECEIVER_SILENCE_TIMEOUT {
                return Err(NdError::Protocol(format!(
                    "the receiver stopped acknowledging the {} track",
                    self.label
                )));
            }
            // Not before the first acknowledgement: a receiver that lost the
            // first frame, or is still starting its decoder, learns of it only
            // from the frames that follow, and holding those back stalls the
            // session before it starts.
            let in_flight_full = window.checkpoint() >= 0
                && in_flight_limit.is_some_and(|limit| {
                    window
                        .oldest_unacked_sent()
                        .is_some_and(|sent| sent.elapsed() > limit)
                });
            (!window.can_send(), in_flight_full)
        };
        if window_full {
            self.dropped_window += 1;
        } else if in_flight_full {
            self.dropped_in_flight += 1;
        }
        let has_room = !window_full && !in_flight_full;

        // A key frame depends on nothing; the rest reference the previous
        // one. That is how the receiver knows where it can start decoding.
        let is_key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);

        // Before encrypting and packetising: a frame the receiver has no room
        // for costs the same CPU and network as one it can use. For audio "no
        // room" is the eight-bit frame window alone: a media-time budget drops
        // audio whenever an ACK is slow to cross a wireless network. Video
        // also keeps to [`max_in_flight`].
        if self.skip_while_receiver_catches_up(is_key, has_room) {
            return Ok(true);
        }

        let map = buffer.map_readable().map_err(|_| {
            NdError::Gst("cannot map encoded Cast frame; dependency chain cannot be skipped".into())
        })?;
        if map.len() > MAX_ENCODED_FRAME_BYTES {
            return Err(NdError::Gst(
                "encoded Cast frame exceeds the 4 MiB safety limit".into(),
            ));
        }
        self.send_frame(&map, is_key, pts)
    }

    /// Encrypts, packetises and sends one frame under the next id, and keeps
    /// it for retransmission. `Ok(false)` when the session stopped mid-frame.
    fn send_frame(&mut self, frame: &[u8], is_key: bool, pts: gst::ClockTime) -> Result<bool> {
        let reference = (!is_key && self.frame_id > 0).then(|| self.frame_id - 1);

        let first_frame_sent = *self.first_frame_sent.get_or_insert_with(Instant::now);
        if !self.timestamp_slip_target.is_zero()
            && first_frame_sent.elapsed() > TIMESTAMP_SLIP_START
        {
            // At most half the time since the previous frame, so the
            // timestamps keep rising when frames come in a burst.
            let since_last = self.last_pts.map_or(self.expected_frame_interval, |last| {
                Duration::from_nanos(pts.saturating_sub(last).nseconds())
            });
            let interval = since_last.min(self.expected_frame_interval);
            self.timestamp_slip = if self.timestamp_slip < self.timestamp_slip_target {
                (self.timestamp_slip + interval / 2).min(self.timestamp_slip_target)
            } else {
                self.timestamp_slip + interval / TIMESTAMP_DRIFT_DIVISOR
            };
        }
        self.last_pts = Some(pts);
        let rtp_timestamp = rtp_ticks(self.slipped_ns(pts), self.time_base);

        let new_playout_delay_ms = self.playout_delay_change();
        let encrypted = encrypt_frame(&self.keys.key, &self.keys.iv_mask, self.frame_id, frame);
        let packets = self.packetizer.packetize(&Frame {
            frame_id: self.frame_id,
            reference_frame_id: reference,
            rtp_timestamp,
            payload: &encrypted,
            new_playout_delay_ms,
        });

        let acknowledged = {
            let mut window = self
                .checkpoint
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            window.sent(self.frame_id);
            window.checkpoint()
        };
        // Open Screen sends the initial clock mapping before the first RTP
        // packet, but never before a valid encoded frame establishes a track.
        self.has_media = true;
        self.send_report_if_due();
        let mut packet_sent = Vec::with_capacity(packets.len());
        let mut queue_full = false;
        for packet in &packets {
            // Each packet would wait as long for a queue that does not drain;
            // the receiver asks for the rest of the frame.
            if !queue_full {
                match self.pacer.send(&self.socket, packet) {
                    Ok(_) => self.stats.record(packet.len().saturating_sub(12)),
                    Err(_) if self.pacer.is_stopped() => return Ok(false),
                    Err(err) if lost_on_the_way(&err) => {
                        tracing::debug!(stream = self.label, %err, "packet lost before the network");
                        queue_full = err.kind() == std::io::ErrorKind::WouldBlock;
                    }
                    Err(err) => return Err(NdError::Network(err.to_string())),
                }
            }
            packet_sent.push(Instant::now());
        }
        while self
            .history
            .front()
            .is_some_and(|frame| i64::from(frame.id) <= acknowledged)
        {
            self.history.pop_front();
        }
        self.history.push_back(SentFrame {
            id: self.frame_id,
            packets,
            packet_sent,
        });

        self.flow
            .record(pts.nseconds(), self.expected_frame_interval);

        if self.report_every_frame {
            self.send_report();
        } else {
            self.send_report_if_due();
        }

        tracing::trace!(
            stream = self.label,
            frame = self.frame_id,
            key = is_key,
            bytes = frame.len(),
            "frame sent"
        );

        self.frame_id = self.frame_id.checked_add(1).ok_or_else(|| {
            NdError::Protocol(
                "Cast frame counter exhausted; reconnect to rotate encryption keys".into(),
            )
        })?;
        Ok(true)
    }

    /// Whether to drop this frame without allocating it an id.
    ///
    /// Both tracks keep inside the eight-bit wire window, startup included:
    /// a low audio bitrate does not exempt it. After video drops a frame only
    /// an IDR restarts the dependency chain, so it is requested once there is
    /// room to send it, again while none comes, and every frame until it
    /// arrives is dropped too.
    fn skip_while_receiver_catches_up(&mut self, is_key: bool, has_room: bool) -> bool {
        if !has_room {
            if self.is_video() {
                self.resyncing = true;
                self.resync_requested = None;
            }
            self.frames_dropped += 1;
            return true;
        }
        if self.resyncing {
            if !is_key {
                if self
                    .resync_requested
                    .is_none_or(|at| at.elapsed() >= KEY_FRAME_REQUEST_INTERVAL)
                {
                    self.key_frame_request = true;
                    self.resync_requested = Some(Instant::now());
                }
                // Waiting for the first key frame is no sign of congestion.
                if self.frame_id > 0 {
                    self.frames_dropped += 1;
                }
                return true;
            }
            self.resyncing = false;
            self.resync_requested = None;
        }
        false
    }

    /// The playout delay to announce on the next frame: the one the session
    /// moved to, while the receiver reports applying another. Repeated, since
    /// the frame that carried it may be lost, until the receiver applies it or
    /// shows that it does not ([`PLAYOUT_CHANGE_TIMEOUT`]).
    fn playout_delay_change(&mut self) -> Option<NonZeroU16> {
        let wanted = self.playout_delay_ms.load(Ordering::Relaxed);
        if self.offered_delay_ms == Some(wanted) {
            return None;
        }
        self.offered_delay_ms = None;
        let applied = self
            .link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .receiver_delay_ms()?;
        if u32::from(applied) == wanted {
            return None;
        }
        let (announced, since, frames) =
            self.announced_delay
                .get_or_insert((wanted, Instant::now(), 0));
        if *announced != wanted {
            (*announced, *since, *frames) = (wanted, Instant::now(), 0);
        }
        if *frames >= PLAYOUT_CHANGE_FRAMES && since.elapsed() > PLAYOUT_CHANGE_TIMEOUT {
            return None;
        }
        *frames += 1;
        u16::try_from(wanted).ok().and_then(NonZeroU16::new)
    }

    /// A running time as the RTP timestamps carry it, after the slip.
    fn slipped_ns(&self, running: gst::ClockTime) -> u64 {
        let slip = u64::try_from(self.timestamp_slip.as_nanos()).unwrap_or(u64::MAX);
        running.nseconds().saturating_sub(slip)
    }

    /// Whether a key frame is needed to resync, clearing the request.
    pub(super) fn take_key_frame_request(&mut self) -> bool {
        std::mem::take(&mut self.key_frame_request)
    }

    pub(super) fn unacked_frames(&self) -> u32 {
        self.checkpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending()
    }

    pub(super) fn ssrc(&self) -> u32 {
        self.packetizer.ssrc()
    }

    pub(super) fn label(&self) -> &str {
        self.label
    }

    pub(super) fn is_video(&self) -> bool {
        self.time_base == mirror::VIDEO_TIME_BASE
    }

    /// Queues the packets the receiver declared lost and resends one burst of
    /// the queue. Without retransmission one lost datagram leaves a frame
    /// incomplete and the receiver waits for it forever.
    ///
    /// A request names every packet the receiver lacks when it writes it,
    /// including packets of a frame still leaving here and repairs still on
    /// the way. A packet sent less than a round trip before the request
    /// arrived is not resent, as in Open Screen's
    /// `SenderImpl::OnReceiverIsMissingPackets`: resending it doubles the
    /// traffic of a frame in flight and reads as loss to [`crate::rate`].
    pub(super) fn retransmit(&mut self, batches: &[NackBatch]) -> Retransmission {
        let acknowledged = self
            .checkpoint
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .checkpoint();
        let round_trip = self
            .link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .round_trip()
            .unwrap_or_default();
        let mut stale = 0;
        // Deduplicate whole-frame and bitmap requests. The work queue keeps
        // full frame ids, so delayed work cannot alias a newer eight-bit id.
        let requests = batches
            .iter()
            .flat_map(|batch| batch.nacks.iter().map(move |nack| (batch.arrival, nack)));
        for (arrival, nack) in requests.take(256) {
            // Not among the unacknowledged: a request the checkpoint overtook.
            let Some(frame) = self.history.iter().find(|frame| {
                i64::from(frame.id) > acknowledged && frame.id as u8 == nack.frame_id
            }) else {
                continue;
            };
            let too_recent = arrival.checked_sub(round_trip).unwrap_or(arrival);
            let ids = nack
                .packet_ids()
                .map(|ids| ids.into_iter().map(usize::from).collect::<Vec<_>>())
                .unwrap_or_else(|| (0..frame.packets.len()).collect());
            for id in ids {
                if self.repair_queue.len() >= MAX_REPAIR_QUEUE {
                    break;
                }
                let Some(sent) = frame.packet_sent.get(id) else {
                    continue;
                };
                if *sent > too_recent {
                    stale += 1;
                    continue;
                }
                let key = (frame.id, id);
                if self.queued_repairs.insert(key) {
                    self.repair_queue.push_back(key);
                }
            }
        }
        let started = Instant::now();
        let mut bytes = 0;
        let mut sent = 0;
        // One burst of repair work per turn; retain the rest for the next turn
        // instead of restarting a large whole-frame NACK at packet zero.
        while bytes + crate::rtp::MAX_PACKET_SIZE <= BURST_BUDGET_BYTES
            && started.elapsed() < BURST_INTERVAL
            && !self.pacer.is_stopped()
        {
            let Some(key @ (frame_id, id)) = self.repair_queue.pop_front() else {
                break;
            };
            self.queued_repairs.remove(&key);
            if i64::from(frame_id) <= acknowledged {
                continue;
            }
            let Some(frame) = self.history.iter_mut().find(|frame| frame.id == frame_id) else {
                continue;
            };
            let Some(packet) = frame.packets.get(id) else {
                continue;
            };
            if self.pacer.send(&self.socket, packet).is_ok() {
                sent += 1;
                bytes += packet.len();
                self.stats.record(packet.len().saturating_sub(12));
                frame.packet_sent[id] = Instant::now();
            }
        }
        Retransmission { sent, stale }
    }

    /// Resends the newest packet when the receiver has acknowledged nothing
    /// for an RTCP interval, so a lost tail packet still draws feedback.
    pub(super) fn probe_stalled_receiver(&mut self) {
        if self.last_probe.elapsed() < RTCP_INTERVAL {
            return;
        }
        let needs_probe = {
            let window = self
                .checkpoint
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            window.pending() != 0 && window.last_progress.elapsed() >= RTCP_INTERVAL
        };
        if needs_probe {
            self.last_probe = Instant::now();
            if let Some(packet) = self.history.back().and_then(|frame| frame.packets.last())
                && self.pacer.send(&self.socket, packet).is_ok()
            {
                self.stats.record(packet.len().saturating_sub(12));
            }
        }
    }

    /// Enabled by default; see [`rtcp_enabled`] for the diagnostic opt-out.
    pub(super) fn send_report_if_due(&mut self) {
        if self
            .last_report
            .is_none_or(|last| last.elapsed() >= RTCP_INTERVAL)
        {
            self.send_report();
        }
    }

    fn send_report(&mut self) {
        if !self.rtcp_enabled || !self.has_media {
            return;
        }
        let Some(running) = self.pipeline.current_running_time() else {
            return;
        };
        let running = self.session_time(running);
        // NTP and RTP describe the same instant: NTP is anchored once to the
        // pipeline clock, so a wall-clock step cannot move it against RTP.
        let Some(now) = self
            .clock_origin
            .checked_add(Duration::from_nanos(running.nseconds()))
        else {
            return;
        };
        let timestamp = rtp_ticks(self.slipped_ns(running), self.time_base);
        let ntp = ntp_timestamp(now);
        let report = build_sender_report(self.packetizer.ssrc(), ntp, timestamp, self.stats);
        match self.pacer.send(&self.socket, &report) {
            Ok(_) => {
                let sent = Instant::now();
                self.last_report = Some(sent);
                self.link
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .report_sent(ntp, sent);
            }
            Err(err) => {
                self.last_report = Some(Instant::now());
                tracing::debug!(stream = self.label, %err, "failed to send a sender report");
            }
        }
    }
}

/// Watches how regular the output is.
///
/// It exists to separate two explanations that sound identical to a listener
/// ("the sound stutters"): either the hole comes from the pipeline, and the
/// frames' timestamps jump, or the sender thread was late.
#[derive(Debug, Default)]
pub(super) struct FlowWatch {
    /// The previous frame's timestamp (ns).
    last_pts_ns: Option<u64>,
    /// The previous send's instant.
    last_send: Option<Instant>,
    /// Frames sent since the last report.
    frames: u64,
    /// Timestamp jumps larger than twice the expected interval.
    pts_jumps: u64,
    /// The largest jump observed, in ms.
    worst_pts_jump_ms: u64,
    /// The largest wall-clock gap between two sends, in ms.
    ///
    /// Expect this above the frame interval: [`BurstPacer`] spreads a key
    /// frame over several windows, holding back the send that follows it. A
    /// high number with `pts_jumps = 0` is pacing at work, not a late thread.
    worst_send_gap_ms: u64,
}

impl FlowWatch {
    /// Records a frame. `expected` is the nominal interval between frames.
    fn record(&mut self, pts_ns: u64, expected: Duration) {
        let now = Instant::now();
        if let Some(prev) = self.last_pts_ns {
            let delta = pts_ns.saturating_sub(prev);
            let limit = expected.as_nanos() as u64 * 2;
            if delta > limit {
                self.pts_jumps += 1;
                self.worst_pts_jump_ms = self.worst_pts_jump_ms.max(delta / 1_000_000);
            }
        }
        if let Some(prev) = self.last_send {
            let gap = now.duration_since(prev).as_millis() as u64;
            self.worst_send_gap_ms = self.worst_send_gap_ms.max(gap);
        }
        self.last_pts_ns = Some(pts_ns);
        self.last_send = Some(now);
        self.frames += 1;
    }

    /// Returns the accumulated figures and restarts the count.
    pub(super) fn take(&mut self) -> (u64, u64, u64, u64) {
        let out = (
            self.frames,
            self.pts_jumps,
            self.worst_pts_jump_ms,
            self.worst_send_gap_ms,
        );
        self.frames = 0;
        self.pts_jumps = 0;
        self.worst_pts_jump_ms = 0;
        self.worst_send_gap_ms = 0;
        out
    }
}

/// The outcome of one round of retransmissions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Retransmission {
    /// Packets actually resent.
    pub(super) sent: usize,
    /// Requested packets sent too recently for the request to have seen them.
    pub(super) stale: usize,
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::flow::MAX_UNACKED_FRAMES;
    use crate::rtcp::Nack;

    #[test]
    fn pts_converted_through_segment() {
        gst::init().unwrap();
        let offset = gst::ClockTime::from_seconds(1000 * 3600);
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(offset);
        let mut buffer = gst::Buffer::new();
        buffer
            .get_mut()
            .unwrap()
            .set_pts(offset + gst::ClockTime::from_mseconds(33));
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .segment(&segment)
            .build();
        assert_eq!(
            sample_running_time(&sample).unwrap(),
            gst::ClockTime::from_mseconds(33)
        );
    }

    #[test]
    fn missing_pts_is_an_error() {
        gst::init().unwrap();
        let buffer = gst::Buffer::new();
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .segment(&segment)
            .build();
        assert!(sample_running_time(&sample).is_err());
    }

    #[test]
    fn flow_gap_follows_video_fps() {
        for (fps, expected_jumps) in [(24, 0), (30, 0), (60, 1)] {
            let mut flow = FlowWatch::default();
            let interval = video_frame_interval(fps);
            flow.record(0, interval);
            flow.record(50_000_000, interval);
            assert_eq!(flow.pts_jumps, expected_jumps, "{fps} fps");
        }
    }

    #[test]
    fn flow_tolerates_timestamp_rounding() {
        for fps in [24, 30, 60, 120, 144] {
            let mut flow = FlowWatch::default();
            let interval = video_frame_interval(fps);
            for frame in [0, 2, 4, 6, 8] {
                flow.record(frame * 1_000_000_000 / u64::from(fps), interval);
            }
            assert_eq!(flow.pts_jumps, 0, "{fps} fps");
        }
        assert_eq!(video_frame_interval(0), Duration::from_secs(1));
    }

    #[test]
    fn flow_keeps_opus_ten_millisecond_cadence() {
        let mut flow = FlowWatch::default();
        let interval = Duration::from_millis(10);
        for pts in [0, 10_000_000, 30_000_000] {
            flow.record(pts, interval);
        }
        assert_eq!(flow.pts_jumps, 0);
        flow.record(60_000_000, interval);
        assert_eq!(flow.pts_jumps, 1);
        assert_eq!(flow.worst_pts_jump_ms, 30);
    }

    #[test]
    fn rtp_ticks_follow_stream_time_base() {
        let second = 1_000_000_000;
        assert_eq!(rtp_ticks(second, mirror::VIDEO_TIME_BASE), 90_000);
        assert_eq!(rtp_ticks(second, mirror::AUDIO_TIME_BASE), 48_000);
        // Past 57 hours the product overflows 64 bits; the result still only
        // wraps at 32 bits, as an RTP timestamp does.
        let three_days = 72 * 3600 * second;
        let exact = 72 * 3600 * 90_000_u64;
        assert_eq!(
            rtp_ticks(three_days, mirror::VIDEO_TIME_BASE),
            (exact % (1 << 32)) as u32
        );
    }

    #[test]
    fn corrected_sender_reports_default_on() {
        assert!(resolve_rtcp_enabled(None));
        assert!(resolve_rtcp_enabled(Some("1")));
        for value in ["0", "false", "OFF", "no"] {
            assert!(!resolve_rtcp_enabled(Some(value)));
        }
    }

    /// A video sender fed through an `appsrc`, sending to a local socket.
    fn video_sender() -> (StreamSender, gst_app::AppSrc, UdpSocket, gst::Pipeline) {
        track_sender(true)
    }

    /// A sender of the video or audio track, as [`video_sender`].
    pub(in crate::mirror_session) fn track_sender(
        video: bool,
    ) -> (StreamSender, gst_app::AppSrc, UdpSocket, gst::Pipeline) {
        gst::init().unwrap();
        let sink = if video {
            MIRROR_VIDEO_SINK
        } else {
            MIRROR_AUDIO_SINK
        };
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=frames format=time ! appsink name={sink} sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let frames = pipeline
            .by_name("frames")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(peer.local_addr().unwrap()).unwrap();
        let (_, offer) = mirror::build_offer(&mirror::MirrorConfig::default(), 1).unwrap();
        let stream = offer.streams.iter().find(|s| s.is_video == video).unwrap();
        let pacer = BurstPacer::new(Arc::default());
        let delay = Arc::new(AtomicU32::new(mirror::DEFAULT_TARGET_DELAY_MS));
        let sender =
            StreamSender::new(&pipeline, stream, Arc::new(socket), 30, pacer, delay).unwrap();
        (sender, frames, peer, pipeline)
    }

    /// Pumps until the sender has taken the frame just pushed, sent or dropped.
    fn pump_frame(sender: &mut StreamSender) {
        let before = (sender.frame_id, sender.frames_dropped);
        for _ in 0..100 {
            assert!(sender.pump().unwrap());
            if (sender.frame_id, sender.frames_dropped) != before {
                return;
            }
        }
        panic!("the pushed frame never reached the sender");
    }

    fn push(frames: &gst_app::AppSrc, index: u64, key: bool) {
        push_at(frames, 33 * index, key);
    }

    fn push_at(frames: &gst_app::AppSrc, ms: u64, key: bool) {
        push_sized(frames, ms, key, 64);
    }

    fn push_sized(frames: &gst_app::AppSrc, ms: u64, key: bool, bytes: usize) {
        let mut buffer = gst::Buffer::from_slice(vec![0u8; bytes]);
        let buffer_mut = buffer.get_mut().unwrap();
        buffer_mut.set_pts(gst::ClockTime::from_mseconds(ms));
        if !key {
            buffer_mut.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        frames.push_buffer(buffer).unwrap();
    }

    /// Pumps until the sender refuses the frame just pushed.
    fn pump_error(sender: &mut StreamSender) -> String {
        for _ in 0..100 {
            if let Err(err) = sender.pump() {
                return err.to_string();
            }
        }
        panic!("the sender went on");
    }

    #[test]
    fn unacknowledged_track_ends_the_session() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        push(&frames, 0, true);
        pump_frame(&mut sender);
        sender.checkpoint.lock().unwrap().last_progress = Instant::now()
            .checked_sub(RECEIVER_SILENCE_TIMEOUT + Duration::from_millis(1))
            .unwrap();
        push(&frames, 1, false);
        let err = pump_error(&mut sender);
        assert!(err.contains("stopped acknowledging"), "{err}");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn oversized_frame_is_refused() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        push_sized(&frames, 0, true, MAX_ENCODED_FRAME_BYTES + 1);
        let err = pump_error(&mut sender);
        assert!(err.contains("4 MiB"), "{err}");
        assert_eq!(sender.frame_id, 0);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// A network queue that does not drain costs a frame one wait, not one
    /// for each of its packets.
    #[test]
    fn full_queue_gives_up_the_frame() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixDatagram;
        let (mut sender, frames, _peer, pipeline) = video_sender();
        // UDP on the loopback never fills; a local datagram socket does.
        let (socket, _unread) = UnixDatagram::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        while socket.send(&[0; 1200]).is_ok() {}
        socket.set_nonblocking(false).unwrap();
        let wait = Duration::from_millis(50);
        socket.set_write_timeout(Some(wait)).unwrap();
        sender.socket = Arc::new(UdpSocket::from(OwnedFd::from(socket)));
        push_sized(&frames, 0, true, 100_000);
        let started = Instant::now();
        pump_frame(&mut sender);
        let packets = u32::try_from(sender.history[0].packets.len()).unwrap();
        assert!(packets > 60, "{packets} packets");
        assert!(started.elapsed() < wait * packets / 3);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn sound_before_start_is_dropped() {
        let (mut sender, frames, _peer, pipeline) = track_sender(false);
        sender.capture_start = Some(gst::ClockTime::from_mseconds(100));
        for ms in [0, 50, 100, 150] {
            push_at(&frames, ms, true);
        }
        frames.end_of_stream().unwrap();
        // The base time is set once the pipeline reaches PLAYING.
        let (reached, _, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        reached.unwrap();
        sender.base_origin = pipeline.base_time().unwrap();
        while sender.pump().unwrap() {}
        assert_eq!(sender.frame_id, 2, "the sound from 100 ms on is sent");
        assert_eq!(sender.last_pts, Some(gst::ClockTime::from_mseconds(150)));
    }

    /// The backlog is no congestion, and what follows it needs a key frame.
    #[test]
    fn picture_before_start_is_dropped() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        sender.capture_start = Some(gst::ClockTime::from_mseconds(100));
        for (ms, key) in [(0, true), (33, false), (1433, false), (1466, true)] {
            push_at(&frames, ms, key);
        }
        frames.end_of_stream().unwrap();
        pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        sender.base_origin = pipeline.base_time().unwrap();
        while sender.pump().unwrap() {}
        assert_eq!((sender.frame_id, sender.frames_dropped), (1, 0));
        assert_eq!(sender.last_pts, Some(gst::ClockTime::from_mseconds(1466)));
        assert!(sender.take_key_frame_request());
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn dropped_video_resumes_at_key_frame() {
        let (mut sender, frames, peer, pipeline) = video_sender();
        // Room in time for the whole frame window: only its count is tested.
        sender.playout_delay_ms.store(60_000, Ordering::Relaxed);
        *sender.link.lock().unwrap() = Link::with_round_trip(Duration::from_secs(10));
        let window = MAX_UNACKED_FRAMES;
        for index in 0..u64::from(window) {
            push(&frames, index, index == 0);
            pump_frame(&mut sender);
        }
        assert_eq!(sender.frame_id, window);

        // No room: the frame is dropped without taking an id.
        push(&frames, 200, false);
        pump_frame(&mut sender);
        assert_eq!((sender.frame_id, sender.dropped_window), (window, 1));

        // Room again, but interframes reference what was dropped: they wait
        // for a key frame, which is asked for once.
        sender
            .checkpoint
            .lock()
            .unwrap()
            .acknowledge((window - 1) as u8, None);
        push(&frames, 201, false);
        pump_frame(&mut sender);
        assert_eq!(sender.frame_id, window);
        assert!(sender.take_key_frame_request());
        push(&frames, 202, false);
        pump_frame(&mut sender);
        assert!(!sender.take_key_frame_request());
        assert_eq!(sender.frames_dropped, 3);

        // None came: asked again.
        sender.resync_requested = Instant::now().checked_sub(KEY_FRAME_REQUEST_INTERVAL);
        push(&frames, 203, false);
        pump_frame(&mut sender);
        assert!(sender.take_key_frame_request());

        // The key frame takes the next id and references nothing.
        peer.set_nonblocking(true).unwrap();
        let mut packet = [0u8; 1500];
        while peer.recv(&mut packet).is_ok() {}
        push(&frames, 204, true);
        pump_frame(&mut sender);
        assert_eq!(sender.frame_id, window + 1);
        let mut last = None;
        while let Ok(size) = peer.recv(&mut packet) {
            // Sender reports share the socket; RTP carries payload type 101.
            if packet[1] & 0x7f == mirror::RTP_PAYLOAD_H264 {
                last = Some(packet[..size].to_vec());
            }
        }
        let rtp = last.expect("the key frame was sent");
        assert_eq!(
            rtp[12] & 0b1100_0000,
            0b1000_0000,
            "key frame, no reference"
        );
        assert_eq!(rtp[13], window as u8);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn video_waits_no_longer_than_the_in_flight_limit() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        let limit = max_in_flight(None, mirror::DEFAULT_TARGET_DELAY_MS);
        push(&frames, 0, true);
        pump_frame(&mut sender);
        // Before the first acknowledgement the limit does not apply.
        std::thread::sleep(limit);
        push(&frames, 1, false);
        pump_frame(&mut sender);
        assert_eq!((sender.frame_id, sender.dropped_in_flight), (2, 0));

        sender.checkpoint.lock().unwrap().acknowledge(0, None);
        push(&frames, 2, false);
        pump_frame(&mut sender);
        assert_eq!(sender.frame_id, 3);
        // Frame 1 now waits longer than the limit allows.
        std::thread::sleep(limit);
        push(&frames, 3, false);
        pump_frame(&mut sender);
        assert_eq!((sender.frame_id, sender.dropped_in_flight), (3, 1));
        assert_eq!(sender.dropped_window, 0);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn slipped_timestamps_keep_rising_and_reach_the_slip() {
        let (mut sender, frames, peer, pipeline) = video_sender();
        sender.timestamp_slip_target = LOW_LATENCY_TIMESTAMP_SLIP;
        peer.set_nonblocking(true).unwrap();
        push(&frames, 0, true);
        pump_frame(&mut sender);
        sender.first_frame_sent = Some(
            Instant::now()
                .checked_sub(TIMESTAMP_SLIP_START * 2)
                .unwrap(),
        );
        for index in 1..30 {
            push(&frames, index, false);
            pump_frame(&mut sender);
        }
        let mut stamps = Vec::new();
        let mut packet = [0u8; 1500];
        while let Ok(size) = peer.recv(&mut packet) {
            if size > 12 && packet[1] & 0x7f == mirror::RTP_PAYLOAD_H264 {
                stamps.push(u32::from_be_bytes([
                    packet[4], packet[5], packet[6], packet[7],
                ]));
            }
        }
        assert_eq!(stamps.len(), 30);
        assert!(
            stamps.windows(2).all(|pair| pair[1] > pair[0]),
            "{stamps:?}"
        );
        // Frame 29 was captured 29 * 33 ms in; its stamp is the slip earlier,
        // reached in steps of half a frame, then 1/200 of a frame more for
        // each frame after it.
        let ticks_per_ms = mirror::VIDEO_TIME_BASE / 1000;
        let captured = 29 * 33 * ticks_per_ms;
        let slip = u32::try_from(LOW_LATENCY_TIMESTAMP_SLIP.as_millis()).unwrap() * ticks_per_ms;
        let reached_at = slip.div_ceil(33 * ticks_per_ms / 2);
        assert!(reached_at < 29, "the test must reach the slip");
        let drift = (29 - reached_at) * 33 * ticks_per_ms / TIMESTAMP_DRIFT_DIVISOR;
        // Each stamp is truncated to a whole tick.
        let expected = captured - slip - drift;
        assert!(
            (stamps[29] - stamps[0]).abs_diff(expected) <= 1,
            "{} ticks, expected {expected}",
            stamps[29] - stamps[0]
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn slipped_timestamps_keep_rising_through_a_burst() {
        let (mut sender, frames, peer, pipeline) = video_sender();
        sender.timestamp_slip_target = LOW_LATENCY_TIMESTAMP_SLIP;
        peer.set_nonblocking(true).unwrap();
        push_at(&frames, 0, true);
        pump_frame(&mut sender);
        sender.first_frame_sent = Some(
            Instant::now()
                .checked_sub(TIMESTAMP_SLIP_START * 2)
                .unwrap(),
        );
        // Frames 5 ms apart, far under the 33 ms interval.
        for ms in [33, 38, 43, 48, 53] {
            push_at(&frames, ms, false);
            pump_frame(&mut sender);
        }
        let mut stamps = Vec::new();
        let mut packet = [0u8; 1500];
        while let Ok(size) = peer.recv(&mut packet) {
            if size > 12 && packet[1] & 0x7f == mirror::RTP_PAYLOAD_H264 {
                stamps.push(u32::from_be_bytes([
                    packet[4], packet[5], packet[6], packet[7],
                ]));
            }
        }
        assert_eq!(stamps.len(), 6);
        assert!(
            stamps.windows(2).all(|pair| pair[1] > pair[0]),
            "{stamps:?}"
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn in_flight_limit_follows_open_screen() {
        let ms = Duration::from_millis;
        assert_eq!(max_in_flight(None, 150), MIN_IN_FLIGHT);
        assert_eq!(max_in_flight(Some(ms(10)), 20), MIN_IN_FLIGHT);
        assert_eq!(
            max_in_flight(Some(ms(60)), 150),
            ms(100),
            "two thirds of the delay"
        );
        assert_eq!(max_in_flight(Some(ms(60)), 400), ms(120), "two round trips");
    }

    /// Open Screen's `OnReceiverIsMissingPackets` threshold: a packet sent
    /// within a round trip of the request's arrival is not resent.
    #[test]
    fn requests_for_packets_on_their_way_are_not_served() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        push(&frames, 0, true);
        pump_frame(&mut sender);
        let nack = Nack {
            frame_id: 0,
            packet_id: 0xFFFF,
            bitmask: 0,
        };
        let sent = sender.history[0].packet_sent[0];
        let early = NackBatch {
            arrival: sent.checked_sub(Duration::from_millis(1)).unwrap(),
            nacks: vec![nack],
        };
        let outcome = sender.retransmit(&[early]);
        assert_eq!((outcome.sent, outcome.stale), (0, 1));

        *sender.link.lock().unwrap() = Link::with_round_trip(Duration::from_millis(20));
        let within_round_trip = NackBatch {
            arrival: sent + Duration::from_millis(10),
            nacks: vec![nack],
        };
        assert_eq!(sender.retransmit(&[within_round_trip]).sent, 0);

        let late = NackBatch {
            arrival: sent + Duration::from_millis(30),
            nacks: vec![nack],
        };
        assert_eq!(sender.retransmit(&[late]).sent, 1);
        assert!(
            sender.history[0].packet_sent[0] > sent,
            "the repair is a send"
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// Frames stay until acknowledged, however long that takes, and a request
    /// for one the checkpoint passed is nothing to serve.
    #[test]
    fn unacknowledged_frames_are_kept() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        sender.playout_delay_ms.store(60_000, Ordering::Relaxed);
        *sender.link.lock().unwrap() = Link::with_round_trip(Duration::from_secs(10));
        for index in 0..4 {
            push(&frames, index, index == 0);
            pump_frame(&mut sender);
        }
        let held = |sender: &StreamSender| sender.history.iter().map(|f| f.id).collect::<Vec<_>>();
        assert_eq!(held(&sender), [0, 1, 2, 3]);
        sender.checkpoint.lock().unwrap().acknowledge(1, None);
        push(&frames, 4, false);
        pump_frame(&mut sender);
        assert_eq!(held(&sender), [2, 3, 4]);
        let overtaken = NackBatch {
            arrival: Instant::now() + Duration::from_secs(60),
            nacks: vec![Nack {
                frame_id: 1,
                packet_id: 0xFFFF,
                bitmask: 0,
            }],
        };
        assert_eq!(sender.retransmit(&[overtaken]), Retransmission::default());
        // Acknowledged and still held: not even counted as sent too recently.
        sender.checkpoint.lock().unwrap().acknowledge(4, None);
        assert_eq!(
            sender.retransmit(&[whole_frame(4, Instant::now())]),
            Retransmission::default()
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }

    fn whole_frame(frame_id: u8, arrival: Instant) -> NackBatch {
        NackBatch {
            arrival,
            nacks: vec![Nack {
                frame_id,
                packet_id: 0xFFFF,
                bitmask: 0,
            }],
        }
    }

    #[test]
    fn acknowledgment_drops_queued_repairs() {
        let (mut sender, frames, _peer, pipeline) = video_sender();
        push_sized(&frames, 0, true, 200_000);
        pump_frame(&mut sender);
        let packets = sender.history[0].packets.len();
        let later = Instant::now() + Duration::from_secs(1);
        let burst = sender.retransmit(&[whole_frame(0, later)]).sent;
        assert!((1..packets).contains(&burst), "{burst} of {packets}");
        sender.checkpoint.lock().unwrap().acknowledge(0, None);
        assert_eq!(sender.retransmit(&[]), Retransmission::default());
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn repair_queue_is_bounded() {
        let (mut sender, _frames, _peer, pipeline) = video_sender();
        let packets = MAX_REPAIR_QUEUE + 1000;
        let sent = Instant::now();
        sender.history.push_back(SentFrame {
            id: 0,
            packets: vec![vec![0; 20]; packets],
            packet_sent: vec![sent; packets],
        });
        let burst = sender.retransmit(&[whole_frame(0, sent)]).sent;
        assert_eq!(burst + sender.repair_queue.len(), MAX_REPAIR_QUEUE);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// The kernel reports a refused datagram on the next send of the socket.
    #[test]
    fn refused_datagram_is_a_lost_packet() {
        let (mut sender, frames, peer, pipeline) = video_sender();
        let port = peer.local_addr().unwrap();
        drop(peer);
        for index in 0..4 {
            push(&frames, index, index == 0);
            pump_frame(&mut sender);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sender.frame_id, 4, "the session goes on");
        let peer = UdpSocket::bind(port).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let everything = NackBatch {
            arrival: Instant::now() + Duration::from_secs(1),
            nacks: (0..4)
                .map(|frame_id| Nack {
                    frame_id,
                    packet_id: 0xFFFF,
                    bitmask: 0,
                })
                .collect(),
        };
        assert!(sender.retransmit(&[everything]).sent >= 3);
        assert!(peer.recv(&mut [0; 1500]).is_ok(), "the lost packets follow");
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn delay_change_is_announced() {
        let (mut sender, _frames, _peer, pipeline) = video_sender();
        // A receiver that applies another delay than the one offered.
        sender.link.lock().unwrap().set_receiver_delay(400);
        assert_eq!(sender.playout_delay_change(), None);

        sender.playout_delay_ms.store(200, Ordering::Relaxed);
        for _ in 0..PLAYOUT_CHANGE_FRAMES {
            assert_eq!(sender.playout_delay_change(), NonZeroU16::new(200));
        }
        let (_, since, _) = sender.announced_delay.as_mut().unwrap();
        *since = since
            .checked_sub(PLAYOUT_CHANGE_TIMEOUT + Duration::from_millis(1))
            .unwrap();
        assert_eq!(sender.playout_delay_change(), None, "it was ignored");

        // Another move is another chance, the offered delay included.
        let offered = mirror::DEFAULT_TARGET_DELAY_MS;
        sender.playout_delay_ms.store(offered, Ordering::Relaxed);
        assert_eq!(
            sender.playout_delay_change().map(|ms| u32::from(ms.get())),
            Some(offered)
        );
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
