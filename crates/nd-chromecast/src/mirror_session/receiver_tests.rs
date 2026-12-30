//! Mirroring against a local receiver that answers the OFFER and
//! acknowledges the frames it gets.

use super::*;
use crate::cast::CastEvent;
use crate::cast::test_receiver::TestReceiver;
use crate::mirror::NS_WEBRTC;
use nd_core::media::FilePlaybackControl;
use serde_json::{Value, json};
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Held by each test that starts a session's threads: one of them counts the
/// threads of the process.
pub(super) static ONE_SESSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The receiver's own streams, as its ANSWER names them.
const RECEIVER_SSRCS: [u32; 2] = [100_002, 100_004];

fn answer(offer: &Value, port: u16, constraints: Value) -> Value {
    let streams = offer["offer"]["supportedStreams"].as_array().unwrap().len();
    answer_to(streams, offer, port, constraints)
}

/// An ANSWER that accepts the first `streams` of the offer.
fn answer_to(streams: usize, offer: &Value, port: u16, constraints: Value) -> Value {
    json!({
        "type": "ANSWER",
        "seqNum": offer["seqNum"],
        "result": "ok",
        "answer": {
            "udpPort": port,
            "sendIndexes": (0..streams).collect::<Vec<_>>(),
            "ssrcs": RECEIVER_SSRCS[..streams],
            "constraints": constraints,
        },
    })
}

#[tokio::test]
async fn only_the_apps_answer_counts() {
    let cfg = MirrorConfig::default();

    let receiver = TestReceiver::start("mirror-stranger", |offer| {
        Some(answer(offer, 2_000, Value::Null))
    })
    .await;
    let connected = receiver.open(MIRRORING_APP_ID).await;
    let forged = json!({"offer": {"supportedStreams": [{}, {}]}, "seqNum": 1});
    receiver.say_as(CastEvent {
        source_id: "another-app".into(),
        namespace: NS_WEBRTC.into(),
        payload: answer(&forged, 1_000, Value::Null),
    });
    let session = mirror::negotiate(&connected, &cfg, 1).await;
    assert_eq!(session.unwrap().target(), (receiver.address.ip(), 2_000));

    let receiver = TestReceiver::start("mirror-closed", |_| None).await;
    let connected = receiver.open(MIRRORING_APP_ID).await;
    receiver.close_app();
    let session = mirror::negotiate(&connected, &cfg, 1).await;
    assert!(matches!(session, Err(NdError::Protocol(_))), "{session:?}");

    let receiver = TestReceiver::start("mirror-sound-alone", |offer| {
        let mut sound = answer(offer, 2_000, Value::Null);
        sound["answer"]["sendIndexes"] = json!([1]);
        sound["answer"]["ssrcs"] = json!([RECEIVER_SSRCS[1]]);
        Some(sound)
    })
    .await;
    let connected = receiver.open(MIRRORING_APP_ID).await;
    let session = mirror::negotiate(&connected, &cfg, 1).await;
    assert!(session.is_err(), "no picture: {session:?}");

    // The one outcome that falls back to HTTP.
    let receiver = TestReceiver::start("mirror-refused", |_| {
        Some(json!({"type": "ANSWER_ERROR", "seqNum": 1}))
    })
    .await;
    let connected = receiver.open(MIRRORING_APP_ID).await;
    let session = mirror::negotiate(&connected, &cfg, 1).await;
    let Err(NdError::Unsupported(reason)) = session else {
        panic!("{session:?}");
    };
    assert!(reason.contains("ANSWER_ERROR"), "waited it out: {reason}");
}

/// Acknowledges every whole frame until the sender is gone, counting the
/// pictures in `pictures`.
fn acknowledge(peer: &UdpSocket, pictures: &AtomicUsize) {
    let mut packet = [0; 2048];
    while let Ok((length, sender)) = peer.recv_from(&mut packet) {
        // RTP's 12 bytes, then Cast's flags, frame, packet and last packet.
        let report = (200..=207).contains(&packet[1]);
        let whole = length > 18 && !report && packet[14..16] == packet[16..18];
        if !whole {
            continue;
        }
        let is_picture = packet[1] & 0x7f == mirror::RTP_PAYLOAD_H264;
        pictures.fetch_add(usize::from(is_picture), Ordering::Relaxed);
        let mut feedback = vec![0x8f, 206, 0, 4];
        feedback.extend(RECEIVER_SSRCS[usize::from(!is_picture)].to_be_bytes());
        feedback.extend(&packet[8..12]);
        feedback.extend(b"CAST");
        // The frame received, no losses, and the playout delay applied.
        feedback.extend([packet[13], 0, 0, 150]);
        peer.send_to(&feedback, sender).unwrap();
    }
}

/// A receiver that shows pictures of 240x180, counted as they arrive, with
/// sound of `channels` at most, or without any for zero.
async fn local_receiver(identity: &'static str, channels: u32) -> (TestReceiver, Arc<AtomicUsize>) {
    late_receiver(identity, channels, Duration::ZERO).await
}

/// A [`local_receiver`] that thinks for `wait` before each ANSWER.
async fn late_receiver(
    identity: &'static str,
    channels: u32,
    wait: Duration,
) -> (TestReceiver, Arc<AtomicUsize>) {
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = peer.local_addr().unwrap().port();
    peer.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let pictures = Arc::new(AtomicUsize::new(0));
    let shown = pictures.clone();
    std::thread::spawn(move || acknowledge(&peer, &shown));

    let receiver = TestReceiver::start(identity, move |offer| {
        std::thread::sleep(wait);
        let limits = json!({
            "video": {
                "maxDimensions": {"width": 240, "height": 180, "frameRate": "30"},
                "maxBitRate": 5_000_000,
            },
            "audio": {
                "maxSampleRate": 48_000, "maxChannels": channels.max(1), "maxBitRate": 320_000,
            },
        });
        Some(if channels == 0 {
            answer_to(1, offer, port, limits)
        } else {
            answer(offer, port, limits)
        })
    })
    .await;
    (receiver, pictures)
}

/// A receiver that cannot take the sound gets the picture alone, at the
/// smaller size it asks for, until it closes the app.
#[tokio::test(flavor = "multi_thread")]
async fn picture_alone_reaches_the_receiver() {
    let _alone = ONE_SESSION.lock().await;
    let (receiver, _) = local_receiver("mirror-picture", 1).await;
    let connected = receiver.open(MIRRORING_APP_ID).await;

    let video = pipeline::VideoSource::Test;
    let mut cfg = mirror_config(&video, pipeline::AudioSource::Silence, (320, 240))
        .await
        .unwrap();
    let mut workers = start_capture(&cfg, &video).await.unwrap();
    let running = workers.pipeline.clone();
    let status = SinkStatus::new();
    let (_stop, mut cancel) = tokio::sync::watch::channel(false);
    let session = mirror_capture(
        &connected,
        mirror::Playback::Scheduled,
        None,
        &mut cfg,
        &mut workers,
        &status,
        &mut cancel,
    );
    let watching = async {
        while status.state() != SinkState::Streaming {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let shown = pipeline::negotiated_video_size(&running);
        receiver.close_app();
        Ok(shown)
    };
    let both = async { tokio::try_join!(session, watching) };
    let ended = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("the receiver acknowledges a picture");
    tokio::task::spawn_blocking(move || drop(workers))
        .await
        .unwrap();

    let ((), shown) = ended.unwrap();
    assert_eq!(shown, Some((240, 180)));
    let link = status.link().unwrap();
    assert_eq!((link.width, link.height), (240, 180));
    let offers: Vec<_> = receiver
        .heard()
        .iter()
        .map(|offer| {
            let streams = offer["offer"]["supportedStreams"].as_array().unwrap();
            (offer["seqNum"].as_i64().unwrap(), streams.len())
        })
        .collect();
    assert_eq!(offers, [(1, 2), (2, 1)]);
}

/// Mirrors the file at `path`, played under `control`, to `receiver` until
/// the session ends.
async fn mirror_file(
    receiver: &TestReceiver,
    path: std::path::PathBuf,
    control: &FilePlaybackControl,
    status: &SinkStatus,
) -> Result<()> {
    mirror_file_from(None, receiver, path, control, status).await
}

async fn mirror_file_from(
    start: Option<nd_core::media::PlaybackStart>,
    receiver: &TestReceiver,
    path: std::path::PathBuf,
    control: &FilePlaybackControl,
    status: &SinkStatus,
) -> Result<()> {
    let connected = receiver.open(MIRRORING_APP_ID).await;
    let source = crate::session::tests::film_source(&path, control, start);
    let (_stop, mut cancel) = tokio::sync::watch::channel(false);
    tokio::time::timeout(
        Duration::from_secs(30),
        mirror(
            &connected,
            mirror::Playback::Scheduled,
            &source.video_source(),
            source.media.as_ref(),
            source.size_or((320, 240)),
            status,
            &mut cancel,
        ),
    )
    .await
    .expect("the file ends the session")
}

/// [`mirror_file`] to its end, and the link it announced.
async fn announced_file(
    receiver: &TestReceiver,
    path: std::path::PathBuf,
    control: &FilePlaybackControl,
) -> Result<nd_core::sink::StreamLink> {
    let status = SinkStatus::new();
    let announced = async {
        loop {
            if let Some(link) = status.link() {
                break Ok(link);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let ((), link) = tokio::try_join!(mirror_file(receiver, path, control, &status), announced)?;
    Ok(link)
}

/// The next file follows, though the sound nobody hears has more to play.
#[tokio::test(flavor = "multi_thread")]
async fn picture_alone_plays_the_film_out() {
    let _alone = ONE_SESSION.lock().await;
    let film = crate::session::tests::test_film("mirror-film", 2, 4);
    let (receiver, _) = local_receiver("mirror-film-receiver", 0).await;
    let control = FilePlaybackControl::default();
    let link = announced_file(&receiver, film.clone(), &control).await;
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    assert!(link.unwrap().without_sound, "the person is told");
    assert!(control.played_to_end());
    assert!(control.keeps_timeline(), "a seek goes on in the session");
}

/// The HTTP path, which an unsupported mirroring falls back to, plays it whole.
#[tokio::test(flavor = "multi_thread")]
async fn film_keeps_its_sound() {
    let _alone = ONE_SESSION.lock().await;
    let film = crate::session::tests::test_film("mirror-sound", 1, 1);
    let (receiver, _) = local_receiver("mirror-sound-receiver", 1).await;
    let control = FilePlaybackControl::default();
    let ended = mirror_file(&receiver, film.clone(), &control, &SinkStatus::new()).await;
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    assert!(ended.as_ref().is_err_and(is_unsupported), "{ended:?}");
}

/// There is nothing to gain from the HTTP path's delay, nor to warn about.
#[tokio::test(flavor = "multi_thread")]
async fn silent_film_stays_mirrored() {
    let _alone = ONE_SESSION.lock().await;
    let film = crate::session::tests::test_film("mirror-silent", 1, 0);
    let (receiver, _) = local_receiver("mirror-silent-receiver", 1).await;
    let control = FilePlaybackControl::default();
    let link = announced_file(&receiver, film.clone(), &control).await;
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    assert!(!link.unwrap().without_sound);
}

/// The television takes a while to answer, and a person may pause meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn early_pause_holds_the_film() {
    use nd_core::media::{MediaCommand, PlaybackStart};
    let _alone = ONE_SESSION.lock().await;
    let film = crate::session::tests::test_film("mirror-paused", 4, 0);
    let wait = Duration::from_millis(800);
    let (receiver, pictures) = late_receiver("mirror-paused-receiver", 1, wait).await;
    let control = FilePlaybackControl::default();
    let status = SinkStatus::new();
    let start = PlaybackStart {
        seconds: 1.0,
        paused: false,
        volume: 1.0,
        muted: false,
        height: 0,
    };
    let session = mirror_file_from(Some(start), &receiver, film.clone(), &control, &status);
    let set_paused = async |paused| {
        let control = control.clone();
        let command = move || control.command(&MediaCommand::SetPaused(paused));
        tokio::task::spawn_blocking(command).await.unwrap().unwrap();
    };
    let person = async {
        receiver.asked("OFFER", 1).await;
        // Whenever it comes, up to the first picture.
        while status.state() != SinkState::Streaming {
            set_paused(true).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let held = (control.state().paused, pictures.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let later = pictures.load(Ordering::Relaxed);
        set_paused(false).await;
        Ok((held, later))
    };
    let ended = tokio::try_join!(session, person);
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    let ((), ((paused, before), later)) = ended.unwrap();
    assert!(paused);
    assert_eq!(before, later, "pictures went on");
    assert!(control.played_to_end());
}

/// Some films' sound runs on for a while after their last picture.
#[tokio::test(flavor = "multi_thread")]
async fn seek_brings_ended_picture_back() {
    use nd_core::media::MediaCommand;
    let _alone = ONE_SESSION.lock().await;
    let film = crate::session::tests::test_film("mirror-ended", 1, 4);
    let (receiver, pictures) = local_receiver("mirror-ended-receiver", 2).await;
    let control = FilePlaybackControl::default();
    let status = SinkStatus::new();
    let session = mirror_file(&receiver, film.clone(), &control, &status);
    let person = async {
        while control.state().seconds < 2.0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let before = pictures.load(Ordering::Relaxed);
        let seeking = control.clone();
        tokio::task::spawn_blocking(move || seeking.command(&MediaCommand::SeekTo(0.0)))
            .await
            .unwrap()
            .unwrap();
        Ok(before)
    };
    let ended = tokio::try_join!(session, person);
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    let ((), before) = ended.unwrap();
    assert!(control.played_to_end());
    let shown = pictures.load(Ordering::Relaxed);
    // Of the film's 30, a busy host sends fewer.
    assert!(before >= 5 && shown >= before + 5, "{before}, then {shown}");
}

/// Casts a film to `receiver` until `person` is done with it.
async fn cast_film(
    receiver: &TestReceiver,
    test: &str,
    person: impl Future<Output = ()>,
) -> Result<()> {
    let _alone = ONE_SESSION.lock().await;
    let film = crate::session::tests::test_film(test, 2, 1);
    let source = crate::session::tests::film_source(&film, &FilePlaybackControl::default(), None);
    let status = SinkStatus::new();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let session = crate::stream_to_chromecast(receiver.announced(), source, &status, cancelled);
    let stopping = async {
        person.await;
        cancel.send_replace(true);
    };
    let ended = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(session, stopping).0
    })
    .await;
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    ended.expect("the session ends")
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_mirroring_goes_over_http() {
    let receiver = TestReceiver::start("mirror-fallback", |asked| {
        Some(match asked["type"].as_str()? {
            "OFFER" => json!({"type": "ANSWER_ERROR", "seqNum": asked["seqNum"]}),
            _ => json!({"type": "MEDIA_STATUS"}),
        })
    })
    .await;
    let ended = cast_film(&receiver, "mirror-fallback-film", receiver.asked("LOAD", 1)).await;
    ended.unwrap();
    assert_eq!(receiver.heard()[0]["type"], "OFFER");
}

/// Another sender took the receiver: the HTTP path would take it back.
#[tokio::test(flavor = "multi_thread")]
async fn lost_mirroring_does_not_go_over_http() {
    let receiver = TestReceiver::start("mirror-taken", |_| None).await;
    let taking = async {
        receiver.asked("OFFER", 1).await;
        receiver.close_app();
        // Longer than the session takes to end by itself.
        tokio::time::sleep(Duration::from_secs(3)).await;
    };
    let ended = cast_film(&receiver, "mirror-taken-film", taking).await;
    assert!(matches!(ended, Err(NdError::Protocol(_))), "{ended:?}");
    let heard = receiver.heard();
    assert!(
        heard.iter().all(|asked| asked["type"] != "LOAD"),
        "{heard:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_capture_offers_nothing() {
    let _alone = ONE_SESSION.lock().await;
    let folder = crate::identity::test_store("mirror-no-film-folder");
    std::fs::create_dir_all(&folder).unwrap();
    // Refused by the decoder once the pipeline runs.
    let film = folder.join("film.mkv");
    std::fs::write(&film, b"not a film").unwrap();
    let (receiver, _) = local_receiver("mirror-no-film", 1).await;
    let control = FilePlaybackControl::default();
    let ended = mirror_file(&receiver, film, &control, &SinkStatus::new()).await;
    std::fs::remove_dir_all(folder).unwrap();
    assert!(matches!(ended, Err(NdError::Gst(_))), "{ended:?}");
    assert!(receiver.heard().is_empty(), "{:?}", receiver.heard());
}
