//! NetworkManager's D-Bus interfaces, and the LAN addresses it reports.
//!
//! Shared by Wi-Fi Direct ([`crate::p2p`]) and by DLNA discovery, which binds
//! one SSDP source per active LAN connection.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use zbus::Connection;
use zbus::proxy::CacheProperties;
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager"
)]
pub(crate) trait NetworkManager {
    fn get_all_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    #[zbus(property)]
    fn active_connections(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    fn add_and_activate_connection2(
        &self,
        connection: HashMap<&str, HashMap<&str, Variant<'_>>>,
        device: &ObjectPath<'_>,
        specific_object: &ObjectPath<'_>,
        options: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<(
        OwnedObjectPath,
        OwnedObjectPath,
        HashMap<String, OwnedVariant>,
    )>;

    fn deactivate_connection(&self, active: &ObjectPath<'_>) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Device",
    default_service = "org.freedesktop.NetworkManager"
)]
pub(crate) trait Device {
    #[zbus(property)]
    fn device_type(&self) -> zbus::Result<u32>;

    #[zbus(property)]
    fn ip_interface(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn interface(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Device.WifiP2P",
    default_service = "org.freedesktop.NetworkManager"
)]
pub(crate) trait WifiP2p {
    fn start_find(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;

    fn stop_find(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn peers(&self) -> zbus::Result<Vec<OwnedObjectPath>>;

    #[zbus(signal)]
    fn peer_added(&self, peer: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    fn peer_removed(&self, peer: OwnedObjectPath) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.WifiP2PPeer",
    default_service = "org.freedesktop.NetworkManager"
)]
pub(crate) trait WifiP2pPeer {
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn hw_address(&self) -> zbus::Result<String>;

    #[zbus(property, name = "WfdIEs")]
    fn wfd_ies(&self) -> zbus::Result<Vec<u8>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.Connection.Active",
    default_service = "org.freedesktop.NetworkManager"
)]
pub(crate) trait ActiveConnection {
    #[zbus(property, name = "Type")]
    fn connection_type(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;

    #[zbus(property)]
    fn ip4_config(&self) -> zbus::Result<OwnedObjectPath>;

    #[zbus(property)]
    fn devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.NetworkManager.IP4Config",
    default_service = "org.freedesktop.NetworkManager"
)]
pub(crate) trait Ip4Config {
    #[zbus(property)]
    fn address_data(&self) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;

    #[zbus(property)]
    fn gateway(&self) -> zbus::Result<String>;
}

/// `NM_ACTIVE_CONNECTION_STATE_ACTIVATED`.
const CONNECTION_ACTIVATED: u32 = 2;

/// One IPv4 source per active LAN connection, including non-default routes.
///
/// Read on each SSDP sweep to follow Wi-Fi/Ethernet changes, over one
/// system-bus connection kept for as long as this value lives. What a
/// connection is gets asked once it is up, and only its address, which a DHCP
/// server may change, on every sweep: a desktop with containers has many
/// connections, and few of them are networks to search.
#[derive(Default)]
pub struct LanAddresses {
    nm: Option<NetworkManagerProxy<'static>>,
    /// The connections that are up, with the network of those a receiver may
    /// be on.
    up: HashMap<OwnedObjectPath, Option<Network>>,
}

/// This computer's address on one network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LanAddress {
    pub ip: Ipv4Addr,
    pub reach: Reach,
}

/// Where a network leads, the likeliest to hold a receiver first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// Out through a gateway.
    Routed,
    /// Only to what is on it: a cable or a Wi-Fi without a gateway.
    Local,
    /// Only to the containers or virtual machines of a bridge.
    Bridge,
}

struct Network {
    /// Its IPv4 configuration.
    config: OwnedObjectPath,
    reach: Reach,
}

impl LanAddresses {
    /// The addresses, those of a network with a gateway first.
    ///
    /// # Errors
    ///
    /// NetworkManager is not on the system bus or does not list its
    /// connections.
    pub async fn read(&mut self) -> zbus::Result<Vec<LanAddress>> {
        let nm = match self
            .nm
            .as_ref()
            .filter(|nm| !nm.inner().connection().is_closed())
        {
            Some(nm) => nm.clone(),
            None => {
                let conn = Connection::system().await?;
                self.nm.insert(network_manager(&conn).await?).clone()
            }
        };
        let conn = nm.inner().connection();
        let mut active = nm.active_connections().await?;
        active.truncate(64);
        self.up.retain(|path, _| active.contains(path));

        let mut addresses: Vec<LanAddress> = Vec::new();
        for path in active {
            // One disappearing connection must not hide the other active
            // networks: it is looked at again on the next sweep.
            if !self.up.contains_key(&path)
                && let Ok(Some(network)) = lan_network(conn, &path).await
            {
                self.up.insert(path.clone(), network);
            }
            let Some(Some(network)) = self.up.get(&path) else {
                continue;
            };
            match lan_address(conn, &network.config).await {
                Ok(Some(ip)) => match addresses.iter_mut().find(|listed| listed.ip == ip) {
                    Some(listed) => listed.reach = listed.reach.min(network.reach),
                    None => addresses.push(LanAddress {
                        ip,
                        reach: network.reach,
                    }),
                },
                Ok(None) => {}
                Err(_) => {
                    self.up.remove(&path);
                }
            }
        }
        addresses.sort_by_key(|address| address.reach);
        Ok(addresses)
    }
}

async fn network_manager(conn: &Connection) -> zbus::Result<NetworkManagerProxy<'static>> {
    NetworkManagerProxy::builder(conn)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

/// The network of the connection at `path`, `Some(None)` when no receiver is
/// searched for on its kind, and `None` while it is not up.
async fn lan_network(
    conn: &Connection,
    path: &OwnedObjectPath,
) -> zbus::Result<Option<Option<Network>>> {
    let active = ActiveConnectionProxy::builder(conn)
        .path(path)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    // Tunnels and loopback must not divert LAN discovery onto a VPN.
    let kind = active.connection_type().await?;
    if !matches!(
        kind.as_str(),
        "802-3-ethernet" | "802-11-wireless" | "bridge" | "bond" | "vlan"
    ) {
        return Ok(Some(None));
    }
    if active.state().await? != CONNECTION_ACTIVATED {
        return Ok(None);
    }
    let config = active.ip4_config().await?;
    let gateway = ip4_config(conn, &config).await?.gateway().await?;
    let reach = match kind.as_str() {
        _ if !gateway.is_empty() => Reach::Routed,
        "bridge" => Reach::Bridge,
        _ => Reach::Local,
    };
    Ok(Some(Some(Network { config, reach })))
}

async fn ip4_config<'a>(
    conn: &Connection,
    path: &'a OwnedObjectPath,
) -> zbus::Result<Ip4ConfigProxy<'a>> {
    Ip4ConfigProxy::builder(conn)
        .path(path)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

async fn lan_address(
    conn: &Connection,
    config: &OwnedObjectPath,
) -> zbus::Result<Option<Ipv4Addr>> {
    let ip4 = ip4_config(conn, config).await?;
    Ok(ip4.address_data().await?.iter().take(64).find_map(|entry| {
        let address: Ipv4Addr = <&str>::try_from(entry.get("address")?).ok()?.parse().ok()?;
        (!address.is_loopback() && !address.is_unspecified() && !address.is_multicast())
            .then_some(address)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::stand_in_bus;

    struct ActiveConnections(Vec<&'static str>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl ActiveConnections {
        #[zbus(property)]
        fn active_connections(&self) -> Vec<OwnedObjectPath> {
            let paths = self.0.iter();
            paths.map(|path| (*path).try_into().unwrap()).collect()
        }
    }

    struct Active {
        kind: &'static str,
        state: u32,
        config: &'static str,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
    impl Active {
        #[zbus(property, name = "Type")]
        fn connection_type(&self) -> &str {
            self.kind
        }
        #[zbus(property)]
        fn state(&self) -> u32 {
            self.state
        }
        #[zbus(property)]
        fn ip4_config(&self) -> OwnedObjectPath {
            self.config.try_into().unwrap()
        }
    }

    /// An address, and the gateway it goes out through.
    struct Config(&'static str, &'static str);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.IP4Config")]
    impl Config {
        #[zbus(property)]
        fn address_data(&self) -> Vec<HashMap<String, Variant<'static>>> {
            vec![HashMap::from([("address".into(), self.0.into())])]
        }
        #[zbus(property)]
        fn gateway(&self) -> &str {
            self.1
        }
    }

    /// A stand-in NetworkManager with a wired network, a Wi-Fi still coming
    /// up, a bridge and a VPN: our end of its bus, and its own.
    async fn stand_in_networks() -> (Connection, Connection) {
        let active = |kind, state, config| Active {
            kind,
            state,
            config,
        };
        stand_in_bus(|bus| {
            let up = vec!["/c/bridge", "/c/lan", "/c/again", "/c/vpn", "/c/wifi"];
            bus.serve_at(NETWORK_MANAGER, ActiveConnections(up))
                .serve_at("/c/bridge", active("bridge", 2, "/ip/bridge"))
                .serve_at("/c/again", active("bond", 2, "/ip/lan"))
                .serve_at("/c/lan", active("802-3-ethernet", 2, "/ip/lan"))
                .serve_at("/c/vpn", active("wireguard", 2, "/ip/vpn"))
                .serve_at("/c/wifi", active("802-11-wireless", 1, "/ip/wifi"))
                .serve_at("/ip/bridge", Config("172.17.0.1", ""))
                .serve_at("/ip/lan", Config("192.0.2.1", "192.0.2.254"))
                .serve_at("/ip/vpn", Config("198.51.100.1", ""))
                .serve_at("/ip/wifi", Config("203.0.113.1", "203.0.113.254"))
        })
        .await
    }

    #[tokio::test]
    async fn addresses_follow_the_networks() {
        let (client, service) = stand_in_networks().await;
        let mut lan = LanAddresses {
            nm: Some(network_manager(&client).await.unwrap()),
            ..Default::default()
        };
        let bridge = LanAddress {
            ip: Ipv4Addr::new(172, 17, 0, 1),
            reach: Reach::Bridge,
        };
        let routed = |ip| LanAddress {
            ip,
            reach: Reach::Routed,
        };
        assert_eq!(
            lan.read().await.unwrap(),
            [routed(Ipv4Addr::new(192, 0, 2, 1)), bridge],
            "the network a television is on comes first, once"
        );

        let objects = service.object_server();
        let wifi = objects.interface::<_, Active>("/c/wifi").await.unwrap();
        wifi.get_mut().await.state = CONNECTION_ACTIVATED;
        let renewed = objects.interface::<_, Config>("/ip/lan").await.unwrap();
        renewed.get_mut().await.0 = "192.0.2.77";
        let lan_ip = routed(Ipv4Addr::new(192, 0, 2, 77));
        let wifi_ip = routed(Ipv4Addr::new(203, 0, 113, 1));
        assert_eq!(lan.read().await.unwrap(), [lan_ip, wifi_ip, bridge]);

        // An address is kept only while its connection is up on the same
        // configuration.
        let up = objects
            .interface::<_, ActiveConnections>(NETWORK_MANAGER)
            .await
            .unwrap();
        up.get_mut().await.0 = vec!["/c/lan"];
        assert_eq!(lan.read().await.unwrap(), [lan_ip]);
        wifi.get_mut().await.config = "/ip/bridge";
        up.get_mut().await.0 = vec!["/c/lan", "/c/wifi"];
        let local = LanAddress {
            reach: Reach::Local,
            ..bridge
        };
        assert_eq!(lan.read().await.unwrap(), [lan_ip, local]);

        let wired = objects.interface::<_, Active>("/c/lan").await.unwrap();
        wired.get_mut().await.config = "/ip/wifi";
        assert!(objects.remove::<Config, _>("/ip/lan").await.unwrap());
        assert_eq!(lan.read().await.unwrap(), [local]);
        assert_eq!(lan.read().await.unwrap(), [wifi_ip, local]);
    }

    #[tokio::test]
    async fn shared_address_keeps_its_gateway() {
        let active = |config| Active {
            kind: "802-3-ethernet",
            state: CONNECTION_ACTIVATED,
            config,
        };
        let (client, _service) = stand_in_bus(|bus| {
            bus.serve_at(NETWORK_MANAGER, ActiveConnections(vec!["/c/a", "/c/b"]))
                .serve_at("/c/a", active("/ip/a"))
                .serve_at("/c/b", active("/ip/b"))
                .serve_at("/ip/a", Config("192.0.2.1", ""))
                .serve_at("/ip/b", Config("192.0.2.1", "192.0.2.254"))
        })
        .await;
        let mut lan = LanAddresses {
            nm: Some(network_manager(&client).await.unwrap()),
            ..Default::default()
        };
        let shared = LanAddress {
            ip: Ipv4Addr::new(192, 0, 2, 1),
            reach: Reach::Routed,
        };
        assert_eq!(lan.read().await.unwrap(), [shared]);
    }

    const NETWORK_MANAGER: &str = "/org/freedesktop/NetworkManager";
}
