//! Finding receivers: which providers run, and how their events reach the
//! receiver list.

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::mpsc;

use nd_chromecast::{MdnsProvider, ServiceKind};
use nd_core::capture::SourceType;
use nd_core::meta::MetaProvider;
use nd_core::provider::{DiscoveryEvent, Provider};
use nd_core::settings::Protocol;
use nd_core::sink::{Sink, SinkKind};
use nd_wfd::WfdP2pProvider;
use nd_wfd::mice::{self, MiceSink};

use super::{EMPTY_HINT_AFTER, Engine, Event, SEARCH_ONCE_FOR};
use crate::wire::{Issue, Status, StatusKind};

impl Engine {
    pub(super) fn discovery_event(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Added(sink) => self.listed(sink, false),
            DiscoveryEvent::Updated(sink) => self.listed(sink, true),
            DiscoveryEvent::Removed(id) => {
                self.registry.remove(&id);
                // The row of a running session stays until it ends: it may
                // have missed one announcement only.
                if self.running_sink(&id).is_none() {
                    self.order.retain(|listed| listed != &id);
                }
                self.refresh_status();
            }
            DiscoveryEvent::ProviderUnavailable { provider, reason } => {
                // A computer without Wi-Fi has nothing to fix; it is worth a
                // banner only to someone who asked for Miracast alone.
                if provider == nd_core::provider::id::WFD_P2P
                    && reason.contains(nd_net::p2p::NO_WIFI_ADAPTER)
                    && self.settings.protocol != Protocol::Miracast
                {
                    self.issues.retain(|old| old.provider != provider);
                    return;
                }
                let issue = Issue {
                    provider: provider.to_string(),
                    reason,
                };
                self.issues.retain(|old| old.provider != issue.provider);
                self.issues.push(issue);
            }
            DiscoveryEvent::ProviderReady { provider } => {
                self.issues.retain(|issue| issue.provider != provider);
            }
        }
    }

    /// Lists a receiver, or takes what changed about one already listed.
    fn listed(&mut self, sink: Arc<dyn Sink>, updated: bool) {
        let id = sink.info().id;
        if !self.registry.contains_key(&id)
            && self.registry.len() >= nd_core::provider::MAX_RECEIVERS
        {
            return;
        }
        if !self.order.contains(&id) {
            self.order.push(id.clone());
        }
        // A receiver announces itself again while it plays. The entry of the
        // running session stays, to carry the failure it may end with, unless
        // the receiver now answers elsewhere.
        let same_session = self.running_sink(&id).is_some()
            && self
                .registry
                .get(&id)
                .is_some_and(|listed| listed.info() == sink.info());
        if updated || !same_session {
            self.registry.insert(id, sink);
        }
        self.searching = false;
        self.refresh_status();
    }

    pub(super) fn abort_discovery(&mut self) {
        if let Some(task) = self.discovery.take() {
            task.abort();
        }
        self.searching = false;
        self.generation += 1;
    }

    pub(super) fn apply_discovery_preference(&mut self) {
        if self.settings.auto_discovery {
            self.rescan();
        } else {
            self.abort_discovery();
            self.refresh_status();
        }
    }

    pub(super) fn rescan(&mut self) {
        if matches!(
            self.status.kind(),
            Some(StatusKind::Error | StatusKind::NdiRuntimeMissing)
        ) {
            self.status = Status::of(StatusKind::Idle);
        }
        self.abort_discovery();
        self.issues.clear();
        self.searching = true;
        let running = self
            .order
            .iter()
            .find(|id| self.running_sink(id).is_some())
            .cloned();
        self.registry.retain(|id, _| Some(id) == running.as_ref());
        self.order.retain(|id| Some(id) == running.as_ref());
        self.refresh_status();
        self.start_discovery();
    }

    pub(super) fn start_discovery(&mut self) {
        let (handle, registration) = futures::future::AbortHandle::new_pair();
        let generation = self.generation;
        let protocol = self.settings.protocol;
        let events = self.events.clone();
        tokio::spawn(async move {
            let _ = futures::future::Abortable::new(
                run_discovery(events, generation, protocol),
                registration,
            )
            .await;
        });
        let events = self.events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(EMPTY_HINT_AFTER).await;
            let _ = events.send(Event::SearchTimedOut(generation)).await;
        });
        if !self.settings.auto_discovery {
            let events = self.events.clone();
            tokio::spawn(async move {
                tokio::time::sleep(SEARCH_ONCE_FOR).await;
                let _ = events.send(Event::SearchEnded(generation)).await;
            });
        }
        self.discovery = Some(handle);
    }

    pub(super) fn probe_virtual_support(&mut self) {
        let events = self.events.clone();
        tokio::spawn(async move {
            // No sink yet: this only asks whether a virtual screen is possible.
            let backend = nd_capture::select_backend_for(
                SourceType::Virtual,
                None,
                None,
                nd_capture::Requester::Window,
            )
            .await;
            let supported = backend.supported_sources().await;
            let _ = events
                .send(Event::VirtualSupported(
                    supported.contains(&SourceType::Virtual),
                ))
                .await;
        });
    }
}

/// What to browse for over mDNS under the chosen protocol, all on one daemon:
/// each would open its own socket on 5353 and copy the multicast traffic.
fn mdns_services(protocol: Protocol) -> Vec<ServiceKind> {
    // Both Miracast and on the local network, so no choice leaves it out.
    let mut services = vec![ServiceKind {
        service_type: mice::SERVICE_TYPE,
        kind: SinkKind::WfdMice,
        sink: MiceSink::announced,
    }];
    if matches!(protocol, Protocol::Auto | Protocol::Cast) {
        services.extend([ServiceKind::CHROMECAST, ServiceKind::AIRPLAY]);
    }
    services
}

/// Runs discovery across the chosen providers and reports to the engine.
async fn run_discovery(events: mpsc::Sender<Event>, generation: u64, protocol: Protocol) {
    let mut providers: Vec<Arc<dyn Provider>> = Vec::new();

    // A preference for one protocol is honoured by not starting the other.
    // Filtering the list afterwards would leave the radio scanning for Wi-Fi
    // Direct peers during a Cast session, which is the contention the
    // preference exists to avoid.
    match MdnsProvider::new(mdns_services(protocol)) {
        Ok(provider) => providers.push(Arc::new(provider)),
        Err(err) => {
            let _ = events
                .send(Event::Discovery(
                    DiscoveryEvent::ProviderUnavailable {
                        provider: nd_core::provider::id::MDNS,
                        reason: err.to_string(),
                    },
                    generation,
                ))
                .await;
        }
    }
    if matches!(protocol, Protocol::Auto | Protocol::Cast) {
        // SSDP, not mDNS: the two discovery protocols share nothing, so a
        // DLNA television is invisible to the browse above and this one is
        // invisible to a Chromecast. Both have to run.
        providers.push(Arc::new(nd_dlna::DlnaProvider));
    }
    if matches!(protocol, Protocol::Auto | Protocol::Miracast) {
        providers.push(Arc::new(WfdP2pProvider));
    }
    if std::env::var_os("NETWORK_DISPLAYS_DUMMY").is_some() {
        providers.push(Arc::new(nd_core::dummy::DummyProvider));
    }

    let meta = MetaProvider::new(providers);
    let mut stream = meta.discover().await;
    while let Some(event) = stream.next().await {
        if events
            .send(Event::Discovery(event, generation))
            .await
            .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, sink};

    #[test]
    fn discovery_bounds_receivers_and_diagnostics() {
        let mut engine = engine();
        for index in 0..nd_core::provider::MAX_RECEIVERS + 10 {
            engine.discovery_event(DiscoveryEvent::Added(sink(&index.to_string())));
            engine.discovery_event(DiscoveryEvent::ProviderUnavailable {
                provider: "test",
                reason: index.to_string(),
            });
        }
        assert_eq!(engine.registry.len(), nd_core::provider::MAX_RECEIVERS);
        assert_eq!(engine.order.len(), nd_core::provider::MAX_RECEIVERS);
        assert_eq!(engine.issues.len(), 1);
        engine.discovery_event(DiscoveryEvent::Removed("0".into()));
        engine.discovery_event(DiscoveryEvent::Added(sink("new")));
        assert!(engine.registry.contains_key("new"));
    }

    #[test]
    fn streaming_receiver_survives_dropout() {
        let mut engine = engine();
        engine.searching = false;
        engine.order.push("a".into());
        engine.registry.insert("a".into(), sink("a"));
        engine.active_cast = Some("a".into());
        engine.active_sink = Some(sink("a"));
        engine.discovery_event(DiscoveryEvent::Removed("a".into()));
        engine.publish();
        assert_eq!(engine.snapshots.borrow().receivers.len(), 1);
        // Gone for good, it leaves the list with its session.
        engine.event(Event::CastFinished {
            id: "a".into(),
            error: None,
            ndi_runtime_unavailable: false,
        });
        engine.publish();
        assert!(engine.snapshots.borrow().receivers.is_empty());
        assert_eq!(engine.status, Status::of(StatusKind::Empty));
    }

    #[tokio::test]
    async fn receiver_playing_files_stays_listed() {
        let mut engine = engine();
        engine.settings.auto_discovery = false;
        engine.settings.protocol = Protocol::Cast;
        for id in ["a", "b"] {
            engine.discovery_event(DiscoveryEvent::Added(sink(id)));
        }
        engine.media_target = Some(sink("a"));
        let listed = |engine: &mut Engine| {
            engine.publish();
            let receivers = &engine.snapshots.borrow().receivers;
            receivers.iter().map(|r| r.id.clone()).collect::<Vec<_>>()
        };
        engine.rescan();
        assert_eq!(listed(&mut engine), ["a"]);
        engine.discovery_event(DiscoveryEvent::Removed("a".into()));
        assert_eq!(listed(&mut engine), ["a"]);
        engine.media_target = None;
        assert!(listed(&mut engine).is_empty());
    }

    #[tokio::test]
    async fn one_search_ends_with_discovery_off() {
        let mut engine = engine();
        engine.settings.auto_discovery = false;
        engine.settings.protocol = Protocol::Cast;
        engine.rescan();
        assert_eq!(engine.status, Status::of(StatusKind::Searching));
        let generation = engine.generation;
        engine.discovery_event(DiscoveryEvent::Added(sink("a")));
        engine.event(Event::SearchEnded(generation - 1));
        assert!(engine.discovery.is_some());
        assert_eq!(engine.status, Status::found(1));
        engine.event(Event::SearchEnded(generation));
        assert!(engine.discovery.is_none());
        // What the ended search still had to say is not heard.
        engine.event(Event::Discovery(
            DiscoveryEvent::Removed("a".into()),
            generation,
        ));
        assert_eq!(engine.status, Status::found(1));

        // Nothing found is said until the search ends.
        engine.rescan();
        engine.event(Event::SearchTimedOut(engine.generation));
        assert_eq!(engine.status, Status::of(StatusKind::Empty));
        engine.event(Event::SearchEnded(engine.generation));
        assert_eq!(engine.status, Status::of(StatusKind::DiscoveryOff));
    }

    #[test]
    fn announcements_keep_a_running_session() {
        let mut engine = engine();
        let playing = sink("a");
        engine.order.push("a".into());
        engine.registry.insert("a".into(), playing.clone());
        engine.active_cast = Some("a".into());
        engine.active_sink = Some(playing.clone());
        engine.discovery_event(DiscoveryEvent::Added(sink("a")));
        assert!(Arc::ptr_eq(&engine.registry["a"], &playing));
        let moved = sink("a");
        engine.discovery_event(DiscoveryEvent::Updated(moved.clone()));
        assert!(Arc::ptr_eq(&engine.registry["a"], &moved));
        assert!(Arc::ptr_eq(engine.active_sink.as_ref().unwrap(), &playing));
    }

    #[test]
    fn preferred_protocol_decides_what_is_browsed() {
        let kinds = |protocol| {
            mdns_services(protocol)
                .iter()
                .map(|s| s.kind)
                .collect::<Vec<_>>()
        };
        let network = [SinkKind::WfdMice, SinkKind::Chromecast, SinkKind::AirPlay];
        assert_eq!(kinds(Protocol::Auto), network);
        assert_eq!(kinds(Protocol::Cast), network);
        assert_eq!(kinds(Protocol::Miracast), [SinkKind::WfdMice]);
    }

    #[test]
    fn missing_wifi_shown_for_miracast_only() {
        let no_wifi = || DiscoveryEvent::ProviderUnavailable {
            provider: nd_core::provider::id::WFD_P2P,
            reason: nd_core::NdError::Unsupported(format!(
                "{}. Miracast needs one",
                nd_net::p2p::NO_WIFI_ADAPTER
            ))
            .to_string(),
        };
        let mut engine = engine();
        engine.discovery_event(no_wifi());
        assert!(engine.issues.is_empty());
        engine.settings.protocol = Protocol::Miracast;
        engine.discovery_event(no_wifi());
        assert_eq!(engine.issues.len(), 1);
    }
}
