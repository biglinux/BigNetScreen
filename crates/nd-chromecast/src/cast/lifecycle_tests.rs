//! The channel against a local TLS peer that answers like a receiver. It
//! checks message order and content, not any physical receiver's firmware.

use super::test_receiver::*;
use super::*;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// Plays one receiver session: LAUNCH, then a STOP for our session whose
/// confirmation is withheld until the sender answers a PING, then the two
/// CLOSEs in order.
async fn stop_scoped_session<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, cycle: usize) {
    let session_id = format!("our-session-{cycle}");
    let transport_id = format!("our-transport-{cycle}");
    let mut stop_request = None;
    let mut confirmed = false;
    let mut app_closed = false;
    loop {
        let message = receive(stream).await;
        let payload: Value =
            serde_json::from_str(message.payload_utf8.as_deref().unwrap()).unwrap();
        match payload["type"].as_str().unwrap() {
            "CONNECT" => assert!(!app_closed),
            "PING" => reply(stream, PLATFORM_DEST, NS_HEARTBEAT, json!({"type":"PONG"})).await,
            "LAUNCH" => {
                assert_eq!(message.namespace, NS_RECEIVER);
                reply(
                    stream,
                    PLATFORM_DEST,
                    NS_RECEIVER,
                    json!({
                        "type":"RECEIVER_STATUS", "requestId":payload["requestId"],
                        "status":{"applications":[{"appId":DEFAULT_MEDIA_RECEIVER,
                            "sessionId":session_id,"transportId":transport_id}]}
                    }),
                )
                .await;
            }
            "STOP" => {
                assert_eq!(message.destination_id, PLATFORM_DEST);
                assert_eq!(payload["sessionId"], session_id);
                assert!(stop_request.is_none());
                stop_request = Some(payload["requestId"].clone());
                // STOP confirmation waits for PONG:
                // disabling heartbeat before STOP would deadlock here.
                reply(stream, PLATFORM_DEST, NS_HEARTBEAT, json!({"type":"PING"})).await;
            }
            "PONG" => {
                assert_eq!(message.namespace, NS_HEARTBEAT);
                let request_id = stop_request.take().expect("unexpected PONG");
                reply(
                    stream,
                    PLATFORM_DEST,
                    NS_RECEIVER,
                    json!({
                        "type":"RECEIVER_STATUS", "requestId":request_id,
                        "status":{"applications":[{"sessionId":"another-senders-session"}]}
                    }),
                )
                .await;
                confirmed = true;
            }
            "CLOSE" => {
                assert!(confirmed, "connection closed before STOP was acknowledged");
                if message.destination_id == transport_id {
                    assert!(!app_closed);
                    app_closed = true;
                } else {
                    assert_eq!(message.destination_id, PLATFORM_DEST);
                    assert!(app_closed, "platform CLOSE preceded app CLOSE");
                    break;
                }
            }
            kind => panic!("unexpected control message: {kind}"),
        }
    }
}

/// Plays one Default Media Receiver session for `load_item`: it checks the
/// order LOAD, SET_VOLUME, PLAY and confirms the volume only when
/// `confirmed_volume` is set.
async fn play_media_item<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    paused: bool,
    confirmed_volume: bool,
) {
    let mut commands = Vec::new();
    let mut stopped = false;
    loop {
        let message = receive(stream).await;
        let payload: Value =
            serde_json::from_str(message.payload_utf8.as_deref().unwrap()).unwrap();
        let kind = payload["type"].as_str().unwrap();
        match kind {
            "CONNECT" => {}
            "PING" => reply(stream, PLATFORM_DEST, NS_HEARTBEAT, json!({"type":"PONG"})).await,
            "LAUNCH" => reply(stream, PLATFORM_DEST, NS_RECEIVER, json!({
                "type":"RECEIVER_STATUS", "requestId":payload["requestId"],
                "status":{"applications":[{"appId":DEFAULT_MEDIA_RECEIVER, "sessionId":"owned", "transportId":"media-transport"}]}
            })).await,
            "LOAD" | "SET_VOLUME" | "PLAY" => {
                assert_eq!(message.namespace, NS_MEDIA);
                assert_eq!(message.destination_id, "media-transport");
                match kind {
                    "LOAD" => {
                        assert!(commands.is_empty());
                        assert_eq!(payload["autoplay"], false);
                        assert_eq!(payload["currentTime"], 12.0);
                        assert_eq!(payload["media"]["contentId"], "https://example.invalid/movie");
                    }
                    "SET_VOLUME" => {
                        assert_eq!(commands, ["LOAD"]);
                        assert_eq!(payload["mediaSessionId"], 7);
                        assert_eq!(payload["volume"], json!({"level":0.25, "muted":true}));
                    }
                    "PLAY" => {
                        assert!(!paused && confirmed_volume);
                        assert_eq!(commands, ["LOAD", "SET_VOLUME"]);
                        assert_eq!(payload["mediaSessionId"], 7);
                    }
                    _ => unreachable!(),
                }
                commands.push(kind.to_string());
                let volume = if kind != "LOAD" && confirmed_volume { json!({"level":0.25,"muted":true}) } else { json!({"level":1.0,"muted":false}) };
                reply(stream, "media-transport", NS_MEDIA, json!({
                    "type":"MEDIA_STATUS", "requestId":payload["requestId"], "status":[{
                        "mediaSessionId":7,"currentTime":12.0,"volume":volume,
                        "playerState":if kind == "PLAY" {"PLAYING"} else {"PAUSED"},
                        "supportedMediaCommands":15,
                        "media":{"contentId":"https://example.invalid/movie","duration":60.0}
                    }]
                })).await;
            }
            "STOP" => {
                assert_eq!(payload["sessionId"], "owned");
                stopped = true;
                reply(stream, PLATFORM_DEST, NS_RECEIVER, json!({"type":"RECEIVER_STATUS", "requestId":payload["requestId"], "status":{"applications":[]}})).await;
            }
            "CLOSE" => {
                assert!(stopped);
                if message.destination_id == PLATFORM_DEST {
                    assert_eq!(commands.len(), if !paused && confirmed_volume { 3 } else { 2 });
                    break;
                }
            }
            other => panic!("unexpected {other}"),
        }
    }
}

#[tokio::test]
async fn heartbeat_lasts_until_scoped_close() {
    let _store = IdentityStore("local-test-receiver");
    let acceptor = tls_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for cycle in 0..20 {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            decline_identity(&mut stream).await;
            stop_scoped_session(&mut stream, cycle).await;
            // The sender closes its socket right after the platform CLOSE,
            // so this close_notify may meet a broken pipe.
            let _ = stream.shutdown().await;
        }
    });
    let client = async {
        for _ in 0..20 {
            let channel =
                CastChannel::connect_to(address.ip(), address.port(), "local-test-receiver")
                    .await
                    .unwrap();
            let application = channel.launch(DEFAULT_MEDIA_RECEIVER).await.unwrap();
            channel.finish_app(&application, Ok(())).await.unwrap();
        }
        server.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(30), client)
        .await
        .unwrap();
}

#[tokio::test]
async fn media_load_applies_settings_before_play() {
    let _store = IdentityStore("local-test-receiver");
    let acceptor = tls_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let cases = [(false, true), (true, true), (false, false)];
    let server = tokio::spawn(async move {
        for (paused, confirmed_volume) in cases {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            decline_identity(&mut stream).await;
            play_media_item(&mut stream, paused, confirmed_volume).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(15), async {
        for (paused, confirmed_volume) in cases {
            let channel =
                CastChannel::connect_to(address.ip(), address.port(), "local-test-receiver")
                    .await
                    .unwrap();
            let app = channel.launch(DEFAULT_MEDIA_RECEIVER).await.unwrap();
            let item = crate::media::MediaItem::url(
                "https://example.invalid/movie".into(),
                "video/mp4".into(),
                "Movie".into(),
                false,
            )
            .unwrap();
            let result = channel
                .load_item(
                    &app,
                    "https://example.invalid/movie",
                    &item,
                    "test",
                    Some(nd_core::media::PlaybackStart {
                        seconds: 12.0,
                        paused,
                        volume: 0.25,
                        muted: true,
                        height: 0,
                    }),
                    None,
                )
                .await;
            assert_eq!(result.is_ok(), confirmed_volume, "{result:?}");
            channel.finish_app(&app, Ok(())).await.unwrap();
        }
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn receiver_keeps_first_proved_key() {
    let _store = IdentityStore("identity-test._googlecast._tcp.local.");
    const A_KEY: &[u8] = include_bytes!("../../tests/fixtures/test-device-a-key.der");
    const A: &[u8] = include_bytes!("../../tests/fixtures/test-device-a.der");
    const B_KEY: &[u8] = include_bytes!("../../tests/fixtures/test-device-b-key.der");
    const B: &[u8] = include_bytes!("../../tests/fixtures/test-device-b.der");
    let acceptor = tls_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // First use, the same device again, A's certificate signed by another
    // key, another device, then no proof at all.
    let server = tokio::spawn(async move {
        for answer in [
            Some((A_KEY, A)),
            Some((A_KEY, A)),
            Some((B_KEY, A)),
            Some((B_KEY, B)),
            None,
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            match answer {
                Some((key, device)) => prove_identity(&mut stream, key, device).await,
                None => decline_identity(&mut stream).await,
            }
            // Drain until the sender hangs up.
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
        }
    });
    let receiver = "identity-test._googlecast._tcp.local.";
    let connect = || CastChannel::connect_to(address.ip(), address.port(), receiver);
    drop(connect().await.expect("a first device is remembered"));
    drop(connect().await.expect("the same device is accepted"));
    let forged = connect()
        .await
        .err()
        .expect("a borrowed certificate must be refused");
    assert!(forged.to_string().contains("does not verify"), "{forged}");
    for refusal in ["another device", "a device that stopped proving"] {
        let err = connect()
            .await
            .err()
            .unwrap_or_else(|| panic!("{refusal} must be refused"));
        assert!(
            err.to_string().ends_with(crate::identity::IDENTITY_CHANGED),
            "{refusal}: {err}"
        );
    }
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
}

/// Silence is not proof of an impostor, and not a proof of identity either.
#[tokio::test]
async fn silent_receiver_is_asked_again() {
    const KEY: &[u8] = include_bytes!("../../tests/fixtures/test-device-a-key.der");
    const DEVICE: &[u8] = include_bytes!("../../tests/fixtures/test-device-a.der");
    let _store = IdentityStore("silent-receiver");
    let _other = IdentityStore("silent-stranger");
    let acceptor = tls_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for proves in [true, false, false, true] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(socket).await.unwrap();
            if proves {
                prove_identity(&mut stream, KEY, DEVICE).await;
            }
            let _ = stream.read_to_end(&mut Vec::new()).await;
        }
    });
    let connect = |receiver| CastChannel::connect_to(address.ip(), address.port(), receiver);
    drop(connect("silent-receiver").await.unwrap());
    let error = connect("silent-receiver").await.err().unwrap().to_string();
    assert!(error.ends_with(identity::IDENTITY_UNANSWERED), "{error}");
    assert!(!identity::refused_for_identity(&error), "{error}");
    drop(
        connect("silent-stranger")
            .await
            .expect("nothing to compare"),
    );
    drop(connect("silent-receiver").await.expect("answers again"));
    server.await.unwrap();
}
