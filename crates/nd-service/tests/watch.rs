//! `bignetscreenctl watch` across a service that dies and starts again.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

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

async fn serving(kind: &str, session_id: &str) -> zbus::Connection {
    let service = Service {
        status: Status {
            kind: kind.into(),
            count: 4,
            display_name: "TV".into(),
            detail: String::new(),
        },
        session: Session {
            id: session_id.into(),
            ..Session::idle()
        },
    };
    zbus::connection::Builder::session()
        .serve_at(OBJECT_PATH, service)
        .name(BUS_NAME)
        .build()
        .await
        .expect("the bus is private")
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
    let _idle = serving("found", "").await;
    let after = next();
    watch.kill().unwrap();
    watch.wait().unwrap();
    assert!(after.starts_with("4 receiver"), "{after}");
}
