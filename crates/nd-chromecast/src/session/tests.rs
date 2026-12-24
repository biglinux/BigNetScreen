use super::*;
use crate::cast::test_receiver::TestReceiver;
use serde_json::json;

/// Writes a film in a folder of the test's own, its picture `seconds` long
/// and its sound `sound_seconds`, or without a sound track for zero.
pub(crate) fn test_film(test: &str, seconds: u32, sound_seconds: u32) -> std::path::PathBuf {
    pipeline::init().unwrap();
    let folder = crate::identity::test_store(test);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("film.mkv");
    let sound = match sound_seconds {
        0 => String::new(),
        _ => format!(
            "audiotestsrc num-buffers={} ! audio/x-raw,rate=48000 ! vorbisenc ! mux.",
            sound_seconds * 48_000 / 1024
        ),
    };
    let writer = gst::parse::launch(&format!(
        "matroskamux name=mux ! filesink location=\"{}\" \
         videotestsrc num-buffers={} ! video/x-raw,width=320,height=240,framerate=30/1 \
         ! vp8enc deadline=1 ! mux. {sound}",
        path.display(),
        seconds * 30,
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    let guard = PipelineGuard::new(writer.clone());
    writer.set_state(gst::State::Playing).unwrap();
    writer
        .bus()
        .unwrap()
        .timed_pop_filtered(gst::ClockTime::from_seconds(20), &[gst::MessageType::Eos])
        .expect("the film is written");
    drop(guard);
    path
}

/// Opens the stream the receiver was told to LOAD.
async fn open_stream(receiver: &TestReceiver) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    receiver.asked("LOAD", 1).await;
    let url = receiver.heard()[0]["media"]["contentId"]
        .as_str()
        .unwrap()
        .to_string();
    let (authority, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let mut stream = tokio::net::TcpStream::connect(authority).await.unwrap();
    stream
        .write_all(format!("GET /{path} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    stream
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_interrupts_a_silent_receiver() {
    use tokio::io::AsyncReadExt;
    pipeline::init().unwrap();
    let receiver = TestReceiver::start("http-silent", |asked| {
        (asked["type"] == "LOAD").then(|| json!({"type": "MEDIA_STATUS", "status": []}))
    })
    .await;
    let (channel, app) = receiver.open(DEFAULT_MEDIA_RECEIVER).await;
    let server = StreamServer::bind(receiver.address.ip(), CAST_MEDIA)
        .await
        .unwrap();
    let cfg = stream_config((320, 240), pipeline::AudioSource::Silence)
        .await
        .unwrap();
    let mut stream = TsPipeline::build(&cfg, &pipeline::VideoSource::Test).unwrap();
    let mut drain = BufferDrain::new();
    let status = SinkStatus::new();
    let (handle, cancelled) = cancellation();
    let session = serve_receiver(
        &channel,
        &app,
        &server,
        &mut stream,
        Some(&mut drain),
        &status,
        cancelled,
    );
    let viewer = async {
        let mut watching = open_stream(&receiver).await;
        let mut chunk = vec![0; 64 * 1024];
        let reading = async { while watching.read(&mut chunk).await.unwrap() > 0 {} };
        tokio::select! {
            () = reading => panic!("the stream ended"),
            () = receiver.asked("GET_STATUS", 1) => {}
        }
        handle.stop();
    };
    let ended = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(session, viewer).0
    })
    .await;
    assert!(matches!(ended, Ok(Ok(Held::Ours))), "{ended:?}");
}

#[tokio::test]
async fn unfetched_stream_ends_the_session() {
    pipeline::init().unwrap();
    let identity = "http-unfetched";
    let receiver = TestReceiver::start(identity, |_| Some(json!({"type": "MEDIA_STATUS"}))).await;
    let ip = receiver.address.ip();
    let (channel, app) = receiver.open(DEFAULT_MEDIA_RECEIVER).await;
    let server = StreamServer::bind(ip, CAST_MEDIA).await.unwrap();
    let cfg = StreamConfig {
        encoder: pipeline::H264Encoder::X264,
        ..Default::default()
    };
    let mut stream = TsPipeline::build(&cfg, &pipeline::VideoSource::Test).unwrap();
    let status = SinkStatus::new();
    let (_handle, cancelled) = cancellation();
    let session = serve_receiver(
        &channel,
        &app,
        &server,
        &mut stream,
        None,
        &status,
        cancelled,
    );
    let waiting = async {
        receiver.asked("LOAD", 1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        tokio::time::pause();
        tokio::time::advance(FIRST_CLIENT_TIMEOUT).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    let ended = tokio::select! {
        ended = session => ended,
        () = waiting => panic!("still waiting for a receiver that fetches nothing"),
    };
    let err = ended.unwrap_err().to_string();
    assert!(err.contains("did not fetch"), "{err}");
}

/// Watches a film to its end and says it is over for `reason`: the state
/// of `control` along the way, and whether the receiver was stopped before.
async fn watch_film(
    receiver: &TestReceiver,
    control: &FilePlaybackControl,
    reason: &str,
) -> (nd_core::media::PlaybackState, bool) {
    use tokio::io::AsyncReadExt;
    let mut stream = open_stream(receiver).await;
    let mut chunk = vec![0; 64 * 1024];
    let mut controls = nd_core::media::PlaybackState::default();
    while stream.read(&mut chunk).await.unwrap() > 0 {
        let now = control.state();
        if now.can_pause && now.seconds > 1.0 {
            controls = now;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let stopped_early = receiver.heard().iter().any(|asked| asked["type"] == "STOP");
    receiver.say(
        NS_MEDIA,
        json!({"type": "MEDIA_STATUS", "status": [{
            "mediaSessionId": 1, "playerState": "IDLE", "idleReason": reason,
        }]}),
    );
    (controls, stopped_early)
}

fn film_source(
    film: &std::path::Path,
    control: &FilePlaybackControl,
    start: Option<nd_core::media::PlaybackStart>,
) -> CaptureSource {
    use nd_core::media::{MediaKind, MediaSource, TrackChoice};
    let playback = MediaPlayback {
        control: Some(control.clone()),
        start,
        source: MediaSource::File(film.to_path_buf()),
        kind: MediaKind::Video,
        title: "film".into(),
        tracks: TrackChoice::default(),
    };
    CaptureSource::media_file(playback, (320, 240))
}

/// The person may pause a resumed film before the receiver fetches it.
#[tokio::test(flavor = "multi_thread")]
async fn early_pause_holds_the_stream() {
    pause_before_the_fetch("http-early", false).await;
}

/// Some receivers may say that they play before they fetch anything.
#[tokio::test(flavor = "multi_thread")]
async fn early_playing_lets_the_pause_in() {
    pause_before_the_fetch("http-eager", true).await;
}

fn from_its_first_second() -> nd_core::media::PlaybackStart {
    nd_core::media::PlaybackStart {
        seconds: 1.0,
        paused: false,
        volume: 1.0,
        muted: false,
        height: 0,
    }
}

fn says_it_plays(receiver: &TestReceiver) {
    receiver.say(
        NS_MEDIA,
        json!({"type": "MEDIA_STATUS", "status": [{"playerState": "PLAYING"}]}),
    );
}

async fn pause_before_the_fetch(identity: &'static str, says_so_first: bool) {
    use nd_core::media::MediaCommand;
    let film = test_film(&format!("{identity}-film"), 6, 6);
    let receiver = TestReceiver::start(identity, |_| Some(json!({"type": "MEDIA_STATUS"}))).await;
    let control = FilePlaybackControl::default();
    let source = film_source(&film, &control, Some(from_its_first_second()));
    let status = SinkStatus::new();
    let (handle, cancelled) = cancellation();
    let (ip, port) = (receiver.address.ip(), receiver.address.port());
    let session = run(ip, port, identity, source, &status, cancelled);
    let person = async {
        receiver.asked("LOAD", 1).await;
        // Playing it now would play its opening to nobody.
        control.command(&MediaCommand::SetPaused(false)).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let waiting = control.state();
        assert_eq!((waiting.seconds, waiting.paused), (1.0, false));
        control.command(&MediaCommand::TogglePause).unwrap();
        if says_so_first {
            says_it_plays(&receiver);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let mut stream = open_stream(&receiver).await;
        let mut shown = tokio::io::sink();
        let watching = tokio::io::copy(&mut stream, &mut shown);
        let holding = async {
            while status.state() != SinkState::Streaming {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if !says_so_first {
                says_it_plays(&receiver);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            let held = control.state();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let later = control.state();
            handle.stop();
            (held, later)
        };
        tokio::join!(watching, holding).1
    };
    let (outcome, (held, later)) = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(session, person)
    })
    .await
    .unwrap();
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    outcome.unwrap();
    assert!(later.paused);
    assert_eq!(held.seconds, later.seconds, "the film went on");
}

/// The whole fallback with a file, up to what the receiver says while it
/// plays out the end: the control, its state along the way, whether the
/// receiver was stopped before that, and how many times in all.
async fn film_over_http(
    identity: &'static str,
    reason: &str,
) -> (
    FilePlaybackControl,
    nd_core::media::PlaybackState,
    bool,
    usize,
) {
    let film = test_film(&format!("{identity}-film"), 3, 3);
    let receiver = TestReceiver::start(identity, |_| {
        Some(json!({"type": "MEDIA_STATUS", "status": [{
            "mediaSessionId": 1, "playerState": "PLAYING", "currentTime": 0.0,
        }]}))
    })
    .await;
    let control = FilePlaybackControl::default();
    let source = film_source(&film, &control, None);
    let status = SinkStatus::new();
    let (_handle, cancelled) = cancellation();
    let session = run(
        receiver.address.ip(),
        receiver.address.port(),
        identity,
        source,
        &status,
        cancelled,
    );
    let (outcome, (controls, stopped_early)) =
        tokio::time::timeout(Duration::from_secs(40), async {
            tokio::join!(session, watch_film(&receiver, &control, reason))
        })
        .await
        .unwrap();
    std::fs::remove_dir_all(film.parent().unwrap()).unwrap();
    outcome.unwrap();
    let heard = receiver.heard();
    let stops = heard.iter().filter(|m| m["type"] == "STOP").count();
    (control, controls, stopped_early, stops)
}

#[tokio::test(flavor = "multi_thread")]
async fn file_keeps_sound_controls_and_end() {
    let (control, controls, stopped_early, stops) = film_over_http("http-film", "FINISHED").await;
    assert!(controls.can_seek, "{controls:?}");
    assert_eq!(controls.volume, Some(1.0), "the file's own sound");
    assert!(!stopped_early, "the last seconds are still on the receiver");
    assert_eq!(stops, 1);
    assert!(control.played_to_end());
    assert!(!control.keeps_timeline(), "a seek starts the file again");
}

/// The next file must not go over what the other person put on.
#[tokio::test(flavor = "multi_thread")]
async fn replaced_film_ends_there() {
    let (control, _, _, stops) = film_over_http("http-replaced", "INTERRUPTED").await;
    assert_eq!(stops, 0);
    assert!(!control.played_to_end());
}

#[tokio::test]
async fn stop_ends_a_connection_attempt() {
    // It takes the connection and never speaks.
    let mute = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = mute.local_addr().unwrap();
    let (ip, port) = (address.ip(), address.port());
    let video = pipeline::VideoSource::Test;
    let status = SinkStatus::new();
    // A computer without a sound server runs this too.
    let previous = nd_core::settings::current();
    nd_core::settings::set_in_memory(&nd_core::settings::Settings {
        system_audio: false,
        microphone: false,
        ..previous.clone()
    });
    for mirroring in [true, false] {
        let (handle, cancelled) = cancellation();
        let session = async {
            let (video, size) = (video.clone(), (320, 240));
            if mirroring {
                crate::mirror_session::run(ip, port, "mute", video, None, size, &status, cancelled)
                    .await
            } else {
                run_with_video(ip, port, "mute", video, None, size, &status, cancelled).await
            }
        };
        let person = async {
            let _held = mute.accept().await.unwrap();
            handle.stop();
            // Less than the connection's own limit.
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        tokio::select! {
            ended = session => ended.unwrap(),
            () = person => panic!("still connecting, mirroring: {mirroring}"),
        }
    }
    nd_core::settings::set_in_memory(&previous);
}

#[test]
fn load_failure_is_an_error() {
    let event = CastEvent {
        source_id: "transport-test".into(),
        namespace: NS_MEDIA.to_string(),
        payload: json!({"type": "LOAD_FAILED", "reason": "MEDIA_UNSUPPORTED"}),
    };
    let app = LaunchedApp {
        transport_id: "transport-test".into(),
        session_id: "session".into(),
    };
    let mut media = LoadedStream {
        url: "http://192.0.2.1/stream".into(),
        session_id: None,
        plays: false,
    };
    let outcome = receiver_event(Some(event), &app, &mut media, None);
    let err = outcome.expect("it ends the session").unwrap_err();
    assert!(err.to_string().contains("MEDIA_UNSUPPORTED"), "{err}");
}

#[test]
fn only_our_app_ends_the_session() {
    let app = LaunchedApp {
        transport_id: "ours".into(),
        session_id: "session".into(),
    };
    let failed = |source: &str, namespace: &str| CastEvent {
        source_id: source.into(),
        namespace: namespace.into(),
        payload: json!({"type": "MEDIA_STATUS", "status": [{
            "playerState": "IDLE", "idleReason": "ERROR",
        }]}),
    };
    let mut media = LoadedStream {
        url: "http://192.0.2.1/stream".into(),
        session_id: Some(7),
        plays: false,
    };
    let outcome = receiver_event(Some(failed("ours", NS_MEDIA)), &app, &mut media, None);
    assert!(matches!(outcome, Some(Err(_))), "{outcome:?}");
    let mut other_item = failed("ours", NS_MEDIA);
    other_item.payload["status"][0]["mediaSessionId"] = json!(8);
    for event in [
        other_item,
        failed("another", NS_MEDIA),
        failed("ours", "urn:x-cast:other"),
    ] {
        assert!(receiver_event(Some(event), &app, &mut media, None).is_none());
    }
    assert!(matches!(
        receiver_event(None, &app, &mut media, None),
        Some(Err(_))
    ));
    let mut replaced = failed("ours", NS_MEDIA);
    replaced.payload["status"][0]["mediaSessionId"] = json!(7);
    replaced.payload["status"][0]["idleReason"] = json!("INTERRUPTED");
    let outcome = receiver_event(Some(replaced), &app, &mut media, None);
    assert!(matches!(outcome, Some(Ok(Held::Another))), "{outcome:?}");
}

#[test]
fn dropped_stream_ends_the_session() {
    let media = |session_id| LoadedStream {
        url: "http://192.0.2.1/stream".into(),
        session_id,
        plays: false,
    };
    let idle = |reason: &str| {
        json!({"type": "MEDIA_STATUS", "status": [{
            "mediaSessionId": 7, "playerState": "IDLE", "idleReason": reason,
        }]})
    };
    let mut ours = media(Some(7));
    assert!(matches!(
        ours.dropped(&idle("CANCELLED")),
        Some(Ok(Held::Ours))
    ));
    let replaced = ours.dropped(&idle("INTERRUPTED"));
    assert!(matches!(replaced, Some(Ok(Held::Another))));
    assert!(matches!(ours.dropped(&idle("ERROR")), Some(Err(_))));
    assert!(ours.dropped(&idle("FINISHED")).is_none());
    // It plays, whatever its last item ended of.
    let mut playing = idle("ERROR");
    playing["status"][0]["playerState"] = json!("PLAYING");
    assert!(ours.dropped(&playing).is_none());
    // Another sender's failure, and one of a stream not named yet.
    assert!(media(Some(8)).dropped(&idle("ERROR")).is_none());
    assert!(matches!(media(None).dropped(&idle("ERROR")), Some(Err(_))));
    // What our own LOAD replaced.
    for mut other in [media(Some(8)), media(None)] {
        assert!(other.dropped(&idle("INTERRUPTED")).is_none());
    }
    // A receiver that names the session only once it plays.
    let mut late = media(None);
    let playing = |url: &str, id: i64| {
        json!({"type": "MEDIA_STATUS", "status": [{
            "mediaSessionId": id, "playerState": "PLAYING", "media": {"contentId": url},
        }]})
    };
    assert!(late.dropped(&playing("http://192.0.2.9/film", 6)).is_none());
    assert!(
        late.dropped(&playing("http://192.0.2.1/stream", 7))
            .is_none()
    );
    let mut other_url = playing("http://192.0.2.9/film", 6);
    other_url["status"][0]["playerState"] = json!("IDLE");
    other_url["status"][0]["idleReason"] = json!("ERROR");
    assert!(media(None).dropped(&other_url).is_none());
    let replaced = late.dropped(&idle("INTERRUPTED"));
    assert!(matches!(replaced, Some(Ok(Held::Another))));
}

#[test]
fn ordinary_media_messages_pass() {
    for payload in [
        json!({"type": "MEDIA_STATUS", "status": [{"playerState": "PLAYING"}]}),
        // To a change of rate whose answer nobody awaits any more.
        json!({"type": "INVALID_REQUEST", "requestId": 9, "reason": "INVALID_COMMAND"}),
    ] {
        let event = CastEvent {
            source_id: "transport-test".into(),
            namespace: NS_MEDIA.to_string(),
            payload,
        };
        assert!(media_error(&event).is_none(), "{:?}", event.payload);
    }
}

#[test]
fn cancellation_signals_the_session() {
    let (handle, mut rx) = cancellation();
    assert!(!*rx.borrow());
    handle.stop();
    assert!(*rx.borrow_and_update());
}

#[test]
fn content_type_matches_the_muxer() {
    // The pipeline uses mpegtsmux; LOAD must announce the same container,
    // or the Default Media Receiver refuses the media.
    let cfg = StreamConfig::default();
    let desc = pipeline::ts_http_pipeline_description(
        &cfg,
        &pipeline::VideoSource::Test,
        nd_core::pipeline::VideoTarget::Exact((cfg.width, cfg.height)),
        None,
    );
    assert!(desc.contains("mpegtsmux"), "{desc}");
    assert_eq!(CAST_MEDIA.content_type, "video/mp2t");
}
