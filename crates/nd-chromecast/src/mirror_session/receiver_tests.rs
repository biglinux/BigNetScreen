//! Mirroring against a local receiver that answers the OFFER and
//! acknowledges the frames it gets.

use super::*;
use crate::cast::CastEvent;
use crate::cast::test_receiver::TestReceiver;
use crate::mirror::NS_WEBRTC;
use serde_json::{Value, json};

/// The receiver's own streams, as its ANSWER names them.
const RECEIVER_SSRCS: [u32; 2] = [100_002, 100_004];

fn answer(offer: &Value, port: u16, constraints: Value) -> Value {
    let streams = offer["offer"]["supportedStreams"].as_array().unwrap().len();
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

async fn mirroring_app(receiver: &TestReceiver, name: &str) -> (CastChannel, LaunchedApp) {
    let (ip, port) = (receiver.address.ip(), receiver.address.port());
    let channel = CastChannel::connect_to(ip, port, name).await.unwrap();
    let app = channel.launch(MIRRORING_APP_ID).await.unwrap();
    (channel, app)
}

#[tokio::test]
async fn only_the_apps_answer_counts() {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let cfg = MirrorConfig::default();

    let receiver = TestReceiver::start("mirror-stranger", |offer| {
        Some(answer(offer, 2_000, Value::Null))
    })
    .await;
    let (channel, app) = mirroring_app(&receiver, "mirror-stranger").await;
    let forged = json!({"offer": {"supportedStreams": [{}, {}]}, "seqNum": 1});
    receiver.say_as(CastEvent {
        source_id: "another-app".into(),
        namespace: NS_WEBRTC.into(),
        payload: answer(&forged, 1_000, Value::Null),
    });
    let session = mirror::negotiate(&channel, &app, ip, &cfg, 1).await;
    assert_eq!(session.unwrap().target(), (ip, 2_000));

    let receiver = TestReceiver::start("mirror-closed", |_| None).await;
    let (channel, app) = mirroring_app(&receiver, "mirror-closed").await;
    receiver.close_app();
    let session = mirror::negotiate(&channel, &app, ip, &cfg, 1).await;
    assert!(matches!(session, Err(NdError::Protocol(_))), "{session:?}");

    // The one outcome that falls back to HTTP.
    let receiver = TestReceiver::start("mirror-refused", |_| {
        Some(json!({"type": "ANSWER_ERROR", "seqNum": 1}))
    })
    .await;
    let (channel, app) = mirroring_app(&receiver, "mirror-refused").await;
    let session = mirror::negotiate(&channel, &app, ip, &cfg, 1).await;
    let Err(NdError::Unsupported(reason)) = session else {
        panic!("{session:?}");
    };
    assert!(reason.contains("ANSWER_ERROR"), "waited it out: {reason}");
}

/// Acknowledges every whole frame until the sender is gone.
fn acknowledge(peer: &UdpSocket) {
    let mut packet = [0; 2048];
    while let Ok((length, sender)) = peer.recv_from(&mut packet) {
        // RTP's 12 bytes, then Cast's flags, frame, packet and last packet.
        let report = (200..=207).contains(&packet[1]);
        let whole = length > 18 && !report && packet[14..16] == packet[16..18];
        if !whole {
            continue;
        }
        let mut feedback = vec![0x8f, 206, 0, 4];
        feedback.extend(RECEIVER_SSRCS[0].to_be_bytes());
        feedback.extend(&packet[8..12]);
        feedback.extend(b"CAST");
        // The frame received, no losses, and the playout delay applied.
        feedback.extend([packet[13], 0, 0, 150]);
        peer.send_to(&feedback, sender).unwrap();
    }
}

/// A receiver that cannot take the sound gets the picture alone, at the
/// smaller size it asks for, until it closes the app.
#[tokio::test(flavor = "multi_thread")]
async fn picture_alone_reaches_the_receiver() {
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = peer.local_addr().unwrap().port();
    peer.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    std::thread::spawn(move || acknowledge(&peer));

    let receiver = TestReceiver::start("mirror-picture", move |offer| {
        let limits = json!({
            "video": {
                "maxDimensions": {"width": 240, "height": 180, "frameRate": "30"},
                "maxBitRate": 5_000_000,
            },
            "audio": {"maxSampleRate": 48_000, "maxChannels": 1, "maxBitRate": 320_000},
        });
        Some(answer(offer, port, limits))
    })
    .await;
    let (channel, app) = mirroring_app(&receiver, "mirror-picture").await;

    let video = pipeline::VideoSource::Test;
    let size = (320, 240);
    let mut cfg = mirror_config(&video, pipeline::AudioSource::Silence, size)
        .await
        .unwrap();
    let (events, mut workers) = start_capture(&cfg, &video, size).await.unwrap();
    let running = workers.pipeline.clone();
    let status = SinkStatus::new();
    let (_stop, mut cancel) = tokio::sync::watch::channel(false);
    let session = mirror_capture(
        &channel,
        &app,
        receiver.address,
        mirror::Playback::Scheduled,
        None,
        &mut cfg,
        events,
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
