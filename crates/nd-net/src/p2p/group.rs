//! Forming a Wi-Fi Direct group with a receiver and tearing it down.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use zbus::proxy::CacheProperties;
use zbus::{ObjectPath, OwnedObjectPath, Variant};

use nd_core::{NdError, Result};

use super::{GROUP_STATE_POLL, P2pDevice, WFD_SOURCE_IES, classify, is_gone};
use crate::networkmanager::{ActiveConnectionProxy, DeviceProxy, Ip4ConfigProxy};

/// The state of a NetworkManager active connection (`NMActiveConnectionState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveState {
    Unknown,
    Activating,
    Activated,
    Deactivating,
    Deactivated,
}

impl From<u32> for ActiveState {
    fn from(v: u32) -> Self {
        match v {
            1 => ActiveState::Activating,
            2 => ActiveState::Activated,
            3 => ActiveState::Deactivating,
            4 => ActiveState::Deactivated,
            _ => ActiveState::Unknown,
        }
    }
}

/// Our IPv4 address on a Wi-Fi Direct link and the length of its prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkAddress {
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

impl LinkAddress {
    /// Whether `peer` is in the link's subnet.
    pub fn contains(&self, peer: IpAddr) -> bool {
        let IpAddr::V4(peer) = peer else {
            return false;
        };
        let host_bits = 32u32.saturating_sub(u32::from(self.prefix));
        let mask = u32::MAX.checked_shl(host_bits).unwrap_or(0);
        u32::from(self.ip) & mask == u32::from(peer) & mask
    }
}

/// Did NetworkManager refuse a teardown because the group already went down?
///
/// Any other refusal (a policy denial, a bus failure) leaves the group up and
/// has to reach the caller.
fn already_inactive(e: &zbus::Error) -> bool {
    is_gone(e) || crate::is_reply_named(e, &["org.freedesktop.NetworkManager.ConnectionNotActive"])
}

impl P2pDevice {
    /// Forms a Wi-Fi Direct group with the peer (a Miracast sink) by
    /// activating a `wifi-p2p` connection with us in the WFD source role.
    /// Returns the active connection's path (follow it with
    /// [`active_state`](Self::active_state)).
    ///
    /// # Errors
    ///
    /// `peer_path` is no object path, or NetworkManager refuses the connection.
    pub async fn connect(&self, peer_path: &str) -> Result<OwnedObjectPath> {
        let mut connection: HashMap<&str, Variant<'_>> = HashMap::new();
        connection.insert("type", Variant::from("wifi-p2p"));
        connection.insert("id", Variant::from("BigNetScreen Miracast"));
        if let Some(user) = current_username() {
            connection.insert("permissions", Variant::from(vec![format!("user:{user}:")]));
        }

        let mut wifi_p2p: HashMap<&str, Variant<'_>> = HashMap::new();
        wifi_p2p.insert("wfd-ies", Variant::from(WFD_SOURCE_IES.to_vec()));

        // Never route through this connection: it is only the P2P link for
        // the cast. Without `never-default`, the machine's normal traffic
        // would start trying to leave over the link to the TV.
        let mut ipv4: HashMap<&str, Variant<'_>> = HashMap::new();
        ipv4.insert("method", Variant::from("auto"));
        ipv4.insert("never-default", Variant::from(true));

        let mut ipv6: HashMap<&str, Variant<'_>> = HashMap::new();
        ipv6.insert("method", Variant::from("auto"));
        ipv6.insert("never-default", Variant::from(true));
        ipv6.insert("may-fail", Variant::from(true));

        let mut settings: HashMap<&str, HashMap<&str, Variant<'_>>> = HashMap::new();
        settings.insert("connection", connection);
        settings.insert("wifi-p2p", wifi_p2p);
        settings.insert("ipv4", ipv4);
        settings.insert("ipv6", ipv6);

        let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
        options.insert("bind-activation", Variant::from("dbus-client"));
        options.insert("persist", Variant::from("volatile"));

        let peer = ObjectPath::try_from(peer_path).map_err(NdError::network)?;

        let (_conn_path, active, _result) = self
            .nm
            .add_and_activate_connection2(settings, &self.path.as_ref(), &peer, options)
            .await
            .map_err(|e| classify(e, "AddAndActivateConnection2"))?;

        Ok(active)
    }

    /// Tears down the P2P group.
    ///
    /// # Errors
    ///
    /// NetworkManager refuses. A group already gone is not an error.
    pub async fn disconnect(&self, active: &OwnedObjectPath) -> Result<()> {
        match self.nm.deactivate_connection(&active.as_ref()).await {
            Ok(()) => Ok(()),
            Err(e) if already_inactive(&e) => Ok(()),
            Err(e) => Err(classify(e, "DeactivateConnection")),
        }
    }

    async fn active_proxy(&self, active: &OwnedObjectPath) -> Result<ActiveConnectionProxy<'_>> {
        ActiveConnectionProxy::builder(&self.conn)
            .path(active.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(NdError::network)
    }

    /// Reads an active connection's state, `Deactivated` when the object
    /// vanished (the connection dropped, common on the Realtek driver). Other
    /// D-Bus errors are propagated, so a dropped group stays distinct from a
    /// bus in trouble.
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] for a D-Bus failure other than the object being
    /// gone.
    pub async fn active_state(&self, active: &OwnedObjectPath) -> Result<ActiveState> {
        let proxy = match self.active_proxy(active).await {
            Ok(p) => p,
            Err(_) => return Ok(ActiveState::Deactivated),
        };
        match proxy.state().await {
            Ok(state) => Ok(ActiveState::from(state)),
            // The object was removed: the connection really did end.
            Err(e) if is_gone(&e) => Ok(ActiveState::Deactivated),
            Err(e) => Err(NdError::network(e)),
        }
    }

    /// The local IPv4 addresses assigned to an active connection (our IP on
    /// the P2P link, where the WFD RTSP server will listen).
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] for a D-Bus failure. A connection already gone has
    /// no addresses.
    pub async fn addresses(&self, active: &OwnedObjectPath) -> Result<Vec<LinkAddress>> {
        let ac = self.active_proxy(active).await?;
        // The Realtek driver can drop the group between reading the state and
        // this call: there is no address yet, and the caller tries again.
        let ip4 = match ac.ip4_config().await {
            Ok(path) => path,
            Err(e) if is_gone(&e) => return Ok(Vec::new()),
            Err(e) => return Err(NdError::network(e)),
        };
        if ip4.as_str() == "/" {
            return Ok(Vec::new());
        }

        let ip4_proxy = Ip4ConfigProxy::builder(&self.conn)
            .path(ip4)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(NdError::network)?;
        let address_data = match ip4_proxy.address_data().await {
            Ok(address_data) => address_data,
            Err(e) if is_gone(&e) => return Ok(Vec::new()),
            Err(e) => return Err(NdError::network(e)),
        };

        let mut addresses = Vec::new();
        for entry in &address_data {
            let text = entry
                .get("address")
                .and_then(|value| String::try_from(value.clone()).ok());
            let prefix = entry
                .get("prefix")
                .and_then(|value| u32::try_from(value.clone()).ok());
            let ip = text
                .as_deref()
                .and_then(|text| text.parse::<Ipv4Addr>().ok());
            match (ip, prefix.and_then(|prefix| u8::try_from(prefix).ok())) {
                (Some(ip), Some(prefix)) if prefix <= 32 => {
                    addresses.push(LinkAddress { ip, prefix });
                }
                _ => tracing::warn!(?text, ?prefix, "invalid address from NM"),
            }
        }
        Ok(addresses)
    }

    /// The P2P group's network interface name (e.g. `p2p-wlan0-0`), so that
    /// firewalld opens the port on that link only.
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] for a D-Bus failure. A connection already gone has
    /// no interface.
    pub async fn interface(&self, active: &OwnedObjectPath) -> Result<Option<String>> {
        let ac = self.active_proxy(active).await?;
        let devices = match ac.devices().await {
            Ok(devices) => devices,
            Err(e) if is_gone(&e) => return Ok(None),
            Err(e) => return Err(NdError::network(e)),
        };
        for dev in devices {
            let device = DeviceProxy::builder(&self.conn)
                .path(dev)
                .cache_properties(CacheProperties::No)
                .build()
                .await
                .map_err(NdError::network)?;
            // `IpInterface` is the link's real name; `Interface` serves as a
            // fallback while the device is still coming up.
            let read = async {
                match device.ip_interface().await? {
                    name if name.is_empty() => device.interface().await,
                    name => Ok(name),
                }
            };
            match read.await {
                Ok(name) if name.is_empty() => {}
                Ok(name) => return Ok(Some(name)),
                Err(e) if is_gone(&e) => {}
                Err(e) => return Err(NdError::network(e)),
            }
        }
        Ok(None)
    }

    /// How long to let NetworkManager finish removing an activation.
    ///
    /// The object leaves the bus within about a second, and a new activation
    /// started before that inherits the removal.
    const TEARDOWN_SETTLE: Duration = Duration::from_secs(2);

    /// Forms the group and waits until there is a usable local IP, retrying
    /// because the Realtek driver often drops the group right after forming it.
    ///
    /// # Errors
    ///
    /// Those of [`Self::connect_and_wait_cancelled`], except the cancellation.
    pub async fn connect_and_wait(
        &self,
        peer_path: &str,
        attempts: u32,
        per_attempt: Duration,
    ) -> Result<(OwnedObjectPath, LinkAddress)> {
        let (_tx, mut cancel) = tokio::sync::watch::channel(false);
        self.connect_and_wait_cancelled(peer_path, attempts, per_attempt, &mut cancel)
            .await
    }

    /// [`Self::connect_and_wait`] that gives up, tearing the group down, once
    /// `cancel` turns true or its sender is dropped.
    ///
    /// # Errors
    ///
    /// [`NdError::Cancelled`] once cancelled, otherwise the last attempt's
    /// failure.
    pub async fn connect_and_wait_cancelled(
        &self,
        peer_path: &str,
        attempts: u32,
        per_attempt: Duration,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<(OwnedObjectPath, LinkAddress)> {
        let mut last = NdError::Network("could not form the P2P group".into());

        for attempt in 1..=attempts.max(1) {
            if *cancel.borrow() {
                return Err(NdError::Cancelled);
            }
            tracing::info!(attempt, "forming the Wi-Fi Direct group");
            let active = match self.connect(peer_path).await {
                Ok(a) => a,
                Err(e) => {
                    // Logged per attempt: "the receiver did not answer" and
                    // "the card refused" call for opposite actions.
                    tracing::warn!(attempt, err = %e, "could not start the group");
                    last = e;
                    continue;
                }
            };

            let failure = match self.wait_for_address(&active, per_attempt, cancel).await {
                Ok(ip) => return Ok((active, ip)),
                Err(failure) => failure,
            };
            if let Err(err) = self.disconnect(&active).await {
                tracing::warn!(%err, "could not tear down the Wi-Fi Direct group");
            }
            if matches!(failure, NdError::Cancelled) {
                return Err(failure);
            }
            tracing::warn!(attempt, err = %failure, "the Wi-Fi Direct group attempt failed");
            last = failure;
            // A group requested while the old activation is still being removed
            // would follow an object about to disappear.
            if cancelled_during(cancel, Self::TEARDOWN_SETTLE).await {
                return Err(NdError::Cancelled);
            }
        }

        Err(last)
    }

    /// Watches one activation until it has a local address, for at most
    /// `per_attempt`; leaves tearing it down to the caller.
    async fn wait_for_address(
        &self,
        active: &OwnedObjectPath,
        per_attempt: Duration,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<LinkAddress> {
        let deadline = tokio::time::Instant::now() + per_attempt;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(NdError::Network(
                    "the Wi-Fi Direct group was not ready in time".into(),
                ));
            }
            if cancelled_during(cancel, GROUP_STATE_POLL).await {
                return Err(NdError::Cancelled);
            }

            // NetworkManager removes the object as it tears an activation down,
            // and then answers `UnknownMethod`: this attempt failed and the
            // caller tries again.
            let state = self.active_state(active).await.map_err(|err| {
                NdError::Network(format!(
                    "the Wi-Fi Direct group disappeared while it was being formed: {err}"
                ))
            })?;
            match state {
                ActiveState::Activated => {
                    let addresses = self.addresses(active).await.map_err(|err| {
                        NdError::Network(format!(
                            "the Wi-Fi Direct group disappeared before it had an address: {err}"
                        ))
                    })?;
                    if let Some(link) = addresses.into_iter().next() {
                        tracing::info!(ip = %link.ip, link.prefix, "P2P group formed");
                        return Ok(link);
                    }
                    // Activated but no DHCP yet: keep waiting.
                }
                ActiveState::Deactivated => {
                    return Err(NdError::Network(
                        "the Wi-Fi Direct group dropped right after being formed \
                         (a known instability on Realtek cards)"
                            .into(),
                    ));
                }
                ActiveState::Unknown | ActiveState::Activating | ActiveState::Deactivating => {}
            }
        }
    }
}

/// Waits `duration` unless `cancel` asks to stop first; `true` means stop. A
/// dropped sender also means stop, as nobody is left to use the group.
async fn cancelled_during(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    duration: Duration,
) -> bool {
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        if *cancel.borrow_and_update() {
            return true;
        }
        tokio::select! {
            _ = &mut sleep => return false,
            changed = cancel.changed() => if changed.is_err() {
                return true;
            }
        }
    }
}

/// The current user's name, from `/etc/passwd` when a service manager leaves
/// `$USER` out. With no name the connection carries no permissions, which
/// NetworkManager accepts.
fn current_username() -> Option<String> {
    if let Ok(user) = std::env::var("USER")
        && !user.is_empty()
    {
        return Some(user);
    }
    if let Ok(user) = std::env::var("LOGNAME")
        && !user.is_empty()
    {
        return Some(user);
    }
    // A last resort with no extra dependency: resolve the uid in /etc/passwd.
    let uid = current_uid();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _passwd = fields.next()?;
        let entry_uid: u32 = fields.next()?.parse().ok()?;
        (entry_uid == uid).then(|| name.to_string())
    })
}

/// `getuid(2)` without pulling the `libc` crate into the dependency graph.
fn current_uid() -> u32 {
    // getuid takes no arguments, touches no memory and cannot fail, so
    // declaring it safe holds for every call.
    unsafe extern "C" {
        safe fn getuid() -> u32;
    }
    getuid()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networkmanager::{NetworkManagerProxy, WifiP2pProxy};
    use crate::tests::{method_error, stand_in_bus};
    use tokio::sync::watch;
    use zbus::OwnedVariant;

    type Fields = HashMap<String, OwnedVariant>;

    const NETWORK_MANAGER: &str = "/org/freedesktop/NetworkManager";
    const RECEIVER: &str = "/org/freedesktop/NetworkManager/WifiP2PPeer/1";

    fn object(path: &str) -> OwnedObjectPath {
        path.try_into().unwrap()
    }

    /// Forms its first group at `/a/1`, the second at `/a/2`; `cancel` is the
    /// person giving up as soon as it starts one.
    struct NetworkManager {
        asked: Vec<(HashMap<String, Fields>, Fields)>,
        ended: Vec<OwnedObjectPath>,
        cancel: Option<watch::Sender<bool>>,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl NetworkManager {
        fn add_and_activate_connection2(
            &mut self,
            connection: HashMap<String, Fields>,
            _device: OwnedObjectPath,
            specific_object: OwnedObjectPath,
            options: Fields,
        ) -> (OwnedObjectPath, OwnedObjectPath, Fields) {
            assert_eq!(specific_object, object(RECEIVER));
            self.asked.push((connection, options));
            if let Some(cancel) = &self.cancel {
                cancel.send_replace(true);
            }
            let group = object(&format!("/a/{}", self.asked.len()));
            (object("/s/1"), group, Fields::new())
        }

        fn deactivate_connection(&mut self, active: OwnedObjectPath) {
            self.ended.push(active);
        }
    }

    struct Group(ActiveState);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
    impl Group {
        #[zbus(property)]
        fn state(&self) -> u32 {
            match self.0 {
                ActiveState::Activated => 2,
                _ => 4,
            }
        }
        #[zbus(property)]
        fn ip4_config(&self) -> OwnedObjectPath {
            object("/ip/link")
        }
    }

    struct Link;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.IP4Config")]
    impl Link {
        #[zbus(property)]
        fn address_data(&self) -> Vec<HashMap<String, Variant<'static>>> {
            vec![HashMap::from([
                ("address".into(), "10.42.0.1".into()),
                ("prefix".into(), 24u32.into()),
            ])]
        }
    }

    /// A Wi-Fi Direct device whose first group drops at once, and the bus of
    /// its [`NetworkManager`].
    async fn stand_in(cancel: Option<watch::Sender<bool>>) -> (P2pDevice, zbus::Connection) {
        let nm = NetworkManager {
            asked: Vec::new(),
            ended: Vec::new(),
            cancel,
        };
        let (client, service) = stand_in_bus(|bus| {
            bus.serve_at(NETWORK_MANAGER, nm)
                .serve_at("/a/1", Group(ActiveState::Deactivated))
                .serve_at("/a/2", Group(ActiveState::Activated))
                .serve_at("/ip/link", Link)
        })
        .await;
        let path = object("/d/p2p");
        let device = P2pDevice {
            p2p: WifiP2pProxy::builder(&client)
                .path(path.clone())
                .cache_properties(CacheProperties::No)
                .build()
                .await
                .unwrap(),
            nm: NetworkManagerProxy::new(&client).await.unwrap(),
            conn: client,
            path,
        };
        (device, service)
    }

    /// The computer's own traffic never leaves through the receiver, and no
    /// saved connection stays behind.
    #[tokio::test]
    async fn group_is_only_the_link_to_the_receiver() {
        let (device, service) = stand_in(None).await;
        device.connect(RECEIVER).await.unwrap();
        let objects = service.object_server();
        let nm = objects.interface::<_, NetworkManager>(NETWORK_MANAGER);
        let nm = nm.await.unwrap();
        let (settings, options) = &nm.get().await.asked[0];
        for family in ["ipv4", "ipv6"] {
            let never_default = bool::try_from(&settings[family]["never-default"]);
            assert!(never_default.unwrap(), "{family}");
        }
        let elements = settings["wifi-p2p"]["wfd-ies"].try_clone().unwrap();
        assert_eq!(Vec::<u8>::try_from(elements).unwrap(), WFD_SOURCE_IES);
        assert_eq!(<&str>::try_from(&options["persist"]).unwrap(), "volatile");
    }

    #[tokio::test]
    async fn cancelled_group_is_torn_down() {
        let (person, mut cancel) = watch::channel(false);
        let (device, service) = stand_in(Some(person)).await;
        let minute = Duration::from_secs(60);
        let formed = device.connect_and_wait_cancelled(RECEIVER, 3, minute, &mut cancel);
        assert!(matches!(formed.await, Err(NdError::Cancelled)));
        let objects = service.object_server();
        let nm = objects.interface::<_, NetworkManager>(NETWORK_MANAGER);
        let nm = nm.await.unwrap();
        assert_eq!(nm.get().await.asked.len(), 1);
        assert_eq!(nm.get().await.ended, [object("/a/1")]);
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_group_is_formed_again() {
        let (device, service) = stand_in(None).await;
        let minute = Duration::from_secs(60);
        let (group, link) = device.connect_and_wait(RECEIVER, 2, minute).await.unwrap();
        assert_eq!(group, object("/a/2"));
        assert_eq!(link.ip, Ipv4Addr::new(10, 42, 0, 1));
        assert_eq!(link.prefix, 24);
        let objects = service.object_server();
        let nm = objects.interface::<_, NetworkManager>(NETWORK_MANAGER);
        let nm = nm.await.unwrap();
        assert_eq!(nm.get().await.ended, [object("/a/1")]);
    }

    #[test]
    fn torn_down_means_already_down() {
        assert!(already_inactive(&method_error(
            "org.freedesktop.NetworkManager.ConnectionNotActive"
        )));
        assert!(already_inactive(&method_error(
            "org.freedesktop.DBus.Error.UnknownObject"
        )));
        // A refusal leaves the group up; reporting success would hide it.
        assert!(!already_inactive(&method_error(
            "org.freedesktop.NetworkManager.PermissionDenied"
        )));
        assert!(!already_inactive(&method_error(
            "org.freedesktop.DBus.Error.AccessDenied"
        )));
    }

    #[test]
    fn link_subnet_membership() {
        let link = LinkAddress {
            ip: Ipv4Addr::new(192, 168, 49, 1),
            prefix: 24,
        };
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        assert!(link.contains(ip("192.168.49.200")));
        assert!(!link.contains(ip("192.168.50.1")));
        assert!(!link.contains(ip("192.168.1.66")));
        assert!(!link.contains(ip("fe80::1")));

        let host = LinkAddress { prefix: 32, ..link };
        assert!(host.contains(ip("192.168.49.1")));
        assert!(!host.contains(ip("192.168.49.2")));
        let any = LinkAddress { prefix: 0, ..link };
        assert!(any.contains(ip("10.0.0.1")));
    }

    #[tokio::test]
    async fn dropped_sender_ends_wait() {
        let (sender, mut cancel) = tokio::sync::watch::channel(false);
        drop(sender);
        let wait = cancelled_during(&mut cancel, Duration::from_millis(200));
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), wait).await,
            Ok(true)
        );
    }

    #[tokio::test]
    async fn wait_ends_early_on_cancel() {
        let (sender, mut cancel) = tokio::sync::watch::channel(false);
        assert!(!cancelled_during(&mut cancel, Duration::from_millis(10)).await);
        sender.send_replace(true);
        assert!(cancelled_during(&mut cancel, Duration::from_secs(60)).await);
    }

    #[test]
    fn active_state_mapping() {
        assert_eq!(ActiveState::from(0), ActiveState::Unknown);
        assert_eq!(ActiveState::from(1), ActiveState::Activating);
        assert_eq!(ActiveState::from(2), ActiveState::Activated);
        assert_eq!(ActiveState::from(3), ActiveState::Deactivating);
        assert_eq!(ActiveState::from(4), ActiveState::Deactivated);
        assert_eq!(ActiveState::from(99), ActiveState::Unknown);
    }
}
