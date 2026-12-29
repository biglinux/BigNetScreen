use super::*;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

use nd_core::settings::Settings;

#[test]
fn screen_named_by_window_only() {
    assert!(check_screen_request(Requester::Window, Some("DP-1")).is_ok());
    assert!(check_screen_request(Requester::Window, None).is_ok());
    assert!(check_screen_request(Requester::Other, None).is_ok());
    assert_eq!(
        check_screen_request(Requester::Other, Some("DP-1")),
        Err(Refusal::ScreenNeedsWindow)
    );
}

/// Bounds from the D-Bus contract: an absolute seek is a finite position
/// from the start, a volume a finite level from 0 to 1.
#[test]
fn media_arguments_bounded() {
    let cases = [
        ("seek-to", 0.0, Some(MediaCommand::SeekTo(0.0))),
        ("seek-to", 90.5, Some(MediaCommand::SeekTo(90.5))),
        ("seek-to", -1.0, None),
        ("seek-to", f64::NAN, None),
        ("seek-to", f64::INFINITY, None),
        ("volume", 0.0, Some(MediaCommand::SetVolume(0.0))),
        ("volume", 1.0, Some(MediaCommand::SetVolume(1.0))),
        ("volume", 0.4, Some(MediaCommand::SetVolume(0.4))),
        ("volume", -0.1, None),
        ("volume", 1.1, None),
        ("volume", f64::NAN, None),
        ("volume", f64::NEG_INFINITY, None),
        ("seek", -10.0, Some(MediaCommand::SeekRelative(-10.0))),
        ("seek", f64::NAN, None),
        ("seek", f64::INFINITY, None),
        ("pause", f64::NAN, Some(MediaCommand::SetPaused(true))),
        ("play", 0.0, Some(MediaCommand::SetPaused(false))),
        ("mute", 0.0, Some(MediaCommand::SetMute(true))),
        ("unmute", 0.0, Some(MediaCommand::SetMute(false))),
        ("toggle-pause", 0.0, Some(MediaCommand::TogglePause)),
        ("next", 0.0, Some(MediaCommand::Next)),
        ("rewind", 0.0, None),
    ];
    for (command, argument, expected) in cases {
        assert_eq!(
            media_command(command, argument, "").ok(),
            expected,
            "{command} {argument}"
        );
    }
    assert_eq!(
        media_command("remove", 0.0, "/music/a.mp3").ok(),
        Some(MediaCommand::Remove("/music/a.mp3".into()))
    );
}

#[tokio::test]
async fn unusable_file_lists_refused() {
    for count in [0, nd_core::media::MAX_FILES + 1] {
        let refused = inspect_media(vec!["/nonexistent.mp3".into(); count]).await;
        assert!(
            refused.is_err_and(|err| err.to_string().contains("select between")),
            "{count}"
        );
    }
    let missing = inspect_media(vec!["/nonexistent.mp3".into()]).await;
    assert!(missing.is_err_and(|err| err.to_string().contains("/nonexistent.mp3")));
}

#[tokio::test]
async fn subtitle_files_checked_before_reading() {
    let folder = std::env::temp_dir().join(format!("bns-subtitles-{}", std::process::id()));
    std::fs::create_dir_all(folder.join("folder.srt")).unwrap();
    for (name, size) in [
        ("at-the-limit.srt", MAX_SUBTITLE_BYTES),
        ("over.srt", MAX_SUBTITLE_BYTES + 1),
        ("letter.txt", 10),
    ] {
        let file = std::fs::File::create(folder.join(name)).unwrap();
        file.set_len(size).unwrap();
    }
    for (path, why) in [
        ("relative.srt".into(), "not an absolute path"),
        (folder.join("letter.txt"), "not a subtitle file"),
        (folder.join("folder.srt"), "not a regular file"),
        (folder.join("over.srt"), "too large"),
    ] {
        let refused = subtitle_path(path.display().to_string()).await;
        assert!(
            refused.is_err_and(|err| err.to_string().contains(why)),
            "{why}"
        );
    }
    let accepted = folder.join("at-the-limit.srt");
    assert_eq!(
        subtitle_path(accepted.display().to_string()).await.unwrap(),
        accepted
    );
    std::fs::remove_dir_all(folder).unwrap();
}

fn idle_snapshot() -> engine::Snapshot {
    engine::Snapshot::initial(Settings::default())
}

#[tokio::test(start_paused = true)]
async fn idle_service_exits_despite_receivers() {
    // Receivers appear and vanish the whole time a machine is idle; a
    // deadline restarted by every change would never expire.
    let (tx, rx) = watch::channel(idle_snapshot());
    let churn = tokio::spawn(async move {
        for n in 0..50u32 {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let mut snapshot = idle_snapshot();
            snapshot.status = crate::wire::Status::found(n % 3);
            if tx.send(snapshot).is_err() {
                return;
            }
        }
    });
    tokio::time::timeout(
        Duration::from_secs(30),
        idle_after(rx, Duration::from_secs(10)),
    )
    .await
    .expect("an idle service must leave while discovery churns");
    churn.abort();
}

#[tokio::test(start_paused = true)]
async fn running_session_keeps_service_alive() {
    let mut casting = idle_snapshot();
    casting.session.id = "receiver".into();
    // Files a receiver fetches itself have no stream of this computer.
    let mut playing = idle_snapshot();
    playing.media.active = true;
    for busy in [casting, playing] {
        let (tx, rx) = watch::channel(idle_snapshot());
        tx.send(busy).unwrap();
        let leaving = idle_after(rx, Duration::from_secs(10));
        let result = tokio::time::timeout(Duration::from_secs(30), leaving).await;
        assert!(result.is_err(), "a live session must hold the service open");
    }
}

#[tokio::test(start_paused = true)]
async fn files_being_read_hold_the_service() {
    let mut reading = idle_snapshot();
    reading.reading = 1;
    reading.restart_requested = true;
    let (tx, rx) = watch::channel(reading);
    let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(180)));
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(!waiting.is_finished());
    tx.send_modify(|state| state.reading = 0);
    tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("nothing is left to read")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn open_client_keeps_discovery_alive() {
    let (tx, rx) = watch::channel(idle_snapshot());
    let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(10)));
    tokio::task::yield_now().await;
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(8)).await;
        tx.send_modify(|state| state.last_client_activity = Some(tokio::time::Instant::now()));
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
    }
    tokio::time::advance(Duration::from_secs(11)).await;
    waiting.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restart_request_exits_idle_service() {
    let (tx, rx) = watch::channel(idle_snapshot());
    let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(180)));
    tokio::time::advance(Duration::from_secs(5)).await;
    tx.send_modify(|state| state.restart_requested = true);
    tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("an idle service asked to restart must exit without its grace")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn restart_request_waits_for_running_session() {
    let mut busy = idle_snapshot();
    busy.session.id = "receiver".into();
    busy.restart_requested = true;
    let (tx, rx) = watch::channel(busy);
    let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(180)));
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(
        !waiting.is_finished(),
        "a restart must never cut a running share"
    );
    tx.send_modify(|state| state.session = crate::wire::Session::idle());
    tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("the service must restart as soon as the share ends")
        .unwrap();
}

#[tokio::test]
async fn stop_ends_the_reading_of_files() {
    let (commands, mut incoming) = mpsc::channel(8);
    let mut ready = idle_snapshot();
    ready.receivers = vec![Receiver::of(&nd_ndi::NdiPublisher::new("TV".into()))];
    let target = ready.receivers[0].id.clone();
    assert_eq!(ready.file_refusal(&target, false), None);
    let (_snapshots, snapshots) = watch::channel(ready);
    let service = Service {
        engine: engine::Handle {
            commands,
            snapshots,
        },
    };
    let person = async {
        let Some(Command::StartReading(reply)) = incoming.recv().await else {
            panic!("the engine is told before anything is read");
        };
        let (stops, stopped) = watch::channel(());
        reply.send(stopped).unwrap();
        tokio::task::yield_now().await;
        stops.send_replace(());
        assert!(matches!(incoming.recv().await, Some(Command::EndReading)));
    };
    let endless = service.with_files::<()>(&target, false, async |_| std::future::pending().await);
    let both = async { tokio::join!(endless, person) };
    let (sent, ()) = tokio::time::timeout(Duration::from_secs(5), both)
        .await
        .expect("a Stop is for the files being read too");
    assert!(sent.is_err());
}

/// Stands in for the engine behind the interface's player calls.
struct PlayerCalls {
    incoming: mpsc::Receiver<Command>,
    /// How many calls read files: up when one starts, down when it ends.
    reading: i32,
    /// The caller every command must name.
    sender: String,
}

impl PlayerCalls {
    /// The next command but the ones around reading files.
    async fn next(&mut self) -> Command {
        loop {
            match self.incoming.recv().await.expect("the interface is up") {
                Command::StartReading(reply) => {
                    self.reading += 1;
                    reply.send(watch::channel(()).1).expect("it waits");
                }
                Command::EndReading => self.reading -= 1,
                command => return command,
            }
        }
    }

    /// What the next command starts in the living room, answered with the id
    /// `session`.
    async fn start(&mut self, session: &str) -> (MediaItem, nd_core::media::PlaybackStart) {
        let command = self.next().await;
        let Command::StartPlayer {
            sender,
            target,
            mut files,
            start,
            reply,
            ..
        } = command
        else {
            panic!("expected a start, got {command:?}");
        };
        assert_eq!(
            (sender, target.as_str()),
            (self.sender.clone(), "living-room")
        );
        assert_eq!(files.len(), 1, "{files:?}");
        reply.send(Ok(session.into())).expect("it waits");
        (files.remove(0), start)
    }

    /// Checks the commands forwarded for a start, a control, a URL start and
    /// the client leaving.
    async fn answer(mut self, subtitle: std::path::PathBuf) {
        let (item, start) = self.start("session-a").await;
        let MediaItem::File(file) = item else {
            panic!("expected a file, got {item:?}");
        };
        assert_eq!(self.reading, 1, "the refused call has ended");
        let tracks = TrackChoice {
            audio: Some(1),
            subtitle: Some(Subtitle::File(subtitle)),
            subtitle_style: SubtitleStyle {
                size: 48,
                backdrop: nd_core::subtitles::Backdrop::Box,
                ..SubtitleStyle::default()
            },
        };
        assert_eq!(file.tracks, tracks);
        let expected = nd_core::media::PlaybackStart {
            seconds: 1.0,
            paused: true,
            volume: 0.25,
            muted: true,
            height: 720,
        };
        assert_eq!(start, expected);

        let control = self.next().await;
        let Command::ControlPlayer {
            sender,
            id,
            command,
            reply,
        } = control
        else {
            panic!("expected a control, got {control:?}");
        };
        assert_eq!((sender, id.as_str()), (self.sender.clone(), "session-a"));
        assert_eq!(self.reading, 0);
        assert_eq!(command, Some(MediaCommand::SetVolume(0.37)));
        reply.send(Ok(())).expect("it waits");

        let (item, start) = self.start("session-url").await;
        let music = nd_core::media::MediaKind::Music;
        assert!(matches!(item, MediaItem::Url { kind, .. } if kind == music));
        assert_eq!(start.seconds, 0.0);
        let gone = self.next().await;
        assert!(
            matches!(&gone, Command::PlayerGone(sender) if *sender == self.sender),
            "{gone:?}"
        );
    }
}

/// The test binary calls, and it is not the window.
/// zbus copies the doc comments of the interface into its introspection, where
/// XML refuses `--` inside a comment.
#[test]
fn introspection_comments_are_valid_xml() {
    let service = Service {
        engine: engine::Handle {
            commands: mpsc::channel(1).0,
            snapshots: watch::channel(idle_snapshot()).1,
        },
    };
    let mut xml = String::new();
    zbus::object_server::Interface::introspect_to_writer(&service, &mut xml, 0);
    let comments: Vec<&str> = xml
        .split("<!--")
        .skip(1)
        .map(|rest| rest.split_once("-->").expect("a closed comment").0)
        .collect();
    assert!(!comments.is_empty());
    for comment in comments {
        assert!(!comment.contains("--"), "{comment}");
    }
}

#[tokio::test]
#[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
async fn other_program_cast_asks_desktop() {
    let (service, mut incoming, _snapshots) = living_room().await;
    let client = zbus::Connection::session().await.unwrap();
    let proxy = ServiceProxy::new(&client).await.unwrap();
    let engine = tokio::spawn(async move {
        match incoming.recv().await.unwrap() {
            Command::Cast {
                id,
                source,
                screen,
                requester,
                reply,
                ..
            } => {
                assert_eq!(id, "living-room");
                assert_eq!(source, nd_core::capture::SourceType::Monitor);
                assert_eq!(screen, None);
                assert_eq!(requester, Requester::Other);
                reply.send(Ok(())).unwrap();
            }
            other => panic!("unexpected {other:?}"),
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        let refused = proxy
            .cast("living-room", "monitor:DP-1", &[])
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, zbus::Error::MethodError(name, ..)
                if name.as_str() == Refusal::ScreenNeedsWindow.error_name()),
            "{refused:?}"
        );
        proxy.cast("living-room", "monitor", &[]).await.unwrap();
        engine.await.unwrap();
    })
    .await
    .unwrap();
    drop(service);
}

/// The interface on this process's session bus, over an engine that lists a
/// Chromecast in the living room.
async fn living_room() -> (
    zbus::Connection,
    mpsc::Receiver<Command>,
    watch::Sender<engine::Snapshot>,
) {
    assert_eq!(std::env::var("BNS_TEST_PRIVATE_BUS").as_deref(), Ok("1"));
    let (commands, incoming) = mpsc::channel(32);
    let mut listed = idle_snapshot();
    listed.receivers = vec![Receiver::of(&nd_ndi::NdiPublisher::new("TV".into()))];
    listed.receivers[0].id = "living-room".into();
    listed.receivers[0].kind = "chromecast".into();
    let (publisher, snapshots) = watch::channel(listed);
    let handle = engine::Handle {
        commands,
        snapshots,
    };
    let service = serve(handle).await.expect("the bus is private");
    (service, incoming, publisher)
}

/// Whether the service, idle on the bus, leaves.
async fn leaves(calls: &mut Calls, service: &zbus::Connection) -> bool {
    let leaving = calls.release_name(service);
    tokio::time::timeout(Duration::from_secs(5), leaving)
        .await
        .expect("the bus answers")
        .unwrap()
}

/// The engine has not heard of the call when the service goes idle, and with a
/// restart asked for it goes idle again at once.
#[tokio::test]
#[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
async fn late_call_keeps_the_service() {
    let (service, _incoming, _snapshots) = living_room().await;
    let bus = zbus::fdo::DBusProxy::new(&service).await.unwrap();
    let owner = async || bus.get_name_owner(BUS_NAME.try_into().unwrap()).await.ok();
    let mut calls = Calls::on(&service);
    let client = zbus::Connection::session().await.unwrap();
    let proxy = ServiceProxy::new(&client).await.unwrap();
    proxy.keep_alive().await.unwrap();
    proxy.restart_when_idle().await.unwrap();
    let called = std::time::Instant::now();
    assert!(!leaves(&mut calls, &service).await);
    assert_eq!(owner().await.as_ref(), service.unique_name());
    // By now the engine has the call, or it never will.
    assert!(called.elapsed() >= Duration::from_millis(900));

    proxy.restart_when_idle().await.unwrap();
    proxy.player_api().await.unwrap();
    assert!(leaves(&mut calls, &service).await);
    assert_eq!(owner().await, None);
}

/// More calls than the queue of a connection holds, all through the release.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
async fn flood_of_calls_holds_no_answer() {
    let (service, mut incoming, _snapshots) = living_room().await;
    let answering = tokio::spawn(async move { while incoming.recv().await.is_some() {} });
    let mut calls = Calls::on(&service);
    let to = service.unique_name().unwrap().clone();
    let client = zbus::Connection::session().await.unwrap();
    let flood = tokio::spawn(async move {
        loop {
            let call = zbus::Message::method_call(OBJECT_PATH, "KeepAlive")
                .destination(&to)
                .interface(INTERFACE);
            client.send(&call.build(&()).unwrap()).await.unwrap();
        }
    });
    for _ in 0..3 {
        // Unread meanwhile, calls wait for the release.
        tokio::time::sleep(Duration::from_millis(200)).await;
        // As if the last call were long past, to reach the release.
        calls.last = None;
        assert!(!leaves(&mut calls, &service).await);
    }
    // A service started meanwhile keeps the name.
    let released = calls.during(service.release_name(BUS_NAME)).await;
    released.unwrap();
    let other = zbus::Connection::session().await.unwrap();
    calls.during(other.request_name(BUS_NAME)).await.unwrap();
    calls.last = None;
    assert!(leaves(&mut calls, &service).await);
    let bus = zbus::fdo::DBusProxy::new(&other).await.unwrap();
    let owner = bus.get_name_owner(BUS_NAME.try_into().unwrap()).await;
    assert_eq!(owner.ok().as_ref(), other.unique_name());
    flood.abort();
    answering.abort();
}

const FILE_START: (f64, bool, f64, bool, u32) = (1.0, true, 0.25, true, 720);

/// Tracks, styles and a receiver refused before the engine hears of them.
async fn refuse_bad_starts(proxy: &ServiceProxy<'_>, file: &[String]) {
    let start = async |tracks, style| {
        proxy
            .start_player_with_tracks("living-room", file, FILE_START, tracks, style)
            .await
    };
    for tracks in [
        (64, -1, ""),
        (0, -2, ""),
        (0, -1, "relative.srt"),
        (0, -1, "/"),
    ] {
        assert!(start(tracks, HashMap::new()).await.is_err(), "{tracks:?}");
    }
    for (key, value) in [
        ("color", zbus::Variant::from("white")),
        ("size", zbus::Variant::from(0)),
        ("bold", zbus::Variant::from("yes")),
    ] {
        let style = HashMap::from([(key, value)]);
        assert!(start((0, -1, ""), style).await.is_err(), "{key}");
    }
    let unknown = proxy.start_player("bedroom", file, FILE_START).await;
    let Err(zbus::Error::MethodError(name, Some(message), _)) = unknown else {
        panic!("expected a refusal, got {unknown:?}");
    };
    assert_eq!(name.as_str(), Refusal::UnknownReceiver.error_name());
    assert_eq!(Refusal::of(&message), Some(Refusal::UnknownReceiver));
}

#[tokio::test]
#[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
async fn player_calls_use_caller_connection() {
    let folder = std::env::temp_dir().join(format!("bns-player-api-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let song = folder.join("song.mp3");
    std::fs::write(&song, []).unwrap();
    let subtitle = folder.join("song.srt");
    std::fs::write(&subtitle, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
    let (service, incoming, _snapshots) = living_room().await;
    let client = zbus::Connection::session().await.unwrap();
    let proxy = ServiceProxy::new(&client).await.unwrap();
    let calls = PlayerCalls {
        incoming,
        reading: 0,
        sender: client.unique_name().unwrap().to_string(),
    };
    let engine = tokio::spawn(calls.answer(subtitle.clone()));
    tokio::time::timeout(Duration::from_secs(5), async {
        assert_eq!(proxy.player_api().await.unwrap(), 4);
        assert!(proxy.player_session().await.unwrap().id.is_empty());
        let file = [song.display().to_string()];
        refuse_bad_starts(&proxy, &file).await;
        let style = HashMap::from([
            ("size", zbus::Variant::from(48)),
            ("backdrop", zbus::Variant::from("box")),
            ("added-later", zbus::Variant::from(true)),
        ]);
        let tracks = (1, 0, subtitle.to_str().unwrap());
        let id = proxy
            .start_player_with_tracks("living-room", &file, FILE_START, tracks, style)
            .await
            .unwrap();
        assert_eq!(id, "session-a");
        let refused = proxy.control_player(&id, "volume", f64::NAN, "").await;
        assert!(refused.is_err());
        proxy.control_player(&id, "volume", 0.37, "").await.unwrap();
        let id = proxy
            .start_player_url(
                "living-room",
                "https://example.invalid/radio",
                "audio/mpeg",
                "Test radio",
                true,
                (0.0, false, 1.0, false, 0),
            )
            .await
            .unwrap();
        assert_eq!(id, "session-url");
        drop((proxy, client));
        engine.await.unwrap();
    })
    .await
    .unwrap();
    drop(service);
    std::fs::remove_dir_all(folder).unwrap();
}
