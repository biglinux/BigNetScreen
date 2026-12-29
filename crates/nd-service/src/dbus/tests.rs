use super::*;
use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::{mpsc, watch};

use nd_capture::Requester;
use nd_core::media::{MediaCommand, Subtitle, TrackChoice};
use nd_core::settings::Settings;
use nd_core::subtitles::SubtitleStyle;

use crate::leaving::Calls;

fn idle_snapshot() -> engine::Snapshot {
    engine::Snapshot::initial(Settings::default())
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
    /// The next command but the ones around reading files and other programs
    /// leaving the bus, which the engine passes over too.
    async fn next(&mut self) -> Command {
        loop {
            match self.incoming.recv().await.expect("the interface is up") {
                Command::StartReading(reply) => {
                    self.reading += 1;
                    reply.send(watch::channel(()).1).expect("it waits");
                }
                Command::EndReading => self.reading -= 1,
                Command::PlayerGone(sender) if sender != self.sender => {}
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
async fn other_programs_are_no_window() {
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
        let refused = proxy.forget_identity("living-room").await.unwrap_err();
        assert!(
            matches!(&refused, zbus::Error::FDO(error)
                if matches!(**error, zbus::fdo::Error::AccessDenied(_))),
            "{refused:?}"
        );
        proxy.cast("living-room", "monitor", &[]).await.unwrap();
        engine.await.unwrap();
    })
    .await
    .unwrap();
    drop(service);
}

/// A client that never hears of a change goes on showing the old value.
#[tokio::test]
async fn every_change_is_announced() {
    type Change = fn(&mut engine::Snapshot);
    let changes: [(&str, Change); 10] = [
        ("Receivers", |snapshot| {
            snapshot
                .receivers
                .push(Receiver::of(&nd_ndi::NdiPublisher::new("TV".into())));
        }),
        ("Session", |snapshot| snapshot.session.id = "tv".into()),
        ("LinkProbe", |snapshot| snapshot.link_probe.push('!')),
        ("Status", |snapshot| snapshot.status.count += 1),
        ("Issues", |snapshot| {
            snapshot.issues.push(Issue {
                provider: "dlna".into(),
                reason: "no network".into(),
            });
        }),
        ("Media", |snapshot| snapshot.media.active = true),
        ("PlayerSession", |snapshot| {
            snapshot.media_owner = Some(engine::MediaOwner {
                id: "session".into(),
                sender: ":1.10".into(),
                receiver: "tv".into(),
            });
        }),
        ("PlayerSession", |snapshot| {
            snapshot.media_volume = Some(0.5)
        }),
        ("PlayerSession", |snapshot| {
            snapshot.media_muted = Some(true)
        }),
        ("VirtualAvailable", |snapshot| {
            snapshot.virtual_available = !snapshot.virtual_available;
        }),
    ];
    let (publisher, snapshots) = watch::channel(idle_snapshot());
    let service = Service {
        engine: engine::Handle {
            commands: mpsc::channel(1).0,
            snapshots,
        },
    };
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let serving = zbus::connection::Builder::unix_stream(theirs)
        .server(zbus::Guid::generate())
        .p2p()
        .serve_at(OBJECT_PATH, service);
    let client = zbus::connection::Builder::unix_stream(ours).p2p();
    let (serving, client) = tokio::try_join!(serving.build(), client.build()).unwrap();
    let mut signals = zbus::MessageStream::from(&client);
    emit_property_changes(&serving).await.unwrap();
    for (property, change) in changes {
        publisher.send_modify(change);
        let signal = tokio::time::timeout(Duration::from_secs(5), signals.next())
            .await
            .unwrap_or_else(|_| panic!("{property} must be announced"));
        let body = signal.unwrap().unwrap().body();
        let (_, changed, _): (&str, HashMap<&str, zbus::Variant<'_>>, Vec<&str>) =
            body.deserialize().unwrap();
        assert_eq!(Vec::from_iter(changed.into_keys()), [property]);
    }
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
    // With an empty cache, GStreamer reads every plugin installed first.
    tokio::time::timeout(Duration::from_secs(60), async {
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
