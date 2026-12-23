//! Opening the WFD ports in firewalld for the length of a Miracast session.
//!
//! firewalld is usually active on Manjaro/BigLinux, and without these rules the
//! receiver cannot reach TCP 7236 and the cast fails silently.
//!
//! - The rules are runtime only: a reboot or `firewall-cmd --reload` discards
//!   them, and nothing is written to the permanent configuration.
//! - They go in the P2P interface's zone, not the whole machine.
//! - Without firewalld (ufw, raw nftables, no firewall) everything is a no-op.
//! - The open rules are recorded on disk until released, so a run that dies
//!   without releasing them (crash, `SIGKILL`) does not leave the ports open
//!   until the next reboot: the next run closes them first ([`release_stale`]).

use std::path::PathBuf;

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

/// The rules applied, so they can be undone exactly as they were made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallLease {
    zone: String,
    ports: Vec<(String, String)>,
}

impl FirewallLease {
    /// No rules applied (firewalld absent): `release` does nothing.
    pub fn noop() -> Self {
        Self {
            zone: String::new(),
            ports: Vec::new(),
        }
    }

    pub fn is_noop(&self) -> bool {
        self.ports.is_empty()
    }

    /// The on-disk form: the zone, then one `port protocol` per line.
    fn to_file(&self) -> String {
        let mut out = format!("{}\n", self.zone);
        for (port, proto) in &self.ports {
            out.push_str(port);
            out.push(' ');
            out.push_str(proto);
            out.push('\n');
        }
        out
    }

    /// Reads back what [`Self::to_file`] wrote; `None` if the file makes no
    /// sense (there is nothing safe to do with a half-written zone name).
    ///
    /// Only the WFD ports are accepted: the record is a file anyone with the
    /// user's rights can edit, and it must not be able to close other rules.
    fn from_file(contents: &str) -> Option<Self> {
        let mut lines = contents.lines();
        let zone = lines.next()?.trim();
        if zone.is_empty() {
            return None;
        }
        let known = wfd_ports();
        let ports = lines
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut parts = line.split_whitespace();
                let rule = (parts.next()?.to_string(), parts.next()?.to_string());
                (parts.next().is_none() && known.contains(&rule)).then_some(rule)
            })
            .collect::<Option<Vec<_>>>()?;
        if ports.len() > 2 || (ports.len() == 2 && ports[0] == ports[1]) {
            return None;
        }
        Some(Self {
            zone: zone.to_string(),
            ports,
        })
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

/// Forgets `released` if it is still the lease on record: another operation
/// may have written a different one since.
fn forget_released(released: &FirewallLease) {
    let kept = lease_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .as_deref()
        .and_then(FirewallLease::from_file);
    if kept.as_ref() == Some(released) {
        forget();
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

async fn close_stale(conn: &Connection, lease: FirewallLease) -> Option<FirewallLease> {
    tracing::info!(zone = %lease.zone, "closing firewall ports left open by a previous run");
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

/// Opens the WFD ports in the zone of `interface`, the P2P link's name (e.g.
/// `p2p-wlan0-0`). Returns the "lease" to hand to [`release`].
///
/// # Errors
///
/// A missing firewalld is not an error. It fails when firewalld cannot say
/// which zone the interface is in or keeps a previous run's ports open in
/// another one, or on an error while applying a rule, after undoing the rules
/// this call had applied.
pub async fn ensure_ports_open(interface: &str) -> Result<FirewallLease> {
    let _operation = OPERATION.lock().await;
    let Some(conn) = connect().await else {
        return Ok(FirewallLease::noop());
    };
    let left = match on_record(recorded).await.flatten() {
        Some(stale) => close_stale(&conn, stale).await,
        None => None,
    };
    open(&conn, interface, left).await
}

/// `left` is what a previous run opened and could not be closed: the record
/// holds one lease, so the new one takes those ports over.
async fn open(
    conn: &Connection,
    interface: &str,
    left: Option<FirewallLease>,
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

    let mut lease = match left {
        Some(left) if left.zone == zone => left,
        Some(left) => {
            return Err(NdError::Network(format!(
                "firewalld still has the ports of an earlier cast open in the zone {}",
                left.zone
            )));
        }
        None => FirewallLease {
            zone,
            ports: Vec::new(),
        },
    };
    for (port, proto) in wfd_ports() {
        let zone = &lease.zone;
        // Already open by the user's configuration? Then it is not ours to close.
        let opened = match zone_proxy.query_port(zone, &port, &proto).await {
            Ok(true) => {
                tracing::debug!(%zone, %port, %proto, "port was already open");
                continue;
            }
            Ok(false) => zone_proxy
                .add_port(zone, &port, &proto, 0)
                .await
                .map_err(|err| format!("firewalld could not open {port}/{proto}: {err}")),
            Err(err) => Err(format!("firewalld queryPort failed: {err}")),
        };
        if let Err(message) = opened {
            close(conn, lease).await;
            return Err(NdError::Network(message));
        }
        tracing::info!(%zone, %port, %proto, "port opened in firewalld");
        let rule = (port, proto);
        if !lease.ports.contains(&rule) {
            lease.ports.push(rule);
        }
        // Recorded after each rule, so a crash between the two leaves the
        // first one on record.
        let record = lease.clone();
        on_record(move || remember(&record)).await;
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

/// Closes the ports of `lease` and returns those still open, if any.
async fn close(conn: &Connection, lease: FirewallLease) -> Option<FirewallLease> {
    let zone_proxy = match FirewallZoneProxy::new(conn).await {
        Ok(proxy) => proxy,
        Err(err) => {
            tracing::warn!(%err, zone = %lease.zone, "firewalld unreachable; ports left open for the next run");
            return Some(lease);
        }
    };

    let mut left = Vec::new();
    for (port, proto) in &lease.ports {
        // A reload may already have removed the runtime rule. Absence is a
        // successful cleanup, unlike a failed query or permission denial.
        match zone_proxy.query_port(&lease.zone, port, proto).await {
            Ok(false) => continue,
            Ok(true) => {}
            Err(err) => {
                left.push((port.clone(), proto.clone()));
                tracing::warn!(zone = %lease.zone, %port, %proto, %err, "could not verify firewall cleanup");
                continue;
            }
        }
        match zone_proxy.remove_port(&lease.zone, port, proto).await {
            Ok(_) => tracing::info!(zone = %lease.zone, %port, %proto, "port closed"),
            Err(err) => {
                left.push((port.clone(), proto.clone()));
                tracing::warn!(zone = %lease.zone, %port, %proto, %err, "failed to close the port; retaining lease");
            }
        }
    }
    if left.is_empty() {
        on_record(move || forget_released(&lease)).await;
        return None;
    }
    Some(FirewallLease {
        zone: lease.zone,
        ports: left,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn lease_record_round_trips() {
        let lease = FirewallLease {
            zone: "public".into(),
            ports: wfd_ports().to_vec(),
        };
        assert_eq!(FirewallLease::from_file(&lease.to_file()), Some(lease));
        assert_eq!(FirewallLease::from_file(""), None);
        assert_eq!(FirewallLease::from_file("\n7236 tcp\n"), None);
        assert_eq!(FirewallLease::from_file("public\n7236\n"), None);
        assert_eq!(
            FirewallLease::from_file("home\n"),
            Some(FirewallLease {
                zone: "home".into(),
                ports: Vec::new(),
            })
        );
    }

    /// A zone's open ports; closing `stuck` is refused.
    struct Zone {
        open: Vec<String>,
        stuck: bool,
    }

    #[zbus::interface(name = "org.fedoraproject.FirewallD1.zone")]
    impl Zone {
        #[zbus(name = "getZoneOfInterface")]
        fn zone_of(&self, _interface: &str) -> &str {
            "trusted"
        }
        #[zbus(name = "queryPort")]
        fn query(&self, _zone: &str, port: String, _protocol: &str) -> bool {
            self.open.contains(&port)
        }
        #[zbus(name = "addPort")]
        fn add(&mut self, zone: String, port: String, _protocol: &str, _timeout: i32) -> String {
            self.open.push(port);
            zone
        }
        #[zbus(name = "removePort")]
        fn remove(
            &mut self,
            zone: String,
            port: &str,
            _protocol: &str,
        ) -> zbus::fdo::Result<String> {
            if self.stuck {
                return Err(zbus::fdo::Error::AccessDenied("refused".into()));
            }
            self.open.retain(|open| open != port);
            Ok(zone)
        }
    }

    #[tokio::test]
    async fn only_opened_ports_are_closed() {
        const PATH: &str = "/org/fedoraproject/FirewallD1";
        let rtsp = RTSP_PORT.to_string();
        let (client, service) = crate::tests::stand_in_bus(|bus| {
            let open = vec![rtsp.clone()];
            bus.serve_at(PATH, Zone { open, stuck: true })
        })
        .await;
        let zone = service.object_server().interface::<_, Zone>(PATH);
        let zone = zone.await.unwrap();

        let lease = open(&client, "p2p-wlan0-0", None).await.unwrap();
        assert_eq!(zone.get().await.open.len(), 2);
        assert_eq!(recorded(), Some(lease.clone()));

        let left = close(&client, lease.clone()).await;
        assert_eq!(left.as_ref(), Some(&lease));
        assert_eq!(recorded(), Some(lease.clone()), "forgot a port left open");

        let elsewhere = left.clone().map(|left| FirewallLease {
            zone: "public".into(),
            ..left
        });
        assert!(open(&client, "p2p-wlan0-0", elsewhere).await.is_err());
        assert_eq!(recorded(), Some(lease.clone()), "forgot a port left open");
        // The next cast finds the port open, and it is still ours to close.
        let taken_over = open(&client, "p2p-wlan0-0", left).await.unwrap();
        assert_eq!(taken_over, lease);

        zone.get_mut().await.stuck = false;
        assert_eq!(close(&client, taken_over).await, None);
        assert_eq!(zone.get().await.open, [rtsp], "the person's own rule");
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
        let result = ensure_ports_open("p2p-wlan0-0").await;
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
