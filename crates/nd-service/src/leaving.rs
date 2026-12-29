//! When the service leaves: once nothing is shared and nobody asks for anything,
//! without losing a call that is on its way.

use std::time::{Duration, Instant};

use futures::{FutureExt, StreamExt};
use zbus::fdo::RequestNameFlags;

use crate::BUS_NAME;
use crate::dbus::INTERFACE;
use crate::engine;

/// How long a call may take to reach the engine: `Cast` first asks the bus who
/// called.
const CALL_ON_ITS_WAY: Duration = Duration::from_secs(1);

/// The calls to the service that arrive on its connection. Every wait goes on
/// reading them: a full queue would hold back the bus's answers.
pub struct Calls {
    messages: zbus::MessageStream,
    pub(crate) last: Option<Instant>,
}

impl Calls {
    pub fn on(connection: &zbus::Connection) -> Self {
        Self {
            messages: connection.into(),
            last: None,
        }
    }

    /// Follows the calls until the bus disconnects. Cancel safe.
    pub async fn follow(&mut self) {
        while let Some(Ok(message)) = self.messages.next().await {
            self.note(&message);
        }
    }

    /// Follows the calls while `work` runs.
    pub async fn during<T>(&mut self, work: impl Future<Output = T>) -> T {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return done,
                Some(Ok(message)) = self.messages.next() => self.note(&message),
            }
        }
    }

    /// Reading a property or asking for a restart is no reason to stay.
    fn note(&mut self, message: &zbus::Message) {
        let header = message.header();
        if message.message_type() == zbus::message::Type::MethodCall
            && header.interface().is_none_or(|name| name == INTERFACE)
            && header.member().is_none_or(|name| name != "RestartWhenIdle")
        {
            self.last = Some(Instant::now());
        }
    }

    /// The time left for the last call to reach the engine.
    fn on_its_way(&self) -> Option<Duration> {
        CALL_ON_ITS_WAY
            .checked_sub(self.last?.elapsed())
            .filter(|rest| !rest.is_zero())
    }

    /// Gives the bus name up, for the next call to start another service, and
    /// tells whether this one can leave. It stays for a call on its way to the
    /// engine: leaving would end what the call is starting.
    ///
    /// # Errors
    ///
    /// The bus's, when it can neither release the name nor give it back.
    pub async fn release_name(&mut self, connection: &zbus::Connection) -> zbus::Result<bool> {
        if self.on_its_way().is_none() {
            self.during(connection.release_name(BUS_NAME)).await?;
            // The bus delivers in order: every call to the name is here by now.
            while let Some(Some(Ok(message))) = self.messages.next().now_or_never() {
                self.note(&message);
            }
            if self.on_its_way().is_none() {
                return Ok(true);
            }
            let flags = RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE;
            let taken_back = connection.request_name_with_flags(BUS_NAME, flags);
            match self.during(taken_back).await {
                Ok(_) => {}
                // A service just started has it, and clients reach only that one.
                Err(zbus::Error::NameTaken) => return Ok(true),
                Err(err) => return Err(err),
            }
        }
        if let Some(rest) = self.on_its_way() {
            let _ = tokio::time::timeout(rest, self.follow()).await;
        }
        Ok(false)
    }
}

/// Returns once the service has had nothing to do for `grace`, or at once when
/// idle after a client asked for a restart. Sessions and a client's keepalive
/// extend its stay; receivers appearing do not, or a busy network would keep it
/// running for nobody.
pub async fn idle_after(
    mut snapshots: tokio::sync::watch::Receiver<engine::Snapshot>,
    grace: Duration,
) {
    fn idle(snapshot: &engine::Snapshot) -> bool {
        snapshot.session.is_idle() && !snapshot.media.active && snapshot.reading == 0
    }

    loop {
        while !idle(&snapshots.borrow()) {
            if snapshots.changed().await.is_err() {
                return;
            }
        }
        if snapshots.borrow().restart_requested {
            return;
        }
        let mut deadline = tokio::time::Instant::now() + grace;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    if idle(&snapshots.borrow()) {
                        return;
                    }
                    break;
                }
                result = snapshots.changed() => {
                    if result.is_err() {
                        return;
                    }
                    let current = snapshots.borrow();
                    if !idle(&current) || current.restart_requested {
                        break;
                    }
                    if let Some(activity) = current.last_client_activity {
                        deadline = deadline.max(activity + grace);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::watch;

    use nd_core::settings::Settings;

    fn idle_snapshot() -> engine::Snapshot {
        engine::Snapshot::initial(Settings::default())
    }

    #[tokio::test(start_paused = true)]
    async fn idle_service_exits_despite_receivers() {
        // Receivers appear and vanish the whole time a machine is idle; a
        // deadline restarted by every change would never expire.
        let (tx, rx) = watch::channel(idle_snapshot());
        let churn = async {
            for count in (0..3).cycle() {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let mut snapshot = idle_snapshot();
                snapshot.status = crate::wire::Status::found(count);
                tx.send_replace(snapshot);
            }
        };
        let idle = tokio::time::timeout(
            Duration::from_secs(11),
            idle_after(rx, Duration::from_secs(10)),
        );
        tokio::select! {
            left = idle => left.expect("an idle service must leave while discovery churns"),
            () = churn => unreachable!("receivers come and go for ever"),
        }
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
}
