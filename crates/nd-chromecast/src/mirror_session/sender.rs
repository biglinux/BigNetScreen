//! One mirroring track on the wire: encoded frames from an `appsink`,
//! encrypted and packetised into Cast RTP, kept until acknowledged for
//! retransmission, and described by RTCP sender reports.
//!
//! [`super::worker`] drives a [`StreamSender`] on its own thread; the ACK
//! window it consults is filled by [`super::feedback`].

use std::net::UdpSocket;
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;

use nd_core::pacing::BurstPacer;
use nd_core::pipeline::{MIRROR_AUDIO_SINK, MIRROR_VIDEO_SINK};
use nd_core::{NdError, Result};

use super::feedback::NackBatch;
use super::flow_watch::{FlowWatch, video_frame_interval};
use super::repairs::{Repairs, SentFrame};
use super::timestamps::{TimestampSlip, rtp_ticks, sample_running_time};
use crate::flow::AckWindow;
use crate::link::Link;
use crate::mirror::{self, OfferedStream, StreamKeys};
use crate::rtcp::{SenderStats, build_sender_report, ntp_timestamp};
use crate::rtp::{Frame, Packetizer, encrypt_frame};

/// How long to wait for a frame before checking for cancellation.
const PULL_TIMEOUT: Duration = Duration::from_millis(20);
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

/// The `appsink` and label of the video or audio track. Both follow from the
/// track itself, so a video frame can never go out under the audio SSRC.
fn track_sink(pipeline: &gst::Pipeline, video: bool) -> Result<(gst_app::AppSink, &'static str)> {
    let (element_name, label) = if video {
        (MIRROR_VIDEO_SINK, "video")
    } else {
        (MIRROR_AUDIO_SINK, "audio")
    };
    let sink = pipeline
        .by_name(element_name)
        .ok_or_else(|| NdError::Gst(format!("element {element_name} not found")))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| NdError::Gst(format!("{element_name} is not an appsink")))?;
    Ok((sink, label))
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
    time_base: u32,
    expected_frame_interval: Duration,
    pub(super) frame_id: u32,
    label: &'static str,
    repairs: Repairs,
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
    /// The running time of the last frame pulled.
    last_running: Option<gst::ClockTime>,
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
    pub(super) slip: TimestampSlip,
    /// What was captured before this running time is dropped: it piled up
    /// while the receiver negotiated, and a receiver that starts its clock on
    /// the first frame it gets would keep that backlog as delay.
    pub(super) capture_start: Option<gst::ClockTime>,
}

impl StreamSender {
    pub(super) fn new(
        pipeline: &gst::Pipeline,
        stream: &OfferedStream,
        socket: Arc<UdpSocket>,
        fps: u32,
        pacer: BurstPacer,
        playout_delay_ms: Arc<AtomicU32>,
    ) -> Result<Self> {
        let (sink, label) = track_sink(pipeline, stream.is_video)?;
        Ok(Self {
            sink,
            packetizer: Packetizer::new(stream.ssrc, stream.payload_type),
            keys: stream.keys.clone(),
            socket,
            pacer,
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
            repairs: Repairs::default(),
            checkpoint: Arc::default(),
            link: Arc::default(),
            offered_delay_ms: Some(playout_delay_ms.load(Ordering::Relaxed)),
            announced_delay: None,
            playout_delay_ms,
            report_every_frame: false,
            key_frame_request: false,
            resyncing: stream.is_video,
            resync_requested: None,
            last_running: None,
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
            slip: TimestampSlip::default(),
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
        let running = sample_running_time(&sample)?;
        // A flushing seek restarts the running time, and drops the frames that
        // waited here: what follows may reference one of them.
        if self.last_running.replace(running) >= Some(running) && self.is_video() {
            self.resyncing = true;
            self.resync_requested = None;
        }
        let pts = self.session_time(running);
        if self.capture_start.is_some_and(|start| pts < start) {
            return Ok(true);
        }

        let has_room = self.receiver_has_room()?;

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

    /// Whether the receiver has room for one more frame, counting what is in
    /// the way when it has not. An error once it stops acknowledging.
    fn receiver_has_room(&mut self) -> Result<bool> {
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
        Ok(!window_full && !in_flight_full)
    }

    /// Encrypts, packetises and sends one frame under the next id, and keeps
    /// it for retransmission. `Ok(false)` when the session stopped mid-frame.
    fn send_frame(&mut self, frame: &[u8], is_key: bool, pts: gst::ClockTime) -> Result<bool> {
        let reference = (!is_key && self.frame_id > 0).then(|| self.frame_id - 1);

        self.slip.advance(pts, self.expected_frame_interval);
        let rtp_timestamp = rtp_ticks(self.slip.apply(pts), self.time_base);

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
        let Some(packet_sent) = self.send_packets(&packets)? else {
            return Ok(false);
        };
        let sent = SentFrame {
            id: self.frame_id,
            packets,
            packet_sent,
        };
        self.repairs.keep(sent, acknowledged);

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

    /// Sends a frame's packets, and tells when each left. `None` when the
    /// session stopped meanwhile.
    fn send_packets(&mut self, packets: &[Vec<u8>]) -> Result<Option<Vec<Instant>>> {
        let mut packet_sent = Vec::with_capacity(packets.len());
        let mut queue_full = false;
        for packet in packets {
            // Each packet would wait as long for a queue that does not drain;
            // the receiver asks for the rest of the frame.
            if !queue_full {
                match self.pacer.send(&self.socket, packet) {
                    Ok(_) => self.stats.record(packet.len().saturating_sub(12)),
                    Err(_) if self.pacer.is_stopped() => return Ok(None),
                    Err(err) if lost_on_the_way(&err) => {
                        tracing::debug!(stream = self.label, %err, "packet lost before the network");
                        queue_full = err.kind() == std::io::ErrorKind::WouldBlock;
                    }
                    Err(err) => return Err(NdError::Network(err.to_string())),
                }
            }
            packet_sent.push(Instant::now());
        }
        Ok(Some(packet_sent))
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

    /// Whether a key frame is needed to resync, clearing the request.
    pub(super) fn take_key_frame_request(&mut self) -> bool {
        std::mem::take(&mut self.key_frame_request)
    }

    /// How long the receiver holds a frame before showing it.
    pub(super) fn playout_delay(&self) -> Duration {
        Duration::from_millis(self.playout_delay_ms.load(Ordering::Relaxed).into())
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
        let stale = self.repairs.request(batches, acknowledged, round_trip);
        let sent =
            self.repairs
                .send_burst(acknowledged, &self.pacer, &self.socket, &mut self.stats);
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
            if let Some(packet) = self.repairs.newest_packet()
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
        let timestamp = rtp_ticks(self.slip.apply(running), self.time_base);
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

/// The outcome of one round of retransmissions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Retransmission {
    /// Packets actually resent.
    pub(super) sent: usize,
    /// Requested packets sent too recently for the request to have seen them.
    pub(super) stale: usize,
}

#[cfg(test)]
pub(super) mod tests;
