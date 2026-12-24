//! `bignetscreenctl watch` across a service that dies and starts again.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use futures::StreamExt;
use nd_service::wire::{Session, Status};
use nd_service::{BUS_NAME, OBJECT_PATH};

/// The two properties `watch` follows.
struct Service {
    status: Status,
    session: Session,
}

#[zbus::interface(name = "br.com.biglinux.BigNetScreen1")]
impl Service {
    #[zbus(property)]
    fn status(&self) -> Status {
        self.status.clone()
    }

    #[zbus(property)]
    fn session(&self) -> Session {
        self.session.clone()
    }
}

fn status(kind: &str, name: &str) -> Status {
    Status {
        kind: kind.into(),
        count: 4,
        display_name: name.into(),
        detail: String::new(),
    }
}

fn session(id: &str) -> Session {
    Session {
        id: id.into(),
        ..Session::idle()
    }
}

async fn serving(kind: &str, session_id: &str) -> zbus::Connection {
    let service = Service {
        status: status(kind, "TV"),
        session: session(session_id),
    };
    zbus::connection::Builder::session()
        .serve_at(OBJECT_PATH, service)
        .name(BUS_NAME)
        .build()
        .await
        .expect("the bus is private")
}

/// Takes the service's name and leaves at the first call, unanswered.
async fn leaving_when_asked() -> zbus::Result<()> {
    let service = zbus::Connection::session().await?;
    let mut messages = zbus::MessageStream::from(&service);
    service.request_name(BUS_NAME).await?;
    while let Some(message) = messages.next().await {
        if message?.message_type() == zbus::message::Type::MethodCall {
            break;
        }
    }
    drop(messages);
    service.close().await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
async fn restarted_service_is_read_again() {
    assert_eq!(std::env::var("BNS_TEST_PRIVATE_BUS").as_deref(), Ok("1"));
    let sharing = serving("streaming", "tv").await;
    let mut watch = Command::new(env!("CARGO_BIN_EXE_bignetscreenctl"))
        .arg("watch")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(watch.stdout.take().unwrap()).lines();
    let mut next = || said.next().unwrap().unwrap();
    assert!(next().contains("with TV"));
    sharing.close().await.unwrap();
    assert!(next().contains("not running"));
    leaving_when_asked().await.unwrap();
    let restarted = serving("found", "").await;
    let after = next();
    // The service sends a new session before its status.
    let served = restarted
        .object_server()
        .interface::<_, Service>(OBJECT_PATH)
        .await
        .unwrap();
    let mut service = served.get_mut().await;
    service.session = session("den");
    service
        .session_changed(served.signal_emitter())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    service.status = status("streaming", "Den");
    service
        .status_changed(served.signal_emitter())
        .await
        .unwrap();
    drop(service);
    let shared = next();
    watch.kill().unwrap();
    watch.wait().unwrap();
    assert!(after.starts_with("4 receiver"), "{after}");
    assert!(shared.contains("with Den"), "{shared}");
}
