//! Wi-Fi Display (Miracast) support.
//!
//! Discovery: every Wi-Fi Direct peer that advertises Wi-Fi Display
//! (`WfdIEs`) becomes a [`Sink`] in the list. The scan is driven by
//! NetworkManager signals and is renewed periodically (NM's
//! `StartFind` expires after 30 s), reconnecting automatically after a
//! transient failure.
//!
//! Streaming ([`rtsp`]): P2P group → firewalld → RTSP server on 7236 →
//! M1–M7 negotiation → the MPEG-TS/RTP pipeline from `nd_core::pipeline`.
//!
//! Unavailable under Flatpak (it depends on NetworkManager on the system bus);
//! failures are reported in the discovery stream and retried with backoff.
//!
//! A receiver on the local network needs no group: [`mice`].

pub mod mice;
pub mod rtsp;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};

use nd_core::capture::CaptureSource;
use nd_core::provider::{DiscoveryEvent, Provider};
use nd_core::sink::{Sink, SinkInfo, SinkKind, SinkState, SinkStatus, sanitize_name};
use nd_core::{NdError, Result};
use nd_net::p2p::{LinkAddress, P2pDevice, P2pPeer, PeerEvent};

/// Initial wait between attempts to reopen the device after a failure.
const RETRY_BASE: Duration = Duration::from_secs(2);
/// Ceiling of the exponential reconnection backoff.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// WFD-P2P (Miracast) discovery provider over Wi-Fi Direct.
pub struct WfdP2pProvider;

#[async_trait]
impl Provider for WfdP2pProvider {
    fn id(&self) -> &'static str {
        nd_core::provider::id::WFD_P2P
    }

    fn display_name(&self) -> &'static str {
        "Miracast"
    }

    async fn discover(&self) -> Result<BoxStream<'static, DiscoveryEvent>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DiscoveryEvent>(32);
        tokio::spawn(keep_discovering(tx));
        Ok(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed())
    }
}

/// Runs discovery until the consumer goes away, reopening the device with
/// backoff after each failure: a single D-Bus failure would otherwise leave
/// the list on "Searching…". A missing adapter, P2P device or NetworkManager
/// does not come back by retrying, so it ends discovery until the next rescan.
async fn keep_discovering(tx: tokio::sync::mpsc::Sender<DiscoveryEvent>) {
    static DISCOVERY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serial = tokio::select! {
        guard = DISCOVERY_LOCK.lock() => guard,
        _ = tx.closed() => return,
    };
    let mut backoff = RETRY_BASE;
    let mut known: HashSet<String> = HashSet::new();

    // `Ok` means the consumer went away: shut down for good.
    while let Err(err) = discover_once(&tx, &mut known, &mut backoff).await {
        if matches!(err, NdError::Unsupported(_)) {
            tracing::info!(%err, "Wi-Fi Direct discovery unavailable");
            let _ = tx
                .send(DiscoveryEvent::ProviderUnavailable {
                    provider: nd_core::provider::id::WFD_P2P,
                    reason: err.to_string(),
                })
                .await;
            return;
        }
        tracing::warn!(%err, "P2P discovery failed; retrying");
        let unavailable = DiscoveryEvent::ProviderUnavailable {
            provider: nd_core::provider::id::WFD_P2P,
            reason: format!("{err} — reconnecting"),
        };
        if tx.send(unavailable).await.is_err() {
            return;
        }
        // Known sinks may have gone while NetworkManager was unreachable.
        for id in known.drain() {
            if tx.send(DiscoveryEvent::Removed(id)).await.is_err() {
                return;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {},
            _ = tx.closed() => return,
        }
        backoff = (backoff * 2).min(RETRY_MAX);
    }
}

/// Opens the device and follows its peers. `Ok` once the consumer went
/// away, `Err` when NetworkManager failed.
async fn discover_once(
    tx: &tokio::sync::mpsc::Sender<DiscoveryEvent>,
    known: &mut HashSet<String>,
    backoff: &mut Duration,
) -> Result<()> {
    let opened = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(15), P2pDevice::open()) => result,
        _ = tx.closed() => return Ok(()),
    };
    let device = opened.map_err(|_| NdError::Network("NetworkManager did not answer".into()))??;
    let result = tokio::select! {
        result = async {
            device.start_find().await?;
            *backoff = RETRY_BASE;
            let _ = tx.send(DiscoveryEvent::ProviderReady { provider: nd_core::provider::id::WFD_P2P }).await;
            run_discovery(&device, tx, known).await
        } => result,
        _ = tx.closed() => Ok(()),
    };
    match tokio::time::timeout(Duration::from_secs(5), device.stop_find()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(%err, "the Wi-Fi Direct scan did not stop"),
        Err(_) => tracing::warn!("the Wi-Fi Direct scan did not stop in time"),
    }
    result
}

/// The discovery loop: NM signals plus scan renewal.
///
/// Returns `Ok(())` when the stream's consumer went away, and `Err` when
/// communication with NetworkManager failed (the caller retries).
async fn run_discovery(
    device: &P2pDevice,
    tx: &tokio::sync::mpsc::Sender<DiscoveryEvent>,
    known: &mut HashSet<String>,
) -> Result<()> {
    use futures::future::{FusedFuture, FutureExt};

    // Peers already reported as "seen, but not offering themselves". Kept so
    // the log carries one line per device rather than one per announcement.
    let mut seen_without_wfd: HashSet<String> = HashSet::new();

    let mut events = Box::pin(device.peer_events().await?);
    // NetworkManager's scan expires; renewing it for a while is what makes a
    // receiver switched on after the app appear in the list.
    let mut renew = Box::pin(device.keep_finding().fuse());

    loop {
        if tx.is_closed() {
            return Ok(());
        }
        let event = tokio::select! {
            _ = tx.closed() => return Ok(()),
            event = events.next() => event,
            () = &mut renew, if !renew.is_terminated() => continue,
        };

        let Some(event) = event else {
            return Err(NdError::Network(
                "NetworkManager stopped sending peer events".into(),
            ));
        };

        let Some(message) = announcement(event, known, &mut seen_without_wfd) else {
            continue;
        };
        if tx.send(message).await.is_err() {
            return Ok(());
        }
    }
}

/// What `event` means for the list of receivers, if anything. `known` holds the
/// peers listed, `seen_without_wfd` those reported as not offering themselves.
fn announcement(
    event: PeerEvent,
    known: &mut HashSet<String>,
    seen_without_wfd: &mut HashSet<String>,
) -> Option<DiscoveryEvent> {
    match event {
        // Only peers advertising Wi-Fi Display are Miracast receivers.
        PeerEvent::Added(peer) if !peer.is_wfd => {
            // Tells a receiver never seen from one not offering itself: a
            // Fire TV advertises WFD only on its Display Mirroring screen.
            if seen_without_wfd.len() < nd_core::provider::MAX_RECEIVERS
                && seen_without_wfd.insert(peer.path.clone())
            {
                tracing::info!(
                    name = %sanitize_name(&peer.name),
                    mac = %peer.hw_address,
                    "Wi-Fi Direct peer found without Wi-Fi Display: it is not \
                     offering itself as a receiver. On a TV or projector, open the \
                     screen mirroring mode (on Fire TV: Settings › Display & Sounds \
                     › Display Mirroring)"
                );
            }
            // One that was listed has left its mirroring screen.
            known
                .remove(&peer.path)
                .then_some(DiscoveryEvent::Removed(peer.path))
        }
        PeerEvent::Added(peer) => {
            if known.len() >= nd_core::provider::MAX_RECEIVERS || !known.insert(peer.path.clone()) {
                return None;
            }
            let sink = WfdSink::new(&peer);
            tracing::info!(name = %sink.info.display_name, mac = %peer.hw_address, "Miracast sink found");
            Some(DiscoveryEvent::Added(Arc::new(sink) as Arc<dyn Sink>))
        }
        PeerEvent::Removed { path } => {
            seen_without_wfd.remove(&path);
            known.remove(&path).then_some(DiscoveryEvent::Removed(path))
        }
    }
}

/// A discovered Miracast sink.
pub struct WfdSink {
    info: SinkInfo,
    peer_path: String,
    status: SinkStatus,
    /// Signals that a running session should end. The session itself tears
    /// down the Wi-Fi Direct group, the RTSP server and the pipeline.
    cancel: std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

impl WfdSink {
    fn new(peer: &P2pPeer) -> Self {
        // The name comes off the network: sanitise it before displaying or
        // passing it on.
        let display_name = if peer.name.trim().is_empty() {
            peer.hw_address.clone()
        } else {
            sanitize_name(&peer.name)
        };
        Self {
            info: SinkInfo {
                id: peer.path.clone(),
                display_name,
                kind: SinkKind::WfdP2p,
                address: Some(peer.hw_address.clone()),
            },
            peer_path: peer.path.clone(),
            status: SinkStatus::new(),
            cancel: std::sync::Mutex::new(None),
        }
    }

    /// The peer's D-Bus path (for forming the P2P group).
    pub fn peer_path(&self) -> &str {
        &self.peer_path
    }
}

#[async_trait]
impl Sink for WfdSink {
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

    fn max_source_size(&self) -> Option<(u32, u32)> {
        Some(rtsp::MAX_SOURCE_SIZE)
    }

    async fn start_stream(&self, source: CaptureSource) -> Result<()> {
        self.status.set(SinkState::Connecting);

        let (tx, rx) = tokio::sync::watch::channel(false);
        *self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);

        let result = cast::run(self, source, &self.status, rx).await;

        *self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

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
        // Tells the session; it tears the P2P group down, closes the firewall
        // and stops the pipeline on its own, and `start_stream` returns.
        let cancel = self
            .cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tx) = cancel {
            let _ = tx.send(true);
        }
        self.status.reset();
        Ok(())
    }
}

/// Orchestration of a complete Miracast session.
pub mod cast {
    use super::*;
    use std::net::{IpAddr, SocketAddr};
    use std::time::Duration;

    use nd_net::firewall::{self, FirewallLease};
    use tokio::net::{TcpListener, TcpStream};

    use crate::rtsp::{RTSP_PORT, WfdCastConfig, cast_to_sink};

    /// Attempts at forming the P2P group (Realtek drivers tear down the first one).
    const CONNECT_ATTEMPTS: u32 = 4;
    /// Time per attempt until the group has an IP.
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
    /// How long to wait for the sink to open the RTSP connection.
    ///
    /// A receiver that works opens RTSP within seconds of the group forming.
    /// One that does not is cured by forming the group again, not by waiting
    /// longer.
    pub(crate) const ACCEPT_TIMEOUT: Duration = Duration::from_secs(20);

    /// How long to leave the radio alone between session attempts.
    const RETRY_SETTLE: Duration = Duration::from_secs(3);

    /// How many times to form the group and wait for the receiver.
    ///
    /// A receiver that completes the pairing and then never joins is the
    /// common Miracast failure, and it clears on a fresh group. Doing that
    /// automatically is the difference between "it did not work" and "it took
    /// a moment".
    const SESSION_ATTEMPTS: u32 = 3;

    /// Runs the whole session: P2P group → firewall → RTSP → streaming.
    ///
    /// # Errors
    ///
    /// The Wi-Fi Direct group cannot be formed, the firewall cannot be opened,
    /// the receiver never connects back, or the RTSP session fails. Ending
    /// through `cancel` is not an error.
    pub async fn run(
        sink: &WfdSink,
        source: CaptureSource,
        status: &SinkStatus,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        let device = P2pDevice::open().await?;
        let mut source = source;
        let mut last: Option<NdError> = None;

        for attempt in 1..=SESSION_ATTEMPTS {
            if *cancel.borrow() {
                return Ok(());
            }
            status.set(SinkState::Connecting);
            let connected = device
                .connect_and_wait_cancelled(
                    sink.peer_path(),
                    CONNECT_ATTEMPTS,
                    CONNECT_TIMEOUT,
                    &mut cancel,
                )
                .await;
            let (active, link) = match connected {
                Err(_) if *cancel.borrow() => return Ok(()),
                result => result?,
            };
            if *cancel.borrow() {
                return disconnect(&device, &active).await;
            }

            // Radio silence once the group is formed: forming it
            // depends on the radio being in a searching state, and silencing it
            // earlier would be pulling the bridge out from under us. From here
            // on, going on looking for peers would only disturb the link we
            // just established (`nd_core::radio`).
            let quiet = nd_core::radio::quiet();

            let mut lease = FirewallLease::noop();
            let outcome = run_session(
                &device,
                &active,
                link,
                source,
                status,
                &mut lease,
                cancel.clone(),
            )
            .await;
            // Always tear the group down, errors and cancellation included.
            // The receiver has to see it go away before it will accept a new
            // one, and the next attempt depends on that.
            let teardown = disconnect(&device, &active).await;
            drop(quiet);
            // After the group: firewalld may ask for a password to close them,
            // and the television must not stay connected while it waits.
            firewall::release(lease).await;

            match outcome {
                Ok(()) => return teardown,
                Err(NdError::SinkNeverConnected { capture, reason })
                    if attempt < SESSION_ATTEMPTS =>
                {
                    tracing::warn!(attempt, %reason, "the receiver never connected; trying again");
                    status.set(SinkState::Connecting);
                    // Two waits, not one delay for both: NetworkManager needs
                    // a moment to finish removing the activation, and the
                    // receiver needs to notice the group has gone before it
                    // will accept a new one.
                    tokio::select! { _ = tokio::time::sleep(RETRY_SETTLE) => {}, _ = cancel.changed() => return Ok(()) }
                    // The capture is handed back so the next attempt can use
                    // it: asking the portal again would put a permission
                    // dialog in front of someone who already agreed.
                    source = *capture;
                    last = Some(NdError::Protocol(reason));
                }
                Err(NdError::SinkNeverConnected { reason, .. }) => {
                    return Err(NdError::Protocol(reason));
                }
                Err(err) => return Err(err),
            }
        }

        Err(last.unwrap_or_else(|| {
            NdError::Protocol("the receiver never opened the connection".into())
        }))
    }

    /// Tears the group down. A failure is logged here because the caller
    /// returns the session's own error first when there is one.
    async fn disconnect(device: &P2pDevice, active: &zbus_types::ActivePath) -> Result<()> {
        device.disconnect(active).await.inspect_err(|err| {
            tracing::warn!(%err, "NetworkManager did not tear the Wi-Fi Direct group down");
        })
    }

    async fn run_session(
        device: &P2pDevice,
        active: &zbus_types::ActivePath,
        link: LinkAddress,
        source: CaptureSource,
        status: &SinkStatus,
        lease: &mut FirewallLease,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        status.set(SinkState::EnsuringFirewall);
        let interface = device.interface(active).await?.ok_or_else(|| {
            NdError::Network("the Wi-Fi Direct group has no network interface".into())
        })?;
        // Without this, where firewalld runs, the sink cannot reach TCP 7236
        // and the cast fails with no message at all.
        *lease = firewall::ensure_ports_open(&interface, cancel.clone()).await?;

        // Unknown counts as shared: the cap costs some sharpness, a shared
        // radio without it freezes the picture.
        let shared_radio = device
            .radio_shared_with_station()
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "could not tell whether the Wi-Fi radio is shared");
                true
            });
        serve(link, &interface, shared_radio, source, status, cancel).await
    }

    /// Whether a connection from `peer` came over the Wi-Fi Direct link: its
    /// address is in the link's subnet or in the link's neighbour table.
    fn is_link_peer(peer: IpAddr, link: LinkAddress, neighbours: &[String]) -> bool {
        link.contains(peer)
            || neighbours
                .iter()
                .any(|neighbour| neighbour.parse::<IpAddr>() == Ok(peer))
    }

    /// Opens the RTSP server the sink connects to.
    pub(crate) async fn listen(our_ip: IpAddr) -> Result<TcpListener> {
        TcpListener::bind((our_ip, RTSP_PORT))
            .await
            .map_err(|e| NdError::Network(format!("could not listen on {our_ip}:{RTSP_PORT}: {e}")))
    }

    /// The first connection from an address that `is_sink`. It becomes the RTP
    /// target, so one from elsewhere must not take the sink's place.
    pub(crate) async fn accept(
        listener: &TcpListener,
        is_sink: impl Fn(IpAddr) -> bool,
    ) -> Result<(TcpStream, SocketAddr)> {
        let mut refusal_logged = false;
        loop {
            let (stream, addr) = listener
                .accept()
                .await
                .map_err(|e| NdError::Network(e.to_string()))?;
            if is_sink(addr.ip()) {
                return Ok((stream, addr));
            }
            // Logged once: anyone on the LAN can repeat the connection.
            if !refusal_logged {
                tracing::warn!(%addr, "refused an RTSP connection that is not the sink's");
                refusal_logged = true;
            }
        }
    }

    /// Streams `source` over the RTSP connection the sink opened, until the
    /// session ends.
    pub(crate) async fn stream(
        connection: TcpStream,
        our_ip: IpAddr,
        sink_ip: IpAddr,
        shared_radio: bool,
        source: CaptureSource,
        status: &SinkStatus,
    ) -> Result<()> {
        status.set(SinkState::WaitStreaming);
        // The captured screen's aspect ratio guides the WFD mode choice when
        // the sink declares no native mode.
        let mut cfg = WfdCastConfig::new(our_ip, sink_ip, source.video_source())
            .with_audio(source.audio_source())
            .with_source_size(source.size_or((1920, 1080)));
        cfg.media = source.media.clone();
        cfg.shared_radio = shared_radio;
        let result = cast_to_sink(connection, cfg, status).await;
        // `source` has to live this long: the PipeWire fd is used by the
        // pipeline for the whole session.
        drop(source);
        result
    }

    async fn serve(
        link: LinkAddress,
        interface: &str,
        shared_radio: bool,
        source: CaptureSource,
        status: &SinkStatus,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        if *cancel.borrow() {
            return Ok(());
        }
        status.set(SinkState::WaitSocket);
        let our_ip = IpAddr::V4(link.ip);
        // Bound to the link's address, but under Linux's weak host model a
        // host on the LAN can reach it too, so each peer is checked below.
        let listener = listen(our_ip).await?;
        tracing::info!(%our_ip, "RTSP/WFD server listening; waiting for the sink");

        let over_the_link = |ip| is_link_peer(ip, link, &nd_net::p2p::peers_on_link(interface));
        let accepted = tokio::select! {
            accepted = tokio::time::timeout(
                ACCEPT_TIMEOUT,
                accept(&listener, over_the_link),
            ) => accepted,
            _ = cancel.changed() => return Ok(()),
        };
        let Ok(accepted) = accepted else {
            return Err(NdError::SinkNeverConnected {
                capture: Box::new(source),
                reason: never_connected_reason(interface),
            });
        };
        let (connection, addr) = accepted?;
        tracing::info!(%addr, "the sink connected");

        // The RTSP session runs until TEARDOWN, an error, or the user stopping it.
        tokio::select! {
            result = stream(connection, our_ip, addr.ip(), shared_radio, source, status) => result,
            _ = cancel.changed() => {
                tracing::info!("Miracast session ended at the user's request");
                Ok(())
            }
        }
    }

    /// Why the receiver never opened RTSP. Which step failed changes the
    /// advice, so look before speaking: did anything at all take an address
    /// on this link?
    fn never_connected_reason(interface: &str) -> String {
        let peers = nd_net::p2p::peers_on_link(interface);
        if peers.is_empty() {
            tracing::warn!(
                interface,
                "nothing joined the Wi-Fi Direct link; the receiver paired and dropped"
            );
            "the receiver paired and then never joined".to_string()
        } else {
            tracing::warn!(?peers, "the receiver joined but never opened RTSP");
            "the receiver joined but never started mirroring — check that Screen \
             Mirroring is still open on it"
                .to_string()
        }
    }

    /// An alias for the D-Bus path type, to keep `zbus` out of the signature.
    pub mod zbus_types {
        pub use zbus::OwnedObjectPath as ActivePath;
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[tokio::test]
        async fn stranger_never_takes_the_sinks_place() {
            let link = LinkAddress {
                ip: Ipv4Addr::LOCALHOST,
                prefix: 32,
            };
            let status = SinkStatus::new();
            let (_stop, cancel) = tokio::sync::watch::channel(false);
            let source = CaptureSource::media_file(
                nd_core::capture::MediaPlayback {
                    control: None,
                    start: None,
                    source: nd_core::media::MediaSource::File("/nonexistent.mp4".into()),
                    kind: nd_core::media::MediaKind::Video,
                    title: String::new(),
                    tracks: Default::default(),
                },
                (1920, 1080),
            );
            let served = serve(link, "nd-no-link", false, source, &status, cancel);
            let connect = async |from: [u8; 4]| {
                let socket = tokio::net::TcpSocket::new_v4()?;
                socket.bind((from, 0).into())?;
                socket.connect(([127, 0, 0, 1], RTSP_PORT).into()).await
            };
            let sinks = async {
                let mut stranger = loop {
                    match connect([127, 0, 0, 2]).await {
                        Ok(stream) => break stream,
                        Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                };
                let mut sent = Vec::new();
                let closed = stranger.read_to_end(&mut sent).await;
                assert!(closed.is_err() || sent.is_empty(), "spoke to a stranger");

                let mut sink = connect([127, 0, 0, 1]).await.unwrap();
                let mut request = [0; 7];
                sink.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"OPTIONS");
                // Nothing streams before the negotiation ends.
                assert_eq!(status.state(), SinkState::WaitStreaming);
                sink.write_all(b"TEARDOWN * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
                    .await
                    .unwrap();
                sink.read_to_end(&mut sent).await.unwrap();
                Ok(())
            };
            // Another program holding the port ends the test instead of leaving
            // the sinks knocking.
            tokio::try_join!(served, sinks).unwrap();
        }

        #[test]
        fn only_link_peers_accepted() {
            let link = LinkAddress {
                ip: Ipv4Addr::new(192, 168, 49, 1),
                prefix: 24,
            };
            let ip = |text: &str| text.parse::<IpAddr>().unwrap();
            let neighbours = ["10.0.0.5".to_string()];

            assert!(is_link_peer(ip("192.168.49.37"), link, &[]));
            // A sink that kept an address outside the group's subnet still
            // reached us over the link.
            assert!(is_link_peer(ip("10.0.0.5"), link, &neighbours));
            // The machine's LAN reaches the link address too (weak host model).
            assert!(!is_link_peer(ip("192.168.1.66"), link, &neighbours));
            assert!(!is_link_peer(ip("192.168.1.66"), link, &[]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withdrawn_offer_leaves_the_list() {
        let peer = |is_wfd| {
            PeerEvent::Added(P2pPeer {
                path: "/peer/1".into(),
                name: "TV".into(),
                hw_address: "02:00:00:00:00:01".into(),
                is_wfd,
            })
        };
        let (mut known, mut seen) = (HashSet::new(), HashSet::new());
        let mut told = |event| match announcement(event, &mut known, &mut seen) {
            Some(DiscoveryEvent::Added(sink)) => format!("added {}", sink.info().id),
            Some(DiscoveryEvent::Removed(id)) => format!("removed {id}"),
            Some(_) => "other".into(),
            None => "nothing".into(),
        };
        for (event, expected) in [
            (peer(false), "nothing"),
            (peer(true), "added /peer/1"),
            (peer(true), "nothing"),
            (peer(false), "removed /peer/1"),
            (peer(false), "nothing"),
            (peer(true), "added /peer/1"),
            (
                PeerEvent::Removed {
                    path: "/peer/1".into(),
                },
                "removed /peer/1",
            ),
            (
                PeerEvent::Removed {
                    path: "/peer/1".into(),
                },
                "nothing",
            ),
        ] {
            let shown = format!("{event:?}");
            assert_eq!(told(event), expected, "{shown}");
        }
    }
}
