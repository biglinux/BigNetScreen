//! The receiver's side of a mirroring session: RTCP arriving on the shared
//! UDP socket, routed to the track it names.
//!
//! Acknowledgements move each track's [`AckWindow`], retransmission requests
//! go to that track's [`super::worker`], receiver reports and the playout
//! delay the receiver applies go to the track's [`Link`], and picture-loss
//! requests ask the video thread for a key frame. Accepted Cast feedback and
//! picture-loss requests are also the receiver's sign of life.

#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]

use std::collections::HashMap;
use std::net::UdpSocket;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use nd_core::{NdError, Result};

use super::worker::SessionSignals;
use crate::flow::AckWindow;
use crate::link::Link;
use crate::mirror::Negotiated;
use crate::rtcp::{CastFeedback, CompoundPacket, Nack};

/// NACK batches a track's inbox holds; the receiver repeats what is dropped.
const NACK_INBOX: usize = 64;

/// The retransmission requests of one feedback packet, and when it arrived.
pub(super) struct NackBatch {
    pub(super) arrival: Instant,
    pub(super) nacks: Vec<Nack>,
}

struct Track {
    window: Arc<Mutex<AckWindow>>,
    link: Arc<Mutex<Link>>,
    nacks: SyncSender<NackBatch>,
}

/// Where each piece of feedback goes, keyed by our stream's SSRC.
pub(super) struct FeedbackRoutes {
    /// Our SSRC to the receiver's, from the ANSWER. Feedback must name both.
    receiver_ssrcs: HashMap<u32, u32>,
    tracks: HashMap<u32, Track>,
    video_ssrc: Option<u32>,
}

impl FeedbackRoutes {
    pub(super) fn new(session: &Negotiated) -> Self {
        let receiver_ssrcs = session
            .answer
            .send_indexes
            .iter()
            .zip(&session.answer.ssrcs)
            .filter_map(|(index, receiver_ssrc)| {
                session
                    .offer
                    .streams
                    .iter()
                    .find(|stream| stream.index == *index)
                    .map(|stream| (stream.ssrc, *receiver_ssrc))
            })
            .collect();
        Self {
            receiver_ssrcs,
            tracks: HashMap::new(),
            video_ssrc: session.video().map(|stream| stream.ssrc),
        }
    }

    /// Routes feedback for the track sent as `ssrc` to `window` and `link`,
    /// and returns the inbox its retransmission requests arrive in.
    pub(super) fn add_track(
        &mut self,
        ssrc: u32,
        window: Arc<Mutex<AckWindow>>,
        link: Arc<Mutex<Link>>,
    ) -> Receiver<NackBatch> {
        let (nacks, inbox) = std::sync::mpsc::sync_channel(NACK_INBOX);
        self.tracks.insert(
            ssrc,
            Track {
                window,
                link,
                nacks,
            },
        );
        inbox
    }

    /// Applies one datagram. Malformed or foreign packets change nothing.
    fn route(&self, packet: &[u8], signals: &SessionSignals) {
        let arrival = Instant::now();
        let Some(packet) = CompoundPacket::parse(packet) else {
            return;
        };
        for (sender_ssrc, track) in &self.tracks {
            if let Some(receiver_ssrc) = self.receiver_ssrcs.get(sender_ssrc)
                && let Some(block) = packet.report_block_for(*receiver_ssrc, *sender_ssrc)
            {
                track
                    .link
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .report_received(block, arrival);
            }
        }
        if let Some(sender_ssrc) = self.video_ssrc
            && let Some(receiver_ssrc) = self.receiver_ssrcs.get(&sender_ssrc)
            && packet.picture_loss_for(*receiver_ssrc, sender_ssrc)
        {
            signals.key_frame_wanted.store(true, Ordering::Relaxed);
            signals.receiver_alive.fetch_add(1, Ordering::Relaxed);
        }
        for feedback in packet.into_feedbacks() {
            self.apply(feedback, arrival, signals);
        }
    }

    /// Moves the window of the track one feedback block is about, and hands on
    /// the repairs it asks for.
    fn apply(&self, feedback: CastFeedback, arrival: Instant, signals: &SessionSignals) {
        if self.receiver_ssrcs.get(&feedback.sender_ssrc) != Some(&feedback.receiver_ssrc) {
            return;
        }
        let Some(track) = self.tracks.get(&feedback.sender_ssrc) else {
            return;
        };
        // Stale or reordered feedback must not move the window, nor have
        // its repairs served.
        let acknowledged = {
            let mut window = track.window.lock().unwrap_or_else(PoisonError::into_inner);
            if !window.acknowledge(feedback.checkpoint_frame_id, feedback.reference_time) {
                return;
            }
            window.checkpoint()
        };
        if self.video_ssrc == Some(feedback.sender_ssrc) && acknowledged >= 0 {
            signals
                .picture_shown
                .send_if_modified(|shown| !std::mem::replace(shown, true));
        }
        signals.receiver_alive.fetch_add(1, Ordering::Relaxed);
        track
            .link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_receiver_delay(feedback.playout_delay_ms);
        let batch = NackBatch {
            arrival,
            nacks: feedback.nacks,
        };
        if !batch.nacks.is_empty()
            && let Err(TrySendError::Full(_)) = track.nacks.try_send(batch)
        {
            tracing::trace!("NACK inbox full; the receiver will ask again");
        }
    }
}

/// Reads the socket until the session stops. The socket's read timeout
/// bounds how long that takes to notice.
pub(super) fn spawn_reader(
    socket: Arc<UdpSocket>,
    routes: FeedbackRoutes,
    signals: SessionSignals,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("cast-rtcp-rx".into())
        .spawn(move || {
            let mut buf = [0u8; 65_536];
            while !signals.stop.load(Ordering::Acquire) {
                if let Ok(size) = socket.recv(&mut buf)
                    && let Some(datagram) = buf.get(..size)
                {
                    routes.route(datagram, &signals);
                }
            }
        })
        .map_err(|e| NdError::Gst(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror::MirrorConfig;

    /// The video and audio pair the receiver answered with.
    const RECEIVER_SSRCS: [u32; 2] = [VIDEO_RECEIVER, AUDIO_RECEIVER];
    const VIDEO_RECEIVER: u32 = 100_002;
    const AUDIO_RECEIVER: u32 = 100_004;

    fn routes() -> (FeedbackRoutes, u32, u32) {
        let target = "192.0.2.2:51810".parse().unwrap();
        let session = Negotiated::accepting(&MirrorConfig::default(), target, &RECEIVER_SSRCS);
        let video = session.video().unwrap().ssrc;
        let audio = session.audio().unwrap().ssrc;
        (FeedbackRoutes::new(&session), video, audio)
    }

    fn feedback(receiver: u32, sender: u32, checkpoint: u8, lost_frame: Option<u8>) -> Vec<u8> {
        let losses = usize::from(lost_frame.is_some());
        let mut block = vec![0x8F, 206];
        block.extend_from_slice(&(4 + losses as u16).to_be_bytes());
        block.extend_from_slice(&receiver.to_be_bytes());
        block.extend_from_slice(&sender.to_be_bytes());
        block.extend_from_slice(b"CAST");
        block.extend_from_slice(&[checkpoint, losses as u8, 0, 150]);
        if let Some(frame) = lost_frame {
            block.extend_from_slice(&[frame, 0xFF, 0xFF, 0]);
        }
        block
    }

    fn signals() -> SessionSignals {
        SessionSignals::new(Arc::default(), 2).0
    }

    #[test]
    fn feedback_reaches_named_track_only() {
        let (mut routes, video, audio) = routes();
        let video_window = Arc::new(Mutex::new(AckWindow::default()));
        let audio_window = Arc::new(Mutex::new(AckWindow::default()));
        let video_nacks = routes.add_track(video, video_window.clone(), Arc::default());
        let audio_nacks = routes.add_track(audio, audio_window.clone(), Arc::default());
        for id in 0..3 {
            video_window.lock().unwrap().sent(id);
            audio_window.lock().unwrap().sent(id);
        }
        let signals = signals();

        routes.route(&feedback(VIDEO_RECEIVER, video, 0, Some(1)), &signals);
        assert_eq!(video_window.lock().unwrap().checkpoint(), 0);
        assert_eq!(audio_window.lock().unwrap().checkpoint(), -1);
        assert_eq!(video_nacks.try_recv().unwrap().nacks[0].frame_id, 1);
        assert!(audio_nacks.try_recv().is_err());
        assert_eq!(signals.receiver_alive.load(Ordering::Relaxed), 1);

        // The audio pair's receiver SSRC on the video track: someone else's.
        routes.route(&feedback(AUDIO_RECEIVER, video, 2, Some(2)), &signals);
        assert_eq!(video_window.lock().unwrap().checkpoint(), 0);
        assert!(video_nacks.try_recv().is_err());
        assert_eq!(signals.receiver_alive.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn receiver_reports_reach_the_named_link() {
        let (mut routes, video, audio) = routes();
        let (video_link, audio_link) = (Arc::<Mutex<Link>>::default(), Arc::default());
        let _video = routes.add_track(video, Arc::default(), video_link.clone());
        let _audio = routes.add_track(audio, Arc::default(), Arc::clone(&audio_link));
        let ntp = 0x0123_4567_89AB_CDEF;
        let sent = Instant::now().checked_sub(std::time::Duration::from_millis(40));
        for link in [&video_link, &audio_link] {
            link.lock().unwrap().report_sent(ntp, sent.unwrap());
        }
        // RFC 3550, 6.4.2: one report block, of a report held for no time.
        let mut report = vec![0x81, 201, 0, 7];
        report.extend(VIDEO_RECEIVER.to_be_bytes());
        report.extend(video.to_be_bytes());
        report.extend([0; 12]);
        report.extend(0x4567_89AB_u32.to_be_bytes());
        report.extend([0; 4]);
        routes.route(&report, &signals());
        routes.route(&feedback(VIDEO_RECEIVER, video, 255, None), &signals());

        let (video_link, audio_link) = (video_link.lock().unwrap(), audio_link.lock().unwrap());
        let round_trip = video_link.round_trip().unwrap();
        assert!(round_trip.as_millis() >= 40, "{round_trip:?}");
        assert_eq!(video_link.receiver_delay_ms(), Some(150));
        assert_eq!(audio_link.round_trip(), None);
        assert_eq!(audio_link.receiver_delay_ms(), None);
    }

    /// Reordered on the way: older than what the window already knows.
    #[test]
    fn stale_feedback_changes_nothing() {
        let (mut routes, video, _) = routes();
        let window = Arc::new(Mutex::new(AckWindow::default()));
        let nacks = routes.add_track(video, window.clone(), Arc::default());
        for id in 0..4 {
            window.lock().unwrap().sent(id);
        }
        let signals = signals();
        routes.route(&feedback(VIDEO_RECEIVER, video, 255, None), &signals);
        assert!(!*signals.picture_shown.borrow(), "nothing arrived yet");
        routes.route(&feedback(VIDEO_RECEIVER, video, 2, None), &signals);
        assert!(*signals.picture_shown.borrow());
        let alive = signals.receiver_alive.load(Ordering::Relaxed);

        routes.route(&feedback(VIDEO_RECEIVER, video, 1, Some(2)), &signals);
        assert_eq!(window.lock().unwrap().checkpoint(), 2);
        assert!(nacks.try_recv().is_err());
        assert_eq!(signals.receiver_alive.load(Ordering::Relaxed), alive);
    }

    #[test]
    fn video_pli_requests_key_frame() {
        let (routes, video, audio) = routes();
        let signals = signals();
        let pli = |receiver: u32, sender: u32| {
            let mut packet = vec![0x81, 206, 0, 2];
            packet.extend_from_slice(&receiver.to_be_bytes());
            packet.extend_from_slice(&sender.to_be_bytes());
            packet
        };
        routes.route(&pli(AUDIO_RECEIVER, audio), &signals);
        assert!(!signals.key_frame_wanted.load(Ordering::Relaxed));
        routes.route(&pli(VIDEO_RECEIVER, video), &signals);
        assert!(signals.key_frame_wanted.load(Ordering::Relaxed));
    }
}
