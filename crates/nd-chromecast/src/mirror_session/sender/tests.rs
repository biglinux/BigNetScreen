use super::super::timestamps::{
    LOW_LATENCY_TIMESTAMP_SLIP, TIMESTAMP_DRIFT_DIVISOR, TIMESTAMP_SLIP_START,
};
use super::*;
use crate::flow::MAX_UNACKED_FRAMES;
use crate::rtcp::Nack;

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
    let sender = StreamSender::new(&pipeline, stream, Arc::new(socket), 30, pacer, delay).unwrap();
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

pub(in crate::mirror_session) fn push(frames: &gst_app::AppSrc, index: u64, key: bool) {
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

/// Gives frames so long to be acknowledged that no test waits it out.
fn allow_long_flights(sender: &StreamSender) -> Duration {
    let (round_trip, playout_delay_ms) = (Duration::from_secs(10), 60_000);
    sender
        .playout_delay_ms
        .store(playout_delay_ms, Ordering::Relaxed);
    *sender.link.lock().unwrap() = Link::with_round_trip(round_trip);
    max_in_flight(Some(round_trip), playout_delay_ms)
}

/// The datagrams that reached `peer` and were not read yet.
fn datagrams(peer: &UdpSocket) -> Vec<Vec<u8>> {
    peer.set_nonblocking(true).unwrap();
    let mut packet = [0u8; 1500];
    std::iter::from_fn(|| {
        peer.recv(&mut packet)
            .ok()
            .map(|size| packet[..size].to_vec())
    })
    .collect()
}

/// The picture's packets among [`datagrams`], which sender reports share.
fn picture_packets(peer: &UdpSocket) -> Vec<Vec<u8>> {
    let mut packets = datagrams(peer);
    packets.retain(|packet| packet[1] & 0x7f == mirror::RTP_PAYLOAD_H264);
    packets
}

fn be_u32(packet: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(packet[at..at + 4].try_into().unwrap())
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
    let packets = u32::try_from(sender.repairs.history[0].packets.len()).unwrap();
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
    assert_eq!(
        sender.slip.last_pts,
        Some(gst::ClockTime::from_mseconds(150))
    );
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
    assert_eq!(
        sender.slip.last_pts,
        Some(gst::ClockTime::from_mseconds(1466))
    );
    assert!(sender.take_key_frame_request());
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn dropped_video_resumes_at_key_frame() {
    let (mut sender, frames, peer, pipeline) = video_sender();
    allow_long_flights(&sender);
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
    datagrams(&peer);
    push(&frames, 204, true);
    pump_frame(&mut sender);
    assert_eq!(sender.frame_id, window + 1);
    let rtp = picture_packets(&peer)
        .pop()
        .expect("the key frame was sent");
    assert_eq!(
        rtp[12] & 0b1100_0000,
        0b1000_0000,
        "key frame, no reference"
    );
    assert_eq!(rtp[13], window as u8);
    pipeline.set_state(gst::State::Null).unwrap();
}

/// The flush of a seek takes the frame that waited for the sender with it.
#[test]
fn seek_resumes_at_key_frame() {
    let (mut sender, frames, _peer, pipeline) = video_sender();
    for (ms, key) in [(0, true), (33, false)] {
        push_at(&frames, ms, key);
        pump_frame(&mut sender);
    }
    push_at(&frames, 0, false);
    pump_frame(&mut sender);
    assert_eq!((sender.frame_id, sender.frames_dropped), (2, 1));
    assert!(sender.take_key_frame_request());
    push_at(&frames, 33, true);
    pump_frame(&mut sender);
    assert_eq!(sender.frame_id, 3);
    pipeline.set_state(gst::State::Null).unwrap();
}

/// A receiver dates a frame by the nearest report: the report's clock, moved
/// by the ticks between the two.
#[test]
fn reports_date_the_frames_across_a_seek() {
    let (mut sender, frames, peer, pipeline) = video_sender();
    allow_long_flights(&sender);
    push_at(&frames, 0, true);
    // The base time is set once the pipeline reaches PLAYING.
    pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();
    let base = pipeline.base_time().unwrap();
    let origin = Duration::from_secs(1_800_000_000);
    sender.base_origin = base;
    sender.clock_origin = SystemTime::UNIX_EPOCH + origin;
    sender.report_every_frame = true;
    pump_frame(&mut sender);
    push_at(&frames, 33, false);
    pump_frame(&mut sender);
    // What a flushing seek does: the running time starts again from zero.
    std::thread::sleep(Duration::from_millis(100));
    let played = pipeline.current_running_time().unwrap();
    pipeline.set_base_time(base + played);
    for (ms, key) in [(0, true), (33, false)] {
        push_at(&frames, ms, key);
        pump_frame(&mut sender);
    }

    let (reports, pictures): (Vec<_>, Vec<_>) = datagrams(&peer)
        .into_iter()
        .partition(|packet| packet[1] == 200);
    let ms = Duration::from_millis;
    let played = Duration::from_nanos(played.nseconds());
    let captured = [ms(0), ms(33), played, played + ms(33)];
    assert_eq!(pictures.len(), captured.len());
    assert!(reports.len() >= captured.len());
    for report in &reports {
        // Seconds since 1900, 70 years with 17 leap days before Unix's.
        let seconds = u64::from(be_u32(report, 8)) - (70 * 365 + 17) * 86_400;
        let fraction = f64::from(be_u32(report, 12)) / 4_294_967_296.0;
        let clock = seconds.checked_sub(origin.as_secs()).unwrap() as f64 + fraction;
        for (picture, captured) in pictures.iter().zip(captured) {
            let ahead = i64::from(be_u32(picture, 4)) - i64::from(be_u32(report, 16));
            let shown = clock + ahead as f64 / f64::from(mirror::VIDEO_TIME_BASE);
            assert!(
                (shown - captured.as_secs_f64()).abs() < 0.001,
                "dated {shown} s, captured at {captured:?}"
            );
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
}

/// A lost last packet draws no request: nothing after it tells of it.
#[test]
fn silent_receiver_is_sent_the_newest_packet() {
    let (mut sender, frames, peer, pipeline) = video_sender();
    push(&frames, 0, true);
    pump_frame(&mut sender);
    let newest = picture_packets(&peer).pop().unwrap();
    let long_ago = Instant::now().checked_sub(RTCP_INTERVAL * 2).unwrap();
    sender.last_probe = long_ago;
    sender.checkpoint.lock().unwrap().last_progress = long_ago;
    sender.probe_stalled_receiver();
    assert_eq!(picture_packets(&peer), [newest]);
    sender.probe_stalled_receiver();
    assert!(picture_packets(&peer).is_empty(), "once an interval");

    sender.checkpoint.lock().unwrap().acknowledge(0, None);
    sender.last_probe = long_ago;
    sender.checkpoint.lock().unwrap().last_progress = long_ago;
    sender.probe_stalled_receiver();
    assert!(picture_packets(&peer).is_empty(), "nothing is missing");
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn video_keeps_its_in_flight_limit() {
    let (mut sender, frames, _peer, pipeline) = video_sender();
    let limit = allow_long_flights(&sender);
    push(&frames, 0, true);
    pump_frame(&mut sender);
    // Before the first acknowledgement the limit does not apply.
    sender.checkpoint.lock().unwrap().age(limit);
    push(&frames, 1, false);
    pump_frame(&mut sender);
    assert_eq!((sender.frame_id, sender.dropped_in_flight), (2, 0));

    sender.checkpoint.lock().unwrap().acknowledge(0, None);
    push(&frames, 2, false);
    pump_frame(&mut sender);
    assert_eq!(sender.frame_id, 3);
    // Frame 1 now waits longer than the limit allows.
    sender.checkpoint.lock().unwrap().age(limit);
    push(&frames, 3, false);
    pump_frame(&mut sender);
    assert_eq!((sender.frame_id, sender.dropped_in_flight), (3, 1));
    assert_eq!(sender.dropped_window, 0);
    pipeline.set_state(gst::State::Null).unwrap();
}

#[test]
fn slipped_timestamps_rise_to_the_slip() {
    let (mut sender, frames, peer, pipeline) = video_sender();
    sender.slip.target = LOW_LATENCY_TIMESTAMP_SLIP;
    push(&frames, 0, true);
    pump_frame(&mut sender);
    sender.slip.first_frame = Some(
        Instant::now()
            .checked_sub(TIMESTAMP_SLIP_START * 2)
            .unwrap(),
    );
    for index in 1..30 {
        push(&frames, index, false);
        pump_frame(&mut sender);
    }
    let packets = picture_packets(&peer);
    let stamps: Vec<_> = packets.iter().map(|packet| be_u32(packet, 4)).collect();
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
fn slipped_timestamps_rise_through_bursts() {
    let (mut sender, frames, peer, pipeline) = video_sender();
    sender.slip.target = LOW_LATENCY_TIMESTAMP_SLIP;
    push_at(&frames, 0, true);
    pump_frame(&mut sender);
    sender.slip.first_frame = Some(
        Instant::now()
            .checked_sub(TIMESTAMP_SLIP_START * 2)
            .unwrap(),
    );
    // Frames 5 ms apart, far under the 33 ms interval.
    for ms in [33, 38, 43, 48, 53] {
        push_at(&frames, ms, false);
        pump_frame(&mut sender);
    }
    let packets = picture_packets(&peer);
    let stamps: Vec<_> = packets.iter().map(|packet| be_u32(packet, 4)).collect();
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
fn recent_packets_are_sent_once() {
    let (mut sender, frames, _peer, pipeline) = video_sender();
    push(&frames, 0, true);
    pump_frame(&mut sender);
    let nack = Nack {
        frame_id: 0,
        packet_id: 0xFFFF,
        bitmask: 0,
    };
    let sent = sender.repairs.history[0].packet_sent[0];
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
        sender.repairs.history[0].packet_sent[0] > sent,
        "the repair is a send"
    );
    pipeline.set_state(gst::State::Null).unwrap();
}

/// Frames stay until acknowledged, however long that takes, and a request
/// for one the checkpoint passed is nothing to serve.
#[test]
fn unacknowledged_frames_are_kept() {
    let (mut sender, frames, _peer, pipeline) = video_sender();
    allow_long_flights(&sender);
    for index in 0..4 {
        push(&frames, index, index == 0);
        pump_frame(&mut sender);
    }
    let held = |sender: &StreamSender| {
        sender
            .repairs
            .history
            .iter()
            .map(|f| f.id)
            .collect::<Vec<_>>()
    };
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
    let mut resent = sender.retransmit(&[everything]).sent;
    // A busy host may spend a whole burst on one packet.
    for _ in 0..100 {
        resent += sender.retransmit(&[]).sent;
    }
    assert!(resent >= 3, "{resent}");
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
