use super::session::Share;
use super::*;
use nd_chromecast::media::MediaSession;
use nd_core::media::{MediaKind, PlaybackStart, TrackChoice};
use nd_core::sink::{SinkInfo, SinkKind, SinkState};

/// The smallest thing that satisfies `Sink`. `nd_core::dummy` keeps its own
/// private, and the tests here ask it its name and what it is doing.
struct TestSink(String, SinkState, SinkKind);

#[async_trait::async_trait]
impl Sink for TestSink {
    fn info(&self) -> SinkInfo {
        SinkInfo {
            id: self.0.clone(),
            display_name: self.0.clone(),
            kind: self.2,
            address: None,
        }
    }
    fn state(&self) -> SinkState {
        self.1
    }
    async fn start_stream(&self, _: nd_core::capture::CaptureSource) -> nd_core::Result<()> {
        Ok(())
    }
    async fn stop_stream(&self) -> nd_core::Result<()> {
        Ok(())
    }
}

pub(super) fn sink(id: &str) -> Arc<dyn Sink> {
    sink_of(id, SinkKind::Dummy)
}

pub(super) fn sink_of(id: &str, kind: SinkKind) -> Arc<dyn Sink> {
    Arc::new(TestSink(id.to_string(), SinkState::Disconnected, kind))
}

pub(super) fn streaming_sink(id: &str) -> Arc<dyn Sink> {
    Arc::new(TestSink(
        id.to_string(),
        SinkState::Streaming,
        SinkKind::Dummy,
    ))
}

pub(super) fn engine() -> Engine {
    let (tx, _rx) = watch::channel(Snapshot::initial(Settings::default()));
    Engine::new(tx, Settings::default(), mpsc::channel(1).0)
}

/// A cast to `sink`. What is returned hears its Stop.
pub(super) fn casting(engine: &mut Engine, sink: Arc<dyn Sink>) -> watch::Receiver<bool> {
    let (cancel, cancelled) = watch::channel(false);
    let source = SourceType::Monitor;
    engine.start_session(sink, Share::Screen { source, cancel });
    cancelled
}

pub(super) fn photo() -> MediaItem {
    MediaItem::File(MediaFile {
        path: "/nonexistent/photo.png".into(),
        kind: MediaKind::Photo,
        content_type: "image/png",
        native: true,
        size: 0,
        tracks: TrackChoice::default(),
        text_subtitle: false,
        remux: None,
    })
}

/// A photo that `sink`, where nothing listens, is to fetch.
pub(super) fn sending(engine: &mut Engine, sink: Arc<dyn Sink>, owner: Option<MediaOwner>) {
    let nowhere = "127.0.0.1:9".parse().unwrap();
    let identity = sink.info().id;
    let session =
        MediaSession::start(nowhere, identity, vec![photo()], 0, "test".into(), None).unwrap();
    engine.start_session(sink, Share::Files { session, owner });
}

pub(super) fn start() -> PlaybackStart {
    PlaybackStart {
        seconds: 0.0,
        paused: false,
        volume: 1.0,
        muted: false,
        height: 0,
    }
}

#[test]
fn running_session_outranks_receiver_count() {
    let mut engine = engine();
    engine.settings.auto_discovery = true;
    engine.searching = false;
    engine.refresh_status();
    assert!(engine.status.is(StatusKind::Empty));

    engine.registry.insert("a".into(), sink("a"));
    engine.refresh_status();
    assert_eq!(engine.status, Status::found(1));

    // Chosen but not yet on the wall. Saying "streaming" here would
    // announce a picture no receiver has fetched a byte of.
    casting(&mut engine, sink("a"));
    engine.refresh_status();
    assert!(engine.status.is(StatusKind::Connecting));

    casting(&mut engine, streaming_sink("a"));
    engine.refresh_status();
    assert!(engine.status.is(StatusKind::Streaming));
}

#[test]
fn discovery_off_is_reported() {
    let mut engine = engine();
    engine.settings.auto_discovery = false;
    engine.searching = false;
    engine.refresh_status();
    assert!(engine.status.is(StatusKind::DiscoveryOff));
}

#[test]
fn failure_persists_until_user_action() {
    let mut engine = engine();
    casting(&mut engine, sink("a"));
    engine.event(Event::CastFinished(Outcome::failed(
        "audio unavailable".into(),
    )));
    engine.refresh_status();
    engine.discovery_event(DiscoveryEvent::Added(sink("b")));
    engine.event(Event::SearchTimedOut(engine.generation));
    assert_eq!(engine.status, Status::error("audio unavailable".into()));
    engine.stop_everything();
    assert_eq!(engine.status, Status::found(1));
}

#[test]
fn stopping_persists_until_cast_finishes() {
    let mut engine = engine();
    casting(&mut engine, streaming_sink("a"));
    engine.stop_everything();
    engine.refresh_status();
    engine.discovery_event(DiscoveryEvent::Added(sink("b")));
    assert!(engine.status.is(StatusKind::Stopping));
    engine.event(Event::CastFinished(Outcome::ok()));
    assert_eq!(engine.status, Status::found(1));
    assert!(engine.running.is_none());
}

#[tokio::test]
async fn only_the_owner_ends_a_player() {
    let mut engine = engine();
    let owner = MediaOwner {
        id: "session".into(),
        sender: ":1.10".into(),
        receiver: "a".into(),
    };
    sending(&mut engine, sink("a"), Some(owner));
    engine.command(Command::PlayerGone(":1.11".into())).await;
    assert!(!engine.status.is(StatusKind::Stopping));
    assert!(engine.last_client_activity.is_none());
    engine.command(Command::PlayerGone(":1.10".into())).await;
    assert!(engine.status.is(StatusKind::Stopping));
}

#[tokio::test]
async fn calls_extend_the_service() {
    let mut engine = engine();
    engine.command(Command::Stop).await;
    assert!(engine.last_client_activity.is_some());
    let mut calls = Vec::new();
    for reading in [1, 2] {
        let (reply, mut stops) = oneshot::channel();
        engine.command(Command::StartReading(reply)).await;
        calls.push(stops.try_recv().unwrap());
        engine.publish();
        assert_eq!(engine.snapshots.borrow().reading, reading);
    }
    for call in &calls {
        assert!(!call.has_changed().unwrap(), "the Stop before it");
    }
    engine.command(Command::Stop).await;
    // Files read across a Stop are refused, even when they were ready
    // before the engine came to it.
    let (reply, mut later) = oneshot::channel();
    engine.command(Command::StartReading(reply)).await;
    for (stops, stopped) in [(calls.remove(0), true), (later.try_recv().unwrap(), false)] {
        let (reply, mut started) = oneshot::channel();
        let player = Command::StartPlayer {
            sender: ":1.10".into(),
            target: "nobody".into(),
            files: Vec::new(),
            start: start(),
            stops: Some(stops.clone()),
            reply,
        };
        engine.command(player).await;
        let why = started.try_recv().unwrap().unwrap_err();
        assert_eq!(
            Refusal::of(&why) == Some(Refusal::StoppedReading),
            stopped,
            "{why}"
        );
        let (reply, mut sent) = oneshot::channel();
        let files = Command::SendMedia {
            target: "nobody".into(),
            files: Vec::new(),
            stops,
            reply,
        };
        engine.command(files).await;
        let why = sent.try_recv().unwrap().unwrap_err();
        assert_eq!(
            Refusal::of(&why) == Some(Refusal::StoppedReading),
            stopped,
            "{why}"
        );
    }
    engine.command(Command::EndReading).await;
    for reading in [1, 0] {
        engine.command(Command::EndReading).await;
        engine.publish();
        assert_eq!(engine.snapshots.borrow().reading, reading);
    }
}

/// Uses the settings file of the HOME it runs in.
#[tokio::test]
#[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and an isolated HOME"]
async fn settings_saved_by_others_are_kept() {
    assert_eq!(std::env::var("BNS_TEST_PRIVATE_BUS").as_deref(), Ok("1"));
    let path = settings::path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut engine = engine();
    std::fs::write(&path, "fps = 24\n").unwrap();
    engine.set_auto_discovery(false).await.unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("fps = 24\n") && text.contains("auto_discovery = false\n"));

    std::fs::write(&path, "fps = 50\n").unwrap();
    let (reply, mut reloaded) = oneshot::channel();
    engine.command(Command::ReloadSettings(reply)).await;
    reloaded.try_recv().unwrap().unwrap();
    assert_eq!(engine.settings.fps, 50);
    std::fs::remove_file(&path).unwrap();
}

/// The defaults send sound, which the person may have turned off. In a
/// process of its own: the settings are read once for all its tests.
#[tokio::test]
async fn unread_settings_refuse_a_share() {
    const CHILD: &str = "BNS_TEST_UNREAD_SETTINGS";
    if std::env::var_os(CHILD).is_none() {
        let home = std::env::temp_dir().join(format!("bns-unread-{}", std::process::id()));
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "engine::tests::unread_settings_refuse_a_share"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", &home)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(said.contains("1 passed"), "{said}");
        return;
    }
    std::fs::create_dir_all(settings::path().unwrap()).unwrap();
    let mut engine = engine();
    engine
        .registry
        .insert("tv".into(), sink_of("tv", SinkKind::Chromecast));
    let requester = Requester::Other;
    let cast = engine.begin_cast("tv".into(), SourceType::Monitor, None, requester, vec![]);
    let files = engine.send_media("tv", Vec::new(), None);
    for refused in [cast, files] {
        let why = refused.unwrap_err();
        assert_eq!(
            Refusal::of(&why),
            Some(Refusal::SettingsUnreadable),
            "{why}"
        );
    }
    assert!(engine.running.is_none());
}

#[test]
fn an_older_session_measures_nothing() {
    let mut engine = engine();
    casting(&mut engine, streaming_sink("a"));
    let measured = |engine: &Engine| engine.running.as_ref().unwrap().measured;
    engine.event(Event::LinkMeasured(engine.sessions - 1, None));
    assert_eq!(measured(&engine), None);
    engine.event(Event::LinkMeasured(engine.sessions, None));
    assert_eq!(measured(&engine), Some(None));
}

#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_session_cleanup() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut engine = engine();
    let mut cancelled = casting(&mut engine, streaming_sink("test"));
    let (events, mut incoming) = mpsc::channel(1);
    let finished = AtomicBool::new(false);
    tokio::join!(
        async {
            engine.finish_shutdown(&mut incoming).await;
            assert!(
                finished.load(Ordering::SeqCst),
                "engine left before protocol cleanup"
            );
            assert!(engine.running.is_none());
        },
        async {
            cancelled.changed().await.unwrap();
            assert!(*cancelled.borrow());
            tokio::time::sleep(Duration::from_secs(2)).await;
            finished.store(true, Ordering::SeqCst);
            let ended = events.send(Event::CastFinished(Outcome::ok())).await;
            assert!(ended.is_ok());
        }
    );
}

/// The store of identities is the one of the data folder it runs in, so it runs
/// in a process of its own.
#[tokio::test]
async fn a_forgotten_identity_leaves_no_refusal() {
    const CHILD: &str = "BNS_TEST_FORGET_IDENTITY";
    if std::env::var_os(CHILD).is_none() {
        let home = std::env::temp_dir().join(format!("bns-forget-{}", std::process::id()));
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "engine::tests::a_forgotten_identity_leaves_no_refusal",
            ])
            .env(CHILD, "1")
            .env("XDG_DATA_HOME", &home)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&home).unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(said.contains("1 passed"), "{said}");
        return;
    }
    use nd_chromecast::identity::check_and_remember;
    check_and_remember("tv", Some(b"old-device")).unwrap();
    let refusal = check_and_remember("tv", Some(b"new-device")).unwrap_err();
    let mut engine = engine();
    engine.discovery_event(DiscoveryEvent::Added(sink("tv")));
    engine.refused = Some(("tv".into(), refusal.to_string()));
    engine.status = Status::error(refusal.to_string());

    let (reply, mut forgotten) = oneshot::channel();
    let forget = Command::ForgetIdentity("tv".into(), reply);
    engine.command(forget).await;
    forgotten.try_recv().unwrap().unwrap();
    engine.publish();
    let published = engine.snapshots.borrow();
    assert_eq!(published.receivers[0].state, "disconnected");
    assert_eq!(published.status, Status::found(1));
    check_and_remember("tv", Some(b"new-device")).unwrap();
}
