//! Wi-Fi Direct (P2P) discovery through NetworkManager, the radio half of
//! Miracast; `nd-wfd` drives it and speaks RTSP over the group it forms.
//!
//! NetworkManager exposes a `p2p-dev-wlpXsY` device with the
//! `org.freedesktop.NetworkManager.Device.WifiP2P` interface (`StartFind`,
//! `StopFind`, the `Peers` property and the `PeerAdded`/`PeerRemoved`
//! signals). A peer with non-empty `WfdIEs` is a Miracast sink: a TV or
//! projector in "Screen Mirroring" mode.
//!
//! - `StartFind` expires after its timeout and NetworkManager then stops
//!   scanning without a word, so [`P2pDevice::keep_finding`] renews it for a
//!   bounded window.
//! - The peer list follows the signals; re-reading `Peers` would cost one
//!   proxy, a `GetAll` and a match rule per peer on every read.
//! - `group` forms the group with a chosen sink; `neighbours` tells
//!   whether the sink joined it.
//!
//! Unavailable under Flatpak, which has no system bus.

mod group;
mod neighbours;

use std::collections::HashMap;
use std::time::Duration;

use futures::stream::{Stream, StreamExt};
use zbus::Connection;
use zbus::proxy::CacheProperties;
use zbus::{MessageStream, OwnedObjectPath, Variant};

use nd_core::{NdError, Result};

use crate::networkmanager::{DeviceProxy, NetworkManagerProxy, WifiP2pPeerProxy, WifiP2pProxy};
pub use crate::networkmanager::{LanAddress, LanAddresses, Reach};
pub use group::{ActiveState, LinkAddress};
pub use neighbours::peers_on_link;

/// The WFD Information Elements advertising this PC as a Wi-Fi Display
/// source with its RTSP server on port 7236.
///
/// Subelement 0 (Device Information), length 6:
/// `0x0090` = source, session available (`0x0010`), with the preferred
/// connectivity bit (`0x0080`); `0x1c44` = 7236 (the RTSP port); `0x00c8` = 200
/// (the declared maximum throughput, in Mbps).
const WFD_SOURCE_IES: &[u8] = &[0x00, 0x00, 0x06, 0x00, 0x90, 0x1c, 0x44, 0x00, 0xc8];

/// The duration of each scan requested from NetworkManager.
///
/// NM accepts 1–600 s. A short, renewed window is used (see
/// [`P2pDevice::keep_finding`]) rather than one long one: that way the radio
/// returns to the normal network's channel periodically and the main Wi-Fi
/// connection suffers less.
const FIND_TIMEOUT: Duration = Duration::from_secs(30);

/// The scan renewal interval (shorter than [`FIND_TIMEOUT`], so there is no
/// dead window between one scan and the next).
const FIND_RENEW_INTERVAL: Duration = Duration::from_secs(20);

/// How long [`P2pDevice::keep_finding`] keeps renewing the scan.
///
/// Scanning hops channels and slows the user's own Wi-Fi, so it runs for a
/// window after discovery starts; a rescan starts a new window.
const FIND_WINDOW: Duration = Duration::from_secs(120);

/// How often a forming group's state is read.
const GROUP_STATE_POLL: Duration = Duration::from_millis(500);

/// `NM_DEVICE_TYPE_WIFI`: an ordinary Wi-Fi station.
const DEVICE_TYPE_WIFI: u32 = 2;
/// `NM_DEVICE_TYPE_WIFI_P2P`.
const DEVICE_TYPE_WIFI_P2P: u32 = 30;
/// `NM_DEVICE_STATE_DISCONNECTED`: below it the device is unmanaged or
/// unavailable.
const DEVICE_STATE_DISCONNECTED: u32 = 30;
/// `NM_DEVICE_STATE_PREPARE`, where connecting begins.
const DEVICE_STATE_PREPARE: u32 = 40;
/// `NM_DEVICE_STATE_ACTIVATED`: the device carries a connection.
const DEVICE_STATE_ACTIVATED: u32 = 100;
/// The name NetworkManager shows for a radio's P2P device: this prefix and
/// the station interface's name.
const P2P_DEVICE_PREFIX: &str = "p2p-dev-";

/// wpa_supplicant's global interface.
///
/// NetworkManager drives discovery, but the WFD Information Elements live one
/// layer below, on the supplicant itself, and NM exposes no way to set them
/// for the search, only for a connection.
#[zbus::proxy(
    interface = "fi.w1.wpa_supplicant1",
    default_service = "fi.w1.wpa_supplicant1",
    default_path = "/fi/w1/wpa_supplicant1"
)]
trait WpaSupplicant {
    #[zbus(property, name = "WFDIEs")]
    fn wfd_ies(&self) -> zbus::Result<Vec<u8>>;

    #[zbus(property, name = "WFDIEs")]
    fn set_wfd_ies(&self, value: &[u8]) -> zbus::Result<()>;
}

/// A discovered Wi-Fi Direct peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct P2pPeer {
    /// D-Bus path (a stable identifier).
    pub path: String,
    /// The advertised friendly name.
    pub name: String,
    /// The peer's MAC address.
    pub hw_address: String,
    /// `true` if it advertises Wi-Fi Display (it is a Miracast sink).
    pub is_wfd: bool,
}

/// A change in the peer list, coming from NetworkManager's signals.
#[derive(Clone, Debug)]
pub enum PeerEvent {
    Added(P2pPeer),
    Removed { path: String },
}

/// How the error for a computer without Wi-Fi begins; clients match it.
pub const NO_WIFI_ADAPTER: &str = "no Wi-Fi adapter on this computer";
/// How the error for Wi-Fi without a P2P device begins; clients match it.
pub const NO_P2P_DEVICE: &str = "no Wi-Fi P2P device in NetworkManager";

/// Why there is no Wi-Fi P2P device, in terms of what the person can do.
fn missing_p2p_device(has_wifi: bool) -> NdError {
    // Without any Wi-Fi the usual advice (card, driver, backend) is wrong,
    // so that case gets its own message. With Wi-Fi but no P2P device the
    // three causes cannot be told apart from here and call for different
    // actions, so all three are named.
    if !has_wifi {
        return NdError::Unsupported(format!(
            "{NO_WIFI_ADAPTER}. Miracast is a direct radio link between the two \
             devices, so it needs one; casting over the network (Chromecast) works \
             without it"
        ));
    }

    NdError::Unsupported(format!(
        "{NO_P2P_DEVICE}. Either this Wi-Fi card does not support Wi-Fi Direct, or \
         the driver does not expose it, or NetworkManager is running with the `iwd` \
         backend, which has no P2P support; `nmcli device` should list a `p2p-dev-*` \
         device alongside the Wi-Fi one"
    ))
}

/// Has the D-Bus object ceased to exist?
///
/// Telling "it vanished" from "it failed" is what lets the group-formation
/// retry survive driver instability: the active connection disappears midway,
/// and that must not abort the remaining attempts.
fn is_gone(e: &zbus::Error) -> bool {
    crate::is_reply_named(
        e,
        &[
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownInterface",
        ],
    )
}

/// Tells "the service does not even exist here" from "the call failed", so
/// the interface can say whether support is missing (Flatpak, a card without
/// P2P) or a call failed and may succeed later.
fn classify(e: zbus::Error, context: &str) -> NdError {
    if crate::is_service_absent(&e) {
        NdError::Unsupported(format!(
            "{context}: NetworkManager is not available on the system bus \
             (expected under Flatpak)"
        ))
    } else {
        NdError::Network(format!("{context}: {e}"))
    }
}

/// A peer from its property reads. A failed read is an error, never an empty
/// value: an unread `WfdIEs` would file a Miracast sink away as a plain peer.
fn peer_from_reads(
    path: &OwnedObjectPath,
    name: zbus::Result<String>,
    hw_address: zbus::Result<String>,
    wfd_ies: zbus::Result<Vec<u8>>,
) -> Result<P2pPeer> {
    Ok(P2pPeer {
        path: path.to_string(),
        name: name.map_err(NdError::network)?,
        hw_address: hw_address.map_err(NdError::network)?,
        is_wfd: !wfd_ies.map_err(NdError::network)?.is_empty(),
    })
}

/// The peer whose Wi-Fi Display elements a `PropertiesChanged` signal reports.
fn offer_changed(signal: &zbus::Message) -> Option<OwnedObjectPath> {
    let body = signal.body();
    let (_, changed, _): (&str, HashMap<&str, Variant<'_>>, Vec<&str>) = body.deserialize().ok()?;
    changed.contains_key("WfdIEs").then_some(())?;
    Some(signal.header().path()?.to_owned().into())
}

/// A handle to NetworkManager's Wi-Fi P2P device, holding its proxies for
/// the whole discovery or session.
pub struct P2pDevice {
    conn: Connection,
    path: OwnedObjectPath,
    p2p: WifiP2pProxy<'static>,
    nm: NetworkManagerProxy<'static>,
}

impl P2pDevice {
    /// Opens the system bus and finds the Wi-Fi P2P device.
    ///
    /// # Errors
    ///
    /// [`NdError::Unsupported`] without a system bus, NetworkManager or a
    /// Wi-Fi card that has Wi-Fi Direct, and [`NdError::Network`] when
    /// NetworkManager fails to answer.
    pub async fn open() -> Result<Self> {
        let conn = Connection::system().await.map_err(|e| {
            NdError::Unsupported(format!(
                "no access to the system bus ({e}) — Miracast requires the native build"
            ))
        })?;

        Self::on(conn).await
    }

    async fn on(conn: Connection) -> Result<Self> {
        let nm = NetworkManagerProxy::new(&conn)
            .await
            .map_err(|e| classify(e, "NetworkManager"))?;
        let devices = nm
            .get_all_devices()
            .await
            .map_err(|e| classify(e, "GetAllDevices"))?;

        // Telling "no wireless hardware" from "wireless that cannot do Wi-Fi
        // Direct" needs to know whether an ordinary Wi-Fi device exists.
        let mut has_wifi = false;
        let mut unavailable = false;

        for dev in devices {
            let device = DeviceProxy::builder(&conn)
                .path(dev.clone())
                .cache_properties(CacheProperties::No)
                .build()
                .await
                .map_err(NdError::network)?;
            let read = async { Ok((device.device_type().await?, device.state().await?)) };
            let (kind, state) = match read.await {
                Ok(read) => read,
                Err(e) if is_gone(&e) => continue,
                Err(e) => return Err(classify(e, "Device")),
            };
            if kind == DEVICE_TYPE_WIFI {
                has_wifi = true;
            }
            // A P2P device whose radio NetworkManager does not manage, or that
            // has no supplicant behind it, cannot search: with two adapters it
            // may be listed before the one that can.
            if kind == DEVICE_TYPE_WIFI_P2P && state < DEVICE_STATE_DISCONNECTED {
                tracing::info!(path = %dev, "skipping a Wi-Fi P2P device that is not available");
                unavailable = true;
                continue;
            }
            if kind == DEVICE_TYPE_WIFI_P2P {
                // A signal can arrive before the cache follows what it says.
                let p2p = WifiP2pProxy::builder(&conn)
                    .path(dev.clone())
                    .cache_properties(CacheProperties::No)
                    .build()
                    .await
                    .map_err(NdError::network)?;
                tracing::info!(path = %dev, "Wi-Fi P2P device found");

                // Before any search: several sinks only answer with their WFD
                // Information Elements to a peer that already identifies
                // itself as a Wi-Fi Display source.
                Self::advertise_as_wfd_source(&conn).await;

                return Ok(Self {
                    conn,
                    path: dev,
                    p2p,
                    nm,
                });
            }
        }

        // Wi-Fi switched off comes back without anything being installed, so
        // it stays a retryable failure.
        if unavailable {
            return Err(NdError::Network(
                "the Wi-Fi Direct device is not available; check that Wi-Fi is on".into(),
            ));
        }
        Err(missing_p2p_device(has_wifi))
    }

    /// Advertises this machine as a Wi-Fi Display source during discovery.
    ///
    /// A sink decides whether to answer with its own WFD Information Elements
    /// based on what the probe request carries. Several receivers, Amazon Fire
    /// TV among them, stay silent for a peer that does not identify itself as
    /// a WFD device, and the search then finds a plain P2P peer with no WFD
    /// IEs, which discovery filters out. The device is right there and never
    /// appears in the list.
    ///
    /// NetworkManager only applies the `wfd-ies` of a *connection*, which is
    /// too late: by then the sink already has to have been found. The property
    /// lives one layer below, on wpa_supplicant itself.
    ///
    /// Best effort by design. It fails, harmlessly, when:
    /// - wpa_supplicant is not on the bus (NetworkManager running with `iwd`);
    /// - it was built without `CONFIG_WIFI_DISPLAY`, and the property does not
    ///   exist;
    /// - D-Bus policy refuses the write to a non-root caller.
    ///
    /// In every one of those cases discovery goes on working for the sinks that
    /// advertise unprompted; only the pickier ones stay hidden, and the log
    /// says why.
    async fn advertise_as_wfd_source(conn: &Connection) {
        let supplicant = match WpaSupplicantProxy::new(conn).await {
            Ok(proxy) => proxy,
            Err(err) => {
                tracing::debug!(%err, "wpa_supplicant is not on the bus; not advertising WFD IEs");
                return;
            }
        };

        // A failed read can mean either missing support or restricted D-Bus access.
        if let Err(err) = supplicant.wfd_ies().await {
            tracing::info!(
                %err,
                "could not read wpa_supplicant WFDIEs; support could not be checked \
                 (D-Bus policy may restrict access); pickier receivers may not appear"
            );
            return;
        }

        match supplicant.set_wfd_ies(WFD_SOURCE_IES).await {
            Ok(()) => tracing::debug!("advertising this machine as a Wi-Fi Display source"),
            Err(err) => tracing::info!(
                %err,
                "could not set the WFD IEs on wpa_supplicant (a D-Bus policy usually \
                 restricts this to root); pickier receivers may not appear"
            ),
        }
    }

    /// Whether this P2P device's radio also serves a network as a station,
    /// connected or connecting.
    ///
    /// One radio then serves both links, and on two channels it leaves the
    /// sink's for up to 200 ms at once. NetworkManager does not say which
    /// channel a group uses, so a station counts as sharing even in the rare
    /// case of a common channel.
    ///
    /// # Errors
    ///
    /// When NetworkManager cannot list its devices or read one of them, or the
    /// P2P device's name does not name a Wi-Fi device it lists.
    pub async fn radio_shared_with_station(&self) -> Result<bool> {
        let device = |path: OwnedObjectPath| {
            DeviceProxy::builder(&self.conn)
                .path(path)
                .cache_properties(CacheProperties::No)
        };
        let p2p_name = device(self.path.clone())
            .build()
            .await
            .map_err(NdError::network)?
            .interface()
            .await
            .map_err(NdError::network)?;
        let Some(station) = p2p_name.strip_prefix(P2P_DEVICE_PREFIX) else {
            return Err(NdError::Network(format!(
                "the P2P device {p2p_name} does not name its station"
            )));
        };
        let paths = self
            .nm
            .get_all_devices()
            .await
            .map_err(|e| classify(e, "GetAllDevices"))?;
        for path in paths {
            let proxy = device(path).build().await.map_err(NdError::network)?;
            // A device that goes away while the list is read (a VPN, a tether)
            // cannot be the station; any other failure leaves the answer open.
            let read = async {
                if proxy.device_type().await? != DEVICE_TYPE_WIFI
                    || proxy.interface().await? != station
                {
                    return Ok(None);
                }
                proxy.state().await.map(Some)
            };
            match read.await {
                Ok(None) => {}
                Ok(Some(state)) => {
                    return Ok((DEVICE_STATE_PREPARE..=DEVICE_STATE_ACTIVATED).contains(&state));
                }
                Err(e) if is_gone(&e) => {}
                Err(e) => return Err(NdError::network(e)),
            }
        }
        Err(NdError::Network(format!("no Wi-Fi device named {station}")))
    }

    /// Starts (or renews) the scan for Wi-Fi Direct peers.
    ///
    /// The `timeout` is explicit: without it NetworkManager uses 30 s and then
    /// stops scanning silently, leaving the peer list frozen.
    ///
    /// # Errors
    ///
    /// NetworkManager refuses the scan.
    pub async fn start_find(&self) -> Result<()> {
        let timeout = FIND_TIMEOUT.as_secs().clamp(1, 600) as i32;
        let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
        options.insert("timeout", Variant::from(timeout));
        self.p2p
            .start_find(options)
            .await
            .map_err(|e| classify(e, "StartFind"))
    }

    /// Stops the scan.
    ///
    /// # Errors
    ///
    /// NetworkManager refuses to stop the scan.
    pub async fn stop_find(&self) -> Result<()> {
        self.p2p
            .stop_find()
            .await
            .map_err(|e| classify(e, "StopFind"))
    }

    /// Keeps the scan alive for `FIND_WINDOW`, renewing it before it
    /// expires, so a receiver switched on shortly after still appears.
    ///
    /// While a stream is running, scanning stops (see [`nd_core::radio`]).
    /// Searching and streaming compete for the same antenna, and the scan's
    /// channel hopping turns into choppy audio and delay on the other end.
    pub async fn keep_finding(&self) {
        let deadline = tokio::time::Instant::now() + FIND_WINDOW;
        let mut ticker = tokio::time::interval(FIND_RENEW_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if nd_core::radio::is_quiet() {
                if let Err(err) = self.stop_find().await {
                    tracing::debug!(%err, "failed to pause P2P scanning");
                }
                tracing::info!("P2P scanning paused while streaming");
                nd_core::radio::until_free().await;
                tracing::info!("P2P scanning resumed");
            } else {
                // Do not wait for the next tick to pause: a stream may start
                // right after a renewal, which would leave 20 s of scanning on
                // top of it.
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = nd_core::radio::until_quiet() => continue,
                }
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::debug!("P2P scan window over");
                return;
            }

            if let Err(err) = self.start_find().await {
                tracing::warn!(%err, "failed to renew the P2P scan");
            } else {
                tracing::debug!("P2P scan renewed");
            }
        }
    }

    async fn read_peer(&self, path: &OwnedObjectPath) -> Result<P2pPeer> {
        // No cache: these are ephemeral objects; zbus's cache would issue a
        // `GetAll` plus a PropertiesChanged match rule per peer.
        let peer = WifiP2pPeerProxy::builder(&self.conn)
            .path(path.clone())
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(NdError::network)?;

        peer_from_reads(
            path,
            peer.name().await,
            peer.hw_address().await,
            peer.wfd_ies().await,
        )
    }

    /// Reads the current list of discovered peers.
    ///
    /// Peers that vanish mid-read are skipped rather than aborting the whole
    /// scan.
    ///
    /// # Errors
    ///
    /// NetworkManager does not return the list.
    pub async fn peers(&self) -> Result<Vec<P2pPeer>> {
        let paths = self
            .p2p
            .peers()
            .await
            .map_err(|e| classify(e, "Peers property"))?;

        let mut peers = Vec::with_capacity(paths.len());
        for path in &paths {
            match self.read_peer(path).await {
                Ok(peer) => peers.push(peer),
                Err(err) => {
                    tracing::warn!(%path, %err, "could not read a Wi-Fi Direct peer; skipping it")
                }
            }
        }
        Ok(peers)
    }

    /// A stream of peer-list changes, driven by NetworkManager's signals (no
    /// polling).
    ///
    /// It emits the already known peers first, then the changes. A peer whose
    /// Wi-Fi Display offer changes, as when its screen mirroring is opened, is
    /// emitted as added again. The stream lives for as long as it is consumed.
    ///
    /// # Errors
    ///
    /// NetworkManager's signals cannot be followed or its peers listed.
    pub async fn peer_events(&self) -> Result<impl Stream<Item = PeerEvent> + '_> {
        let added = self
            .p2p
            .receive_peer_added()
            .await
            .map_err(NdError::network)?;
        let removed = self
            .p2p
            .receive_peer_removed()
            .await
            .map_err(NdError::network)?;

        let offers = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.NetworkManager")
            .path_namespace("/org/freedesktop/NetworkManager/WifiP2PPeer")
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .build()
            .map_err(NdError::network)?;
        let offers = MessageStream::for_match_rule(offers, &self.conn, None)
            .await
            .map_err(NdError::network)?;

        // Initial snapshot: peers discovered before we subscribed to signals.
        let initial = futures::stream::iter(self.peers().await?).map(PeerEvent::Added);

        let added = added.filter_map(|signal| async move { Some(signal.args().ok()?.peer) });
        // The rule matches the peers of every Wi-Fi Direct device.
        let offered = offers.filter_map(move |signal| async move {
            let peer = offer_changed(&signal.ok()?)?;
            self.p2p.peers().await.ok()?.contains(&peer).then_some(peer)
        });
        let added = futures::stream::select(added, offered).filter_map(move |path| async move {
            match self.read_peer(&path).await {
                Ok(peer) => Some(PeerEvent::Added(peer)),
                Err(err) => {
                    tracing::warn!(%path, %err, "could not read a Wi-Fi Direct peer; skipping it");
                    None
                }
            }
        });

        let removed = removed.filter_map(|signal| async move {
            let args = signal.args().ok()?;
            Some(PeerEvent::Removed {
                path: args.peer.to_string(),
            })
        });

        Ok(initial.chain(futures::stream::select(added, removed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wfd_ies_use_firewall_port() {
        // Subelement 0 (Device Information); bytes 1-2 the length of what
        // follows, or the sink discards the element without a word.
        assert_eq!(WFD_SOURCE_IES[0], 0x00);
        let declared = u16::from_be_bytes([WFD_SOURCE_IES[1], WFD_SOURCE_IES[2]]);
        assert_eq!(usize::from(declared), WFD_SOURCE_IES.len() - 3);
        // Bits 0-1 of the device bitmap: 00 = WFD source.
        let bitmap = u16::from_be_bytes([WFD_SOURCE_IES[3], WFD_SOURCE_IES[4]]);
        assert_eq!(bitmap & 0b11, 0);
        let port = u16::from_be_bytes([WFD_SOURCE_IES[5], WFD_SOURCE_IES[6]]);
        assert_eq!(port, crate::firewall::RTSP_PORT);
    }

    #[test]
    fn failed_peer_read_is_error() {
        let path = OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/WifiP2PPeer/1")
            .expect("valid path");
        fn failed<T>() -> zbus::Result<T> {
            Err(zbus::Error::Failure("timed out".into()))
        }
        let name = || Ok("TV".to_string());
        let mac = || Ok("02:00:00:00:00:01".to_string());

        // The Fire TV case: a sink whose WfdIEs read failed must not be filed
        // away as a peer without Wi-Fi Display.
        assert!(peer_from_reads(&path, name(), mac(), failed()).is_err());
        assert!(peer_from_reads(&path, failed(), mac(), Ok(vec![0])).is_err());
        assert!(peer_from_reads(&path, name(), failed(), Ok(vec![0])).is_err());

        let plain = peer_from_reads(&path, name(), mac(), Ok(Vec::new())).expect("read");
        assert!(!plain.is_wfd);
        let sink =
            peer_from_reads(&path, name(), mac(), Ok(WFD_SOURCE_IES.to_vec())).expect("read");
        assert!(sink.is_wfd);
    }

    struct Devices;

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl Devices {
        fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
            ["/d/wifi", "/d/off", "/d/gone", "/d/p2p"]
                .map(|path| path.try_into().unwrap())
                .into()
        }
    }

    struct Radio(u32, u32);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
    impl Radio {
        #[zbus(property)]
        fn device_type(&self) -> u32 {
            self.0
        }
        #[zbus(property)]
        fn state(&self) -> u32 {
            self.1
        }
    }

    struct Peers;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device.WifiP2P")]
    impl Peers {
        #[zbus(property)]
        fn peers(&self) -> Vec<OwnedObjectPath> {
            vec![PEER.try_into().unwrap()]
        }
    }

    const PEER: &str = "/org/freedesktop/NetworkManager/WifiP2PPeer/1";
    const OTHER_RADIOS_PEER: &str = "/org/freedesktop/NetworkManager/WifiP2PPeer/2";

    struct Television {
        offers: bool,
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.WifiP2PPeer")]
    impl Television {
        #[zbus(property)]
        fn name(&self) -> &str {
            "TV"
        }
        #[zbus(property)]
        fn hw_address(&self) -> &str {
            "02:00:00:00:00:01"
        }
        #[zbus(property, name = "WfdIEs")]
        fn wfd_ies(&self) -> Vec<u8> {
            if self.offers {
                WFD_SOURCE_IES.to_vec()
            } else {
                Vec::new()
            }
        }
    }

    #[tokio::test]
    async fn screen_mirroring_opened_later_is_seen() {
        let (client, service) = crate::tests::stand_in_bus(|bus| {
            bus.serve_at("/org/freedesktop/NetworkManager", Devices)
                .serve_at("/d/wifi", Radio(DEVICE_TYPE_WIFI, DEVICE_STATE_ACTIVATED))
                .serve_at("/d/off", Radio(DEVICE_TYPE_WIFI_P2P, 20))
                .serve_at(
                    "/d/p2p",
                    Radio(DEVICE_TYPE_WIFI_P2P, DEVICE_STATE_DISCONNECTED),
                )
                .serve_at("/d/p2p", Peers)
                .serve_at(PEER, Television { offers: false })
                .serve_at(OTHER_RADIOS_PEER, Television { offers: false })
        })
        .await;
        let device = P2pDevice::on(client).await.unwrap();
        assert_eq!(
            device.path.as_str(),
            "/d/p2p",
            "a radio that is off, chosen"
        );

        let mut events = Box::pin(device.peer_events().await.unwrap());
        let next = async |events: &mut std::pin::Pin<Box<_>>| {
            let event = tokio::time::timeout(Duration::from_secs(5), StreamExt::next(events));
            match event.await.expect("no event").unwrap() {
                PeerEvent::Added(peer) => peer.is_wfd,
                PeerEvent::Removed { path } => panic!("{path} removed"),
            }
        };
        assert!(!next(&mut events).await);

        let objects = service.object_server();
        let other = objects.interface::<_, Television>(OTHER_RADIOS_PEER);
        let other = other.await.unwrap();
        let emitter = other.signal_emitter();
        other.get().await.wfd_i_es_changed(emitter).await.unwrap();
        let peer = objects.interface::<_, Television>(PEER).await.unwrap();
        peer.get_mut().await.offers = true;
        let emitter = peer.signal_emitter();
        peer.get().await.wfd_i_es_changed(emitter).await.unwrap();
        assert!(next(&mut events).await);
    }

    #[test]
    fn find_renew_precedes_expiry() {
        // If the renewal does not come before expiry, a window opens in which
        // the radio is not scanning and new sinks stay invisible.
        assert!(FIND_RENEW_INTERVAL < FIND_TIMEOUT);
    }
}
