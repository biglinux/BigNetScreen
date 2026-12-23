//! Receiver discovery over mDNS, and streaming to Chromecast.
//!
//! [`MdnsProvider`] browses several service types with a single mdns-sd
//! `ServiceDaemon`: one socket on 5353 and one copy of the multicast traffic,
//! however many protocols are listed. [`MdnsSink`] streams to a Chromecast,
//! by mirroring ([`mirror_session`]) or, when the receiver has no mirroring
//! app, by the HTTP path ([`session`]). AirPlay receivers are listed only.
//!
//! - [`cast`]: the CASTV2 control channel over TLS.
//! - [`file_server`]: files from disk to one receiver over HTTP.
//! - `flow`: the ACK window of one mirroring track.
//! - [`identity`]: which device answers for each receiver, remembered on first use.
//! - `link`: the round trip and the receiver's playout delay, from its reports.
//! - [`media`]: file queues and playback controls on a Cast, DLNA or decoded sink.
//! - [`mirror`]: the OFFER/ANSWER negotiation of mirroring.
//! - [`mirror_session`]: a mirroring session, from negotiation to streaming.
//! - `playout`: the low-latency playout delay following what the link carries.
//! - `rate`: the mirroring bitrate following what the link carries.
//! - [`rtcp`]: Cast Streaming RTCP, sender reports out and receiver feedback in.
//! - [`rtp`]: Cast Streaming RTP packetisation.
//! - [`session`]: the HTTP path through the Default Media Receiver.

pub mod cast;
pub mod file_server;
mod flow;
pub mod identity;
mod link;
pub mod media;
pub mod mirror;
pub mod mirror_session;
mod playout;
mod rate;
pub mod rtcp;
pub mod rtp;
pub mod session;

use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};

use nd_core::capture::CaptureSource;
use nd_core::provider::{DiscoveryEvent, Provider};
use nd_core::sink::{Sink, SinkInfo, SinkKind, SinkState, SinkStatus, sanitize_name};
use nd_core::{NdError, Result};

const CHROMECAST_SERVICE: &str = "_googlecast._tcp.local.";
const AIRPLAY_SERVICE: &str = "_airplay._tcp.local.";
/// How often the mDNS daemon looks for changed network interfaces.
const IP_CHECK_SECS: u32 = 30;

/// An mDNS service type to browse and the protocol it stands for.
#[derive(Clone, Copy, Debug)]
pub struct ServiceKind {
    pub service_type: &'static str,
    pub kind: SinkKind,
}

impl ServiceKind {
    pub const CHROMECAST: Self = Self {
        service_type: CHROMECAST_SERVICE,
        kind: SinkKind::Chromecast,
    };
    pub const AIRPLAY: Self = Self {
        service_type: AIRPLAY_SERVICE,
        kind: SinkKind::AirPlay,
    };
}

/// An mDNS discovery provider able to browse several services at once.
pub struct MdnsProvider {
    daemon: ServiceDaemon,
    id: &'static str,
    display_name: &'static str,
    services: Vec<ServiceKind>,
}

impl MdnsProvider {
    /// Creates a provider that browses the given services with one daemon.
    ///
    /// # Errors
    ///
    /// [`NdError::Network`] when the mDNS daemon cannot start or refuses its
    /// settings.
    pub fn new(
        id: &'static str,
        display_name: &'static str,
        services: Vec<ServiceKind>,
    ) -> Result<Self> {
        let daemon = ServiceDaemon::new().map_err(NdError::network)?;
        // The daemon re-lists every interface over netlink on this interval
        // (5 s by default) to follow network changes; a rescan builds a new
        // daemon anyway, so a slower check only delays a changed network.
        daemon
            .set_ip_check_interval(IP_CHECK_SECS)
            .map_err(NdError::network)?;
        Ok(Self {
            daemon,
            id,
            display_name,
            services,
        })
    }

    /// Browses Chromecast and AirPlay on a single daemon.
    ///
    /// # Errors
    ///
    /// Those of [`Self::new`].
    pub fn all_media_receivers() -> Result<Self> {
        Self::new(
            nd_core::provider::id::MDNS,
            "Chromecast/AirPlay",
            vec![ServiceKind::CHROMECAST, ServiceKind::AIRPLAY],
        )
    }
}

impl Drop for MdnsProvider {
    fn drop(&mut self) {
        // mdns-sd's `ServiceDaemon` keeps its background thread and multicast
        // socket until an explicit `shutdown()`, not until it is dropped.
        for service in &self.services {
            let _ = self.daemon.stop_browse(service.service_type);
        }
        match self.daemon.shutdown() {
            Ok(_) => tracing::debug!(provider = self.id, "mDNS daemon stopped"),
            Err(err) => tracing::debug!(provider = self.id, %err, "mDNS daemon already shut down"),
        }
    }
}

#[async_trait]
impl Provider for MdnsProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn display_name(&self) -> &'static str {
        self.display_name
    }

    async fn discover(&self) -> Result<BoxStream<'static, DiscoveryEvent>> {
        let (tx, rx) = futures::channel::mpsc::channel::<DiscoveryEvent>(32);

        for service in &self.services {
            // `browse` returns a synchronous flume channel; one thread per
            // service bridges it to the async stream. When the daemon shuts
            // down the channel closes and the thread ends on its own.
            let events = self
                .daemon
                .browse(service.service_type)
                .map_err(NdError::network)?;
            let kind = service.kind;
            let mut tx = tx.clone();

            std::thread::Builder::new()
                .name(format!("mdns-{}", service.kind.as_str()))
                .spawn(move || {
                    while let Ok(event) = events.recv() {
                        let msg = match event {
                            ServiceEvent::ServiceResolved(info) => {
                                let Some(sink) = MdnsSink::from_service(&info, kind) else {
                                    continue;
                                };
                                tracing::debug!(
                                    name = %sink.info.display_name,
                                    address = ?sink.info.address,
                                    ?kind,
                                    "receiver found"
                                );
                                Some(DiscoveryEvent::Added(Arc::new(sink) as Arc<dyn Sink>))
                            }
                            ServiceEvent::ServiceRemoved(_ty, fullname) => {
                                tracing::info!(?fullname, "receiver removed");
                                Some(DiscoveryEvent::Removed(fullname))
                            }
                            _ => None,
                        };
                        if let Some(msg) = msg
                            && futures::executor::block_on(futures::SinkExt::send(&mut tx, msg))
                                .is_err()
                        {
                            break; // the stream consumer was dropped
                        }
                    }
                })
                .map_err(NdError::network)?;
        }

        Ok(rx.boxed())
    }
}

/// Picks, among the announced addresses, one that can actually be connected to.
///
/// IPv4 first, since most receivers announce nothing else, then routable
/// IPv6, so a receiver on an IPv6-only network still appears.
///
/// The lowest address of a family is taken, so that a receiver with several
/// keeps its address from one announcement to the next.
///
/// Unspecified, multicast and broadcast addresses name no one device, and
/// `0.0.0.0` connects to this computer. Link-local addresses are excluded: an
/// `fe80::…` is only usable together with the interface index, which does not
/// survive the conversion to `IpAddr`, and connecting without it fails with
/// `EINVAL`; IPv4's `169.254.0.0/16` likewise. A device announces itself
/// several times with different address sets, so taking one would make a
/// working receiver fail after its next announcement.
fn best_address(addresses: impl Iterator<Item = IpAddr>) -> Option<IpAddr> {
    // `IpAddr` orders every IPv4 address before IPv6.
    addresses
        .map(|ip| ip.to_canonical())
        .filter(|ip| {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && *ip != IpAddr::V4(std::net::Ipv4Addr::BROADCAST)
                && !is_link_local(ip)
        })
        .min()
}

/// Is the address only valid within a link (and does it need the interface index)?
fn is_link_local(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

/// A receiver discovered over mDNS.
pub struct MdnsSink {
    info: SinkInfo,
    /// The already resolved address, ready for the Cast channel.
    address: Option<IpAddr>,
    port: u16,
    status: SinkStatus,
    /// Handle to the running session, so `stop_stream` can end it.
    session: Mutex<Option<session::SessionHandle>>,
}

/// A cancelled session still owns its slot until remote/local teardown completes.
struct SessionReservation<'a>(&'a Mutex<Option<session::SessionHandle>>);

impl<'a> SessionReservation<'a> {
    fn acquire(
        slot: &'a Mutex<Option<session::SessionHandle>>,
        handle: session::SessionHandle,
    ) -> Result<Self> {
        let mut active = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if active.is_some() {
            return Err(NdError::Protocol(
                "a Cast session is still active or disconnecting".into(),
            ));
        }
        *active = Some(handle);
        Ok(Self(slot))
    }
}

impl Drop for SessionReservation<'_> {
    fn drop(&mut self) {
        let handle = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(handle) = handle {
            handle.stop();
        }
    }
}

impl MdnsSink {
    /// `None` for an announcement to ignore: one with no usable address, which
    /// must not replace a working one of the same device in the list, or one
    /// whose name holds a control character. The name is the receiver's id, and
    /// an id D-Bus cannot carry would take the whole receiver list with it; any
    /// other character is kept, as remembered identities are keyed by the id.
    fn from_service(service: &ResolvedService, kind: SinkKind) -> Option<Self> {
        let fullname = service.get_fullname().to_string();
        if fullname.chars().any(char::is_control) {
            tracing::debug!(name = ?fullname, "announcement under an unusable name; ignored");
            return None;
        }

        // The friendly name from the `fn` TXT record (Chromecast); failing
        // that, the instance part of the fullname (the AirPlay case).
        // Sanitised: it comes off the network and ends up in UI labels and,
        // further along, in other processes' arguments.
        let raw_name = service
            .get_property_val_str("fn")
            .map(|s| s.to_string())
            .unwrap_or_else(|| mdns_sd::instance_name_unescaped(&fullname));
        let display_name = sanitize_name(&raw_name);

        let address = best_address(service.get_addresses().iter().map(|s| s.to_ip_addr()));
        if address.is_none() {
            tracing::debug!(name = %display_name, "announcement with no usable address; ignored");
            return None;
        }

        Some(Self {
            info: SinkInfo {
                id: fullname,
                display_name,
                kind,
                address: address.map(|ip| ip.to_string()),
            },
            address,
            port: service.get_port(),
            status: SinkStatus::new(),
            session: Mutex::new(None),
        })
    }
}

#[async_trait]
impl Sink for MdnsSink {
    fn control_endpoint(&self) -> Option<std::net::SocketAddr> {
        self.address
            .map(|ip| std::net::SocketAddr::new(ip, self.port))
    }
    fn info(&self) -> SinkInfo {
        self.info.clone()
    }

    fn state(&self) -> SinkState {
        self.status.state()
    }

    fn error_message(&self) -> Option<String> {
        self.status.message()
    }

    fn link(&self) -> Option<nd_core::sink::StreamLink> {
        self.status.link()
    }

    async fn start_stream(&self, source: CaptureSource) -> Result<()> {
        if self.info.kind != SinkKind::Chromecast {
            let msg = "streaming to AirPlay is not supported; this receiver \
                       shows up in discovery only";
            self.status.fail(msg);
            return Err(NdError::Unsupported(msg.into()));
        }

        let ip = self.address.ok_or_else(|| {
            let msg = "the receiver was announced with no usable IP address";
            self.status.fail(msg);
            NdError::Network(msg.into())
        })?;

        let (handle, cancel) = session::cancellation();
        let _reservation = SessionReservation::acquire(&self.session, handle)?;
        self.status.reset();

        // Mirroring first: direct RTP, no media player in the middle, with a
        // delay of hundreds of milliseconds rather than seconds. Not every
        // Cast device ships the mirroring app, so the HTTP path follows when
        // the negotiation fails, never in the middle of a stream that started.
        let video = source.video_source();
        let size = source.size_or((1920, 1080));

        let result = match mirror_session::run(
            ip,
            self.port,
            &self.info.id,
            video,
            source.media.as_ref(),
            size,
            &self.status,
            cancel.clone(),
        )
        .await
        {
            Err(err) if mirror_session::is_unsupported(&err) && *cancel.borrow() => Ok(()),
            Err(err) if mirror_session::is_unsupported(&err) => {
                tracing::info!(
                    %err,
                    "this receiver does not accept mirroring; using the HTTP path"
                );
                self.status.reset();
                session::run(ip, self.port, &self.info.id, source, &self.status, cancel).await
            }
            other => {
                drop(source);
                other
            }
        };

        match result {
            Ok(()) => {
                self.status.set(SinkState::Disconnected);
                Ok(())
            }
            Err(err) => {
                self.status.fail(err.to_string());
                Err(err)
            }
        }
    }

    async fn stop_stream(&self) -> Result<()> {
        // Signal only. Do not publish an idle slot/status before STOP completes.
        if let Some(handle) = self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            handle.stop();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cancellation_keeps_session_reservation() {
        use super::*;
        let slot = Mutex::new(None);
        let (handle, cancelled) = session::cancellation();
        let reservation = SessionReservation::acquire(&slot, handle).unwrap();
        slot.lock().unwrap().as_ref().unwrap().stop();
        assert!(*cancelled.borrow());
        let (other, _) = session::cancellation();
        assert!(SessionReservation::acquire(&slot, other).is_err());
        drop(reservation);
        let (other, _) = session::cancellation();
        assert!(SessionReservation::acquire(&slot, other).is_ok());
    }

    #[test]
    fn link_local_addresses_are_never_chosen() {
        use std::net::{Ipv4Addr, Ipv6Addr};

        let rota: IpAddr = Ipv4Addr::new(192, 168, 68, 114).into();
        let ll_v6: IpAddr = "fe80::25af:8855:5a42:286b"
            .parse::<Ipv6Addr>()
            .unwrap()
            .into();
        let ll_v4: IpAddr = Ipv4Addr::new(169, 254, 1, 2).into();

        // With a routable address in the list, link-local must not win.
        assert_eq!(best_address([ll_v6, rota].into_iter()), Some(rota));
        assert_eq!(best_address([ll_v4, rota].into_iter()), Some(rota));

        // And with link-local alone the answer is "none": connecting would
        // give EINVAL, and an error in the user's face is worse than ignoring
        // the announcement and waiting for the next one, which carries the
        // good address.
        assert_eq!(best_address([ll_v6, ll_v4].into_iter()), None);
    }

    #[test]
    fn ipv4_preferred_ipv6_still_works() {
        use std::net::{Ipv4Addr, Ipv6Addr};

        let v4: IpAddr = Ipv4Addr::new(192, 168, 68, 114).into();
        let v6: IpAddr = "2001:db8::1".parse::<Ipv6Addr>().unwrap().into();

        assert_eq!(best_address([v6, v4].into_iter()), Some(v4));
        // On an IPv6-only network the receiver must not vanish from the list.
        assert_eq!(best_address([v6].into_iter()), Some(v6));
    }

    #[test]
    fn addresses_of_no_one_device_refused() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        for nobody in [
            "0.0.0.0",
            "::",
            "224.0.0.251",
            "ff02::fb",
            "255.255.255.255",
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.1.2",
        ] {
            assert_eq!(best_address([ip(nobody)].into_iter()), None, "{nobody}");
        }
        // The same one whatever order an announcement lists them in.
        let (a, b) = (ip("192.168.1.9"), ip("192.168.1.20"));
        assert_eq!(best_address([a, b].into_iter()), Some(a));
        assert_eq!(best_address([b, a].into_iter()), Some(a));
    }

    fn announced(name: &str, address: &str, kind: SinkKind) -> Option<MdnsSink> {
        let service = mdns_sd::ServiceInfo::new(
            CHROMECAST_SERVICE,
            name,
            "host.local.",
            address,
            8009,
            &[("fn", "TV")][..],
        )
        .unwrap()
        .as_resolved_service();
        MdnsSink::from_service(&service, kind)
    }

    #[test]
    fn unusable_announcements_are_ignored() {
        let kind = SinkKind::Chromecast;
        for good in ["Living Room", "S\u{e3}o Jos\u{e9} \u{1f4fa}"] {
            let sink = announced(good, "192.168.1.9", kind).unwrap();
            assert_eq!(sink.info().id, format!("{good}.{CHROMECAST_SERVICE}"));
        }
        for name in ["a\0b", "a\nb", "a\u{7f}b", "a\u{85}b"] {
            assert!(announced(name, "192.168.1.9", kind).is_none(), "{name:?}");
        }
        assert!(announced("TV", "169.254.1.2", kind).is_none());
    }

    #[tokio::test]
    async fn airplay_is_listed_only() {
        let sink = announced("TV", "192.0.2.1", SinkKind::AirPlay).unwrap();
        let source = CaptureSource::media_file(
            nd_core::capture::MediaPlayback {
                control: None,
                start: None,
                source: nd_core::media::MediaSource::File("film.mp4".into()),
                kind: nd_core::media::MediaKind::Video,
                title: String::new(),
                tracks: nd_core::media::TrackChoice::default(),
            },
            (320, 240),
        );
        let refused = sink.start_stream(source).await;
        assert!(
            matches!(refused, Err(NdError::Unsupported(_))),
            "{refused:?}"
        );
        assert_eq!(sink.state(), SinkState::Error);
    }

    use super::*;

    #[test]
    fn one_daemon_serves_both_protocols() {
        // One daemon per protocol would duplicate the 5353 socket and the
        // multicast traffic.
        let Ok(provider) = MdnsProvider::all_media_receivers() else {
            return; // no network in the test environment
        };
        assert_eq!(provider.services.len(), 2);
    }
}
