//! Opening the WFD ports in firewalld for the length of a Miracast session.
//!
//! firewalld is usually active on Manjaro/BigLinux, and without these rules the
//! receiver cannot reach TCP 7236 and the cast fails silently.
//!
//! - The rules are runtime only: a reboot or `firewall-cmd --reload` discards
//!   them, and nothing is written to the permanent configuration.
//! - They go in the zone of the interface that reaches the receiver, not the
//!   whole machine.
//! - Without firewalld (ufw, raw nftables, no firewall) everything is a no-op.
//! - The open rules are recorded on disk until released, so a run that dies
//!   without releasing them (crash, `SIGKILL`) does not leave the ports open
//!   until the next reboot: the next run closes them first ([`release_stale`]).

use std::path::PathBuf;

use tokio::sync::watch;
use zbus::Connection;

use nd_core::{NdError, Result};

#[cfg(test)]
use tests::lease_path;

/// Port of the WFD RTSP server.
pub const RTSP_PORT: u16 = 7236;

#[zbus::proxy(
    interface = "org.fedoraproject.FirewallD1",
    default_service = "org.fedoraproject.FirewallD1",
    default_path = "/org/fedoraproject/FirewallD1"
)]
trait FirewallD {
    // firewalld names its methods in lower camel case, unlike most services.
    #[zbus(name = "getDefaultZone")]
    fn get_default_zone(&self) -> zbus::Result<String>;
}

#[zbus::proxy(
    interface = "org.fedoraproject.FirewallD1.zone",
    default_service = "org.fedoraproject.FirewallD1",
    default_path = "/org/fedoraproject/FirewallD1"
)]
trait FirewallZone {
    #[zbus(name = "getZoneOfInterface")]
    fn get_zone_of_interface(&self, interface: &str) -> zbus::Result<String>;

    #[zbus(name = "addPort")]
    fn add_port(
        &self,
        zone: &str,
        port: &str,
        protocol: &str,
        timeout: i32,
    ) -> zbus::Result<String>;

    #[zbus(name = "removePort")]
    fn remove_port(&self, zone: &str, port: &str, protocol: &str) -> zbus::Result<String>;

    #[zbus(name = "queryPort")]
    fn query_port(&self, zone: &str, port: &str, protocol: &str) -> zbus::Result<bool>;
}

/// The ports a session needs, as firewalld names them.
fn wfd_ports() -> [(String, String); 2] {
    // The sink's RTCP comes back to the local RTP port plus one.
    let rtp = nd_core::pipeline::LOCAL_RTP_PORT;
    [
        (RTSP_PORT.to_string(), "tcp".to_string()),
        (format!("{rtp}-{}", rtp + 1), "udp".to_string()),
    ]
}

/// A port this program opened, and the zone it opened it in.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    zone: String,
    port: String,
    proto: String,
}

/// The rules applied, so they can be undone exactly as they were made. They
/// span zones when an earlier cast's could not be closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallLease {
    rules: Vec<Rule>,
}

impl FirewallLease {
    /// No rules applied (firewalld absent): `release` does nothing.
    pub fn noop() -> Self {
        Self { rules: Vec::new() }
    }

    pub fn is_noop(&self) -> bool {
        self.rules.is_empty()
    }

    /// The on-disk form: a zone, then one `port protocol` per line, for each
    /// zone.
    fn to_file(&self) -> String {
        let mut out = String::new();
        let mut zone = None;
        for rule in &self.rules {
            if zone != Some(&rule.zone) {
                out.push_str(&format!("{}\n", rule.zone));
                zone = Some(&rule.zone);
            }
            out.push_str(&format!("{} {}\n", rule.port, rule.proto));
        }
        out
    }

    /// Reads back what [`Self::to_file`] wrote; `None` if the file makes no
    /// sense (there is nothing safe to do with a half-written zone name).
    ///
    /// Only the WFD ports are accepted: the record is a file anyone with the
    /// user's rights can edit, and it must not be able to close other rules.
    fn from_file(contents: &str) -> Option<Self> {
        let known = wfd_ports();
        let mut zone = None;
        let mut rules = Vec::new();
        for line in contents.lines() {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (None, ..) => {}
                (Some(name), None, _) => zone = Some(name),
                (Some(port), Some(proto), None) => {
                    let rule = Rule {
                        zone: zone?.to_string(),
                        port: port.to_string(),
                        proto: proto.to_string(),
                    };
                    let wfd = known.iter().any(|(p, t)| p == port && t == proto);
                    if !wfd || rules.contains(&rule) {
                        return None;
                    }
                    rules.push(rule);
                }
                _ => return None,
            }
        }
        zone.map(|_| Self { rules })
    }
}

/// Held by each operation on the ports and their record: the start of a cast
/// may meet the clean-up of a run that died, whose lease looks the same.
static OPERATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Where the open rules are remembered between runs.
#[cfg(not(test))]
fn lease_path() -> Option<PathBuf> {
    nd_core::persistence::app_dir(nd_core::persistence::BaseDir::State)
        .map(|dir| dir.join("firewall-lease"))
}

/// Writes the lease down so a later run can undo it if this one cannot.
fn remember(lease: &FirewallLease) {
    if lease.is_noop() {
        return;
    }
    let Some(path) = lease_path() else {
        return;
    };
    if let Err(err) = nd_core::persistence::write_private(&path, lease.to_file().as_bytes()) {
        tracing::warn!(%err, path = %path.display(), "could not record the firewall lease");
    }
}

/// Runs `step` on the lease record off the runtime: the record is a few local
/// bytes, but a home on a slow or network filesystem would stall the worker.
/// `None` when the step panicked.
async fn on_record<T: Send + 'static>(step: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    match tokio::task::spawn_blocking(step).await {
        Ok(value) => Some(value),
        Err(err) => {
            tracing::warn!(%err, "the firewall lease record step failed");
            None
        }
    }
}

/// The lease on record; a record that does not parse is dropped.
fn recorded() -> Option<FirewallLease> {
    let path = lease_path()?;
    let contents = std::fs::read_to_string(&path).ok()?;
    let lease = FirewallLease::from_file(&contents);
    if lease.is_none() {
        tracing::warn!(path = %path.display(), "unreadable firewall lease record; discarding it");
        forget();
    }
    lease
}

/// Leaves `left` on record in place of `lease`, if that is still what the
/// record holds: another operation may have written a different one since.
fn settle(lease: &FirewallLease, left: &FirewallLease) {
    let kept = lease_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .as_deref()
        .and_then(FirewallLease::from_file);
    if kept.as_ref() != Some(lease) {
        return;
    }
    if left.is_noop() {
        forget();
    } else {
        remember(left);
    }
}

/// The lease was released: nothing left to remember.
fn forget() {
    let Some(path) = lease_path() else {
        return;
    };
    if let Err(err) = std::fs::remove_file(&path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(%err, "could not remove the firewall lease record");
    }
}

/// Closes the ports a previous run left open and forgets them.
///
/// Meant for startup and for right before opening new ports; both are no-ops
/// when nothing was left behind.
pub async fn release_stale() {
    let _operation = OPERATION.lock().await;
    let Some(lease) = on_record(recorded).await.flatten() else {
        return;
    };
    let Some(conn) = connect().await else {
        return;
    };
    close_stale(&conn, lease).await;
}

/// Waits for the ports being opened or closed, also for the password dialog
/// of a stopped share, whose ports are closed after a late answer.
pub async fn wait_until_idle() {
    drop(OPERATION.lock().await);
}

async fn close_stale(conn: &Connection, lease: FirewallLease) -> FirewallLease {
    tracing::info!("closing firewall ports left open by a previous run");
    close(conn, lease).await
}

async fn connect() -> Option<Connection> {
    match Connection::system().await {
        Ok(conn) => Some(conn),
        Err(err) => {
            tracing::debug!(%err, "no system bus; firewalld skipped");
            None
        }
    }
}

/// Opens the WFD ports in the zone of `interface`, the P2P link's or the LAN's
/// (e.g. `p2p-wlan0-0`, `eth0`). Returns the "lease" to hand to [`release`].
///
/// firewalld may ask for a password, a dialog nothing here can withdraw: once
/// `cancelled` changes the lease is empty at once, and what a late answer opens
/// is closed again.
///
/// # Errors
///
/// A missing firewalld is not an error. It fails when firewalld cannot say
/// which zone the interface is in, or on an error while applying a rule, after
/// undoing the rules this call had applied.
pub async fn ensure_ports_open(
    interface: &str,
    cancelled: watch::Receiver<bool>,
) -> Result<FirewallLease> {
    match connect().await {
        Some(conn) => open_unless_cancelled(conn, interface.to_string(), cancelled).await,
        None => Ok(FirewallLease::noop()),
    }
}

async fn open_unless_cancelled(
    conn: Connection,
    interface: String,
    mut cancelled: watch::Receiver<bool>,
) -> Result<FirewallLease> {
    let mut opening = tokio::spawn({
        let (conn, cancelled) = (conn.clone(), cancelled.clone());
        async move {
            let operation = OPERATION.lock().await;
            let left = match on_record(recorded).await.flatten() {
                Some(stale) if !*cancelled.borrow() => close_stale(&conn, stale).await,
                _ => FirewallLease::noop(),
            };
            (operation, open(&conn, &interface, left, &cancelled).await)
        }
    });
    tokio::select! {
        opened = &mut opening => opened.map_err(NdError::network)?.1,
        _ = cancelled.changed() => {
            // Still under the lock of the opening: after it, the same ports
            // may be the next share's.
            tokio::spawn(async move {
                if let Ok((_operation, Ok(lease))) = opening.await {
                    close(&conn, lease).await;
                }
            });
            Ok(FirewallLease::noop())
        }
    }
}

/// `lease` is what a previous run opened and could not be closed, for the new
/// lease to take over. Once `cancelled` no other port is opened: each may put
/// a password dialog up.
async fn open(
    conn: &Connection,
    interface: &str,
    mut lease: FirewallLease,
    cancelled: &watch::Receiver<bool>,
) -> Result<FirewallLease> {
    let zone_proxy = match FirewallZoneProxy::new(conn).await {
        Ok(p) => p,
        Err(err) => {
            tracing::info!(%err, "firewalld is not on the bus; nothing to do");
            return Ok(FirewallLease::noop());
        }
    };
    let Some(zone) = zone_of(conn, &zone_proxy, interface).await? else {
        return Ok(FirewallLease::noop());
    };

    for (port, proto) in wfd_ports() {
        // Already open by the user's configuration? Then it is not ours to close.
        match zone_proxy.query_port(&zone, &port, &proto).await {
            Ok(true) => {
                tracing::debug!(%zone, %port, %proto, "port was already open");
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                close(conn, lease).await;
                return Err(NdError::Network(format!(
                    "firewalld queryPort failed: {err}"
                )));
            }
        }
        if *cancelled.borrow() {
            break;
        }
        let rule = Rule {
            zone: zone.clone(),
            port: port.clone(),
            proto: proto.clone(),
        };
        if !lease.rules.contains(&rule) {
            lease.rules.push(rule);
        }
        // Recorded before it is open: a run that dies in between, while
        // firewalld asks for a password, leaves no port open unrecorded.
        let record = lease.clone();
        on_record(move || remember(&record)).await;
        if *cancelled.borrow() {
            break;
        }
        if let Err(err) = zone_proxy.add_port(&zone, &port, &proto, 0).await {
            close(conn, lease).await;
            return Err(NdError::Network(format!(
                "firewalld could not open {port}/{proto}: {err}"
            )));
        }
        tracing::info!(%zone, %port, %proto, "port opened in firewalld");
    }
    Ok(lease)
}

/// The zone an interface is bound to, from firewalld's `getZoneOfInterface`
/// answer; `None` when it is bound to none or firewalld is not running.
fn bound_zone(answer: zbus::Result<String>) -> Result<Option<String>> {
    match answer {
        Ok(zone) if zone.is_empty() => Ok(None),
        Ok(zone) => Ok(Some(zone)),
        Err(err) if crate::is_service_absent(&err) => Ok(None),
        Err(err) => Err(NdError::Network(format!(
            "firewalld getZoneOfInterface: {err}"
        ))),
    }
}

/// The zone `interface` is in; `None` when firewalld is not there.
///
/// An interface bound to no zone, as a freshly created one usually is, is in
/// the default zone.
async fn zone_of(
    conn: &Connection,
    zone_proxy: &FirewallZoneProxy<'_>,
    interface: &str,
) -> Result<Option<String>> {
    match bound_zone(zone_proxy.get_zone_of_interface(interface).await)? {
        Some(zone) => Ok(Some(zone)),
        None => default_zone(conn).await,
    }
}

/// firewalld's default zone, or `None` when firewalld is not there.
async fn default_zone(conn: &Connection) -> Result<Option<String>> {
    let proxy = match FirewallDProxy::new(conn).await {
        Ok(p) => p,
        Err(err) => {
            tracing::debug!(%err, "firewalld absent");
            return Ok(None);
        }
    };
    match proxy.get_default_zone().await {
        Ok(zone) => Ok(Some(zone)),
        Err(err) if crate::is_service_absent(&err) => {
            tracing::info!("firewalld is not installed/active; no ports to open");
            Ok(None)
        }
        Err(e) => Err(NdError::Network(format!("firewalld getDefaultZone: {e}"))),
    }
}

/// Removes exactly the rules [`ensure_ports_open`] applied.
///
/// Errors are logged and the journal is retained for retry. A failed D-Bus
/// cleanup must never erase the only record of a port this process opened.
pub async fn release(lease: FirewallLease) {
    if lease.is_noop() {
        return;
    }
    let _operation = OPERATION.lock().await;
    // Any early return keeps the on-disk record for the next run.
    if let Some(conn) = connect().await {
        close(&conn, lease).await;
    }
}

/// firewalld's name for its own errors, whose text starts with a code.
const FIREWALLD_ERROR: &str = "org.fedoraproject.FirewallD1.Exception";

/// The zone is gone, and its rules with it.
fn is_zone_gone(err: &zbus::Error) -> bool {
    matches!(err, zbus::Error::MethodError(name, Some(detail), _)
        if name.as_str() == FIREWALLD_ERROR && detail.starts_with("INVALID_ZONE"))
}

/// Closes the ports of `lease` and returns those still open.
async fn close(conn: &Connection, lease: FirewallLease) -> FirewallLease {
    let zone_proxy = match FirewallZoneProxy::new(conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            tracing::warn!(%err, "firewalld unreachable; ports left open for the next run");
            return lease;
        }
    };

    let mut left = FirewallLease::noop();
    for rule in &lease.rules {
        let Rule { zone, port, proto } = rule;
        // A reload may already have removed the runtime rule. Absence is a
        // successful cleanup, unlike a failed query or permission denial.
        match zone_proxy.query_port(zone, port, proto).await {
            Ok(false) => continue,
            Ok(true) => {}
            Err(err) if is_zone_gone(&err) => continue,
            Err(err) => {
                left.rules.push(rule.clone());
                tracing::warn!(%zone, %port, %proto, %err, "could not verify firewall cleanup");
                continue;
            }
        }
        match zone_proxy.remove_port(zone, port, proto).await {
            Ok(_) => tracing::info!(%zone, %port, %proto, "port closed"),
            Err(err) => {
                left.rules.push(rule.clone());
                tracing::warn!(%zone, %port, %proto, %err, "failed to close the port; retaining lease");
            }
        }
    }
    let remaining = left.clone();
    on_record(move || settle(&lease, &remaining)).await;
    left
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    /// A record of the tests' own, in place of the person's.
    pub(super) fn lease_path() -> Option<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        static DIR: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| {
            let dir = std::env::temp_dir().join(format!("nd-firewall-{}", std::process::id()));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            dir
        });
        Some(DIR.join("lease"))
    }

    /// Both WFD ports in `zone`.
    fn wfd_rules(zone: &str) -> Vec<Rule> {
        let rule = |(port, proto)| Rule {
            zone: zone.into(),
            port,
            proto,
        };
        wfd_ports().into_iter().map(rule).collect()
    }

    #[test]
    fn lease_record_round_trips() {
        let public = FirewallLease {
            rules: wfd_rules("public"),
        };
        assert_eq!(
            FirewallLease::from_file("public\n7236 tcp\n16384-16385 udp\n"),
            Some(public.clone())
        );
        let two_zones = FirewallLease {
            rules: [public.rules, wfd_rules("home")].concat(),
        };
        let read = FirewallLease::from_file(&two_zones.to_file());
        assert_eq!(read, Some(two_zones));
        for text in ["", "\n7236 tcp\n", "public\n7236 tcp extra\n"] {
            assert_eq!(FirewallLease::from_file(text), None, "{text:?}");
        }
    }

    /// `gone` was deleted, `locked` refuses to open a port, and closing a
    /// `stuck` port is refused; while `sealed`, so is every query. Opening a
    /// port asks for a password and waits for its answer in `passwords`.
    struct Zones {
        asked: watch::Sender<usize>,
        passwords: Arc<Semaphore>,
        sealed: bool,
        open: Vec<(String, String)>,
        interface_zone: &'static str,
        stuck: Vec<String>,
    }

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.fedoraproject.FirewallD1")]
    enum Refusal {
        #[zbus(error)]
        ZBus(zbus::Error),
        Exception(String),
    }

    #[zbus::interface(name = "org.fedoraproject.FirewallD1.zone")]
    impl Zones {
        #[zbus(name = "getZoneOfInterface")]
        fn zone_of(&self, _interface: &str) -> &str {
            self.interface_zone
        }
        #[zbus(name = "queryPort")]
        fn query(
            &self,
            zone: String,
            port: String,
            _protocol: &str,
        ) -> std::result::Result<bool, Refusal> {
            if self.sealed {
                return Err(Refusal::Exception("NOT_AUTHORIZED: refused".into()));
            }
            if zone == "gone" {
                return Err(Refusal::Exception("INVALID_ZONE: gone".into()));
            }
            Ok(self.open.contains(&(zone, port)))
        }
        #[zbus(name = "addPort")]
        async fn add(
            &mut self,
            zone: String,
            port: String,
            _protocol: &str,
            _timeout: i32,
        ) -> std::result::Result<String, Refusal> {
            self.asked.send_modify(|asked| *asked += 1);
            self.passwords.acquire().await.unwrap().forget();
            let known = |rule: &Rule| (&rule.zone, &rule.port) == (&zone, &port);
            if zone == "locked" || !recorded().is_some_and(|lease| lease.rules.iter().any(known)) {
                return Err(Refusal::Exception("NOT_AUTHORIZED: refused".into()));
            }
            self.open.push((zone.clone(), port));
            Ok(zone)
        }
        #[zbus(name = "removePort")]
        fn remove(
            &mut self,
            zone: String,
            port: String,
            _protocol: &str,
        ) -> std::result::Result<String, Refusal> {
            if self.stuck.contains(&port) {
                return Err(Refusal::Exception("NOT_AUTHORIZED: refused".into()));
            }
            self.open
                .retain(|open| *open != (zone.clone(), port.clone()));
            Ok(zone)
        }
    }

    /// Stops a share while firewalld asks for its password, starts the next one
    /// with the dialog still there, and answers. Returns the next one's lease.
    async fn share_after_a_stopped_one(
        client: &Connection,
        passwords: &Semaphore,
        asked: &watch::Sender<usize>,
        next_stops_too: bool,
    ) -> FirewallLease {
        let answers = passwords.available_permits();
        passwords.forget_permits(answers);
        let share = |cancelled| open_unless_cancelled(client.clone(), "eth0".into(), cancelled);
        let mut dialogs = asked.subscribe();

        let (stop, cancelled) = watch::channel(false);
        let (stopped, ()) = tokio::join!(share(cancelled), async {
            dialogs.wait_for(|asked| *asked > 0).await.unwrap();
            stop.send_replace(true);
        });
        assert!(stopped.unwrap().is_noop());

        let (stop, cancelled) = watch::channel(false);
        let (next, ()) = tokio::join!(share(cancelled), async {
            // Until it waits for the first one's turn to end.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if next_stops_too {
                stop.send_replace(true);
            }
            passwords.add_permits(answers);
        });
        wait_until_idle().await;
        next.unwrap()
    }

    #[tokio::test]
    async fn only_opened_ports_are_closed() {
        const PATH: &str = "/org/fedoraproject/FirewallD1";
        let [rtsp, rtp] = wfd_ports().map(|(port, _)| port);
        let own = ("trusted".to_string(), rtsp.clone());
        let passwords = Arc::new(Semaphore::new(100));
        let asked = watch::Sender::new(0);
        let (client, service) = crate::tests::stand_in_bus(|bus| {
            let zones = Zones {
                asked: asked.clone(),
                passwords: passwords.clone(),
                sealed: false,
                open: vec![own.clone()],
                interface_zone: "trusted",
                stuck: vec![rtp.clone()],
            };
            bus.serve_at(PATH, zones)
        })
        .await;
        let zones = service.object_server().interface::<_, Zones>(PATH);
        let zones = zones.await.unwrap();
        let (_running, cancelled) = watch::channel(false);
        let cast = |left| open(&client, "p2p-wlan0-0", left, &cancelled);

        let first = cast(FirewallLease::noop()).await.unwrap();
        assert_eq!(first.rules, wfd_rules("trusted")[1..]);
        assert_eq!(recorded(), Some(first.clone()));
        let left = close(&client, first.clone()).await;
        assert_eq!(left, first);
        assert_eq!(recorded(), Some(first.clone()), "forgot a port left open");

        // The next cast finds it open, and it is still this program's to
        // close; so it is from another zone.
        assert_eq!(cast(left.clone()).await.unwrap(), first);
        zones.get_mut().await.interface_zone = "public";
        let both = cast(left).await.unwrap();
        assert_eq!(both.rules.len(), 3);
        assert_eq!(recorded(), Some(both.clone()));

        // What was closed leaves the record: the person may open it later.
        let left = close(&client, both).await;
        assert!(left.rules.iter().all(|rule| rule.port == rtp));
        assert_eq!(recorded(), Some(left.clone()));

        // A dismissed password dialog says nothing about the port.
        zones.get_mut().await.sealed = true;
        assert_eq!(close(&client, left.clone()).await, left);
        assert_eq!(recorded(), Some(left.clone()));
        zones.get_mut().await.sealed = false;

        // A reload of firewalld closed it: opened again, it is listed once.
        zones.get_mut().await.open = vec![own.clone()];
        let again = cast(left.clone()).await.unwrap();
        assert_eq!(again.rules.len(), 3);
        assert_eq!(recorded(), Some(again.clone()));

        zones.get_mut().await.stuck.clear();
        // The record of another cast is not this one's to change.
        assert!(close(&client, left).await.is_noop());
        assert_eq!(recorded(), Some(again.clone()));
        let left = again;
        assert!(close(&client, left).await.is_noop());
        assert_eq!(zones.get().await.open, [own], "the person's own rule");
        assert_eq!(recorded(), None);

        for stops in [false, true] {
            asked.send_replace(0);
            let open_before = zones.get().await.open.clone();
            let next = share_after_a_stopped_one(&client, &passwords, &asked, stops).await;
            let zones = zones.get().await;
            if stops {
                assert_eq!(
                    (next.is_noop(), *asked.borrow()),
                    (true, 1),
                    "asked for nobody"
                );
            } else {
                assert_eq!(next.rules, wfd_rules("public"));
                assert_eq!(zones.open.len(), open_before.len() + 2, "closed under it");
            }
            drop(zones);
            close(&client, next).await;
            assert_eq!(recorded(), None);
        }
        assert_eq!(
            zones.get().await.open.len(),
            1,
            "a late answer left a port open"
        );

        zones.get_mut().await.interface_zone = "locked";
        assert!(cast(FirewallLease::noop()).await.is_err());
        assert_eq!(recorded(), None, "nothing was opened");

        // The rules of a deleted zone went with it.
        let gone = FirewallLease {
            rules: wfd_rules("gone"),
        };
        remember(&gone);
        assert!(close(&client, gone).await.is_noop());
        assert_eq!(recorded(), None);
        std::fs::remove_dir(lease_path().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn noop_lease_releases_cleanly() {
        let lease = FirewallLease::noop();
        assert!(lease.is_noop());
        futures::executor::block_on(release(lease));
    }

    #[tokio::test]
    #[ignore = "requires explicit host firewall access"]
    async fn absent_firewalld_is_a_no_op() {
        // Most desktop users do not run firewalld.
        let (_running, cancelled) = watch::channel(false);
        let result = ensure_ports_open("p2p-wlan0-0", cancelled).await;
        let lease = result.expect("firewall integration");
        release(lease).await;
    }

    #[test]
    fn bound_zone_answers() {
        use crate::tests::method_error;
        assert_eq!(
            bound_zone(Ok("trusted".into())).unwrap(),
            Some("trusted".into())
        );
        assert_eq!(bound_zone(Ok(String::new())).unwrap(), None);
        let absent = method_error("org.freedesktop.DBus.Error.ServiceUnknown");
        assert_eq!(bound_zone(Err(absent)).unwrap(), None);
        // A refused or failed query says nothing about the zone, and the
        // default zone may be one the P2P link is not in.
        for name in [
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.fedoraproject.FirewallD1.Exception",
        ] {
            assert!(bound_zone(Err(method_error(name))).is_err(), "{name}");
        }
    }

    #[test]
    fn lease_cleans_only_its_ports() {
        for text in [
            "public\n22 tcp\n",
            "public\n7236 udp\n",
            "public\n7236 tcp extra\n",
            "public\n7236 tcp\n7236 tcp\n",
        ] {
            assert!(
                FirewallLease::from_file(text).is_none(),
                "accepted {text:?}"
            );
        }
    }
}
