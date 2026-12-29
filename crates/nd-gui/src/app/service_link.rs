//! The window's link to the session service: one D-Bus connection that reads
//! every published property, follows their changes, renews the window's lease
//! and reconnects after the service goes away.
//!
//! [`ServiceState`] holds what the service last published and converts it into
//! what the pages draw. The status line and the refusals are left to
//! [`super::wording`].

use std::path::PathBuf;
use std::time::Duration;

use futures::StreamExt;
use relm4::prelude::*;

use nd_core::media::PlaybackState;
use nd_service::MediaStatus;
use nd_service::dbus::ServiceProxy;
use nd_service::wire::{self, StatusKind};

use super::wording::describe_status;
use super::{AppCmd, AppModel};
use crate::pages::{DeviceEntry, SessionInfo};
use crate::tr;

/// How soon a second press on Share is the same one.
const DOUBLE_PRESS: Duration = Duration::from_secs(2);

/// What the service last told us. Everything drawn comes from here.
#[derive(Clone, PartialEq)]
pub(crate) struct ServiceState {
    pub(super) receivers: Vec<wire::Receiver>,
    pub(super) session: wire::Session,
    pub(super) link_probe: String,
    pub(super) status: wire::Status,
    pub(super) issues: Vec<wire::Issue>,
    pub(super) media: wire::Media,
    pub(super) virtual_available: bool,
}

/// relm4 logs every command output, and a session holds a URL and its PIN.
impl std::fmt::Debug for ServiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceState")
            .field("status", &self.status.kind)
            .finish_non_exhaustive()
    }
}

impl Default for ServiceState {
    fn default() -> Self {
        Self {
            receivers: Vec::new(),
            session: wire::Session::idle(),
            link_probe: wire::link_probe::PENDING.into(),
            status: wire::Status::of(StatusKind::Searching),
            issues: Vec::new(),
            media: wire::Media::idle(),
            virtual_available: false,
        }
    }
}

/// Why the window lost, or never had, its link to the service.
#[derive(Debug, PartialEq)]
pub(crate) enum LinkFailure {
    /// No program on the session bus provides the service's name.
    NotInstalled,
    Lost(String),
}

impl LinkFailure {
    fn from_call(error: zbus::fdo::Error) -> Self {
        match error {
            zbus::fdo::Error::ServiceUnknown(_) => Self::NotInstalled,
            other => Self::Lost(other.to_string()),
        }
    }
}

impl From<zbus::Error> for LinkFailure {
    fn from(error: zbus::Error) -> Self {
        Self::Lost(error.to_string())
    }
}

impl From<String> for LinkFailure {
    fn from(reason: String) -> Self {
        Self::Lost(reason)
    }
}

impl From<&str> for LinkFailure {
    fn from(reason: &str) -> Self {
        Self::Lost(reason.to_owned())
    }
}

/// A proxy whose `Debug` does not print its property cache: relm4 logs every
/// command output at `info`, and `ServiceProxy`'s own `Debug` is the whole
/// cache, including session URLs and PINs.
pub struct Connection(pub(super) ServiceProxy<'static>);

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Connection")
    }
}

const FIRST_RETRY: Duration = Duration::from_secs(2);

/// Keeps the window told about the service, reconnecting after each loss.
pub(super) fn follow_the_service(sender: &ComponentSender<AppModel>) {
    sender.command(|out, shutdown| {
        shutdown
            .register(async move {
                let mut retry = FIRST_RETRY;
                loop {
                    let Err(failure) = follow_connection(&out, &mut retry).await;
                    if out.send(AppCmd::Unreachable(failure)).is_err() {
                        return;
                    }
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(Duration::from_secs(30));
                }
            })
            .drop_on_shutdown()
    });
}

/// Follows the service over one connection until it is lost, and tells why;
/// resets `retry` once the service has answered. Subscribes before reading, so
/// no change between the two is missed.
async fn follow_connection(
    out: &relm4::Sender<AppCmd>,
    retry: &mut Duration,
) -> Result<std::convert::Infallible, LinkFailure> {
    let connection = zbus::Connection::session().await?;
    let service = ServiceProxy::builder(&connection)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let properties = zbus::fdo::PropertiesProxy::builder(&connection)
        .destination(nd_service::BUS_NAME)
        .path(nd_service::OBJECT_PATH)
        .build()
        .await?;
    let mut changes = properties.receive_properties_changed().await?;
    let bus = zbus::fdo::DBusProxy::new(&connection).await?;
    let mut owners = bus
        .receive_name_owner_changed_with_args(&[(0, nd_service::BUS_NAME)])
        .await?;
    let mut state = read_state(&properties).await?;
    *retry = FIRST_RETRY;
    let send = |command| out.send(command).map_err(|_| "window closed");
    send(AppCmd::Connected(Box::new(Connection(service.clone()))))?;
    send(AppCmd::State(Box::new(state.clone())))?;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(60));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            change = changes.next() => {
                let change = change.ok_or("service subscription ended")?;
                if state.apply_change(&change, &properties).await? {
                    send(AppCmd::State(Box::new(state.clone())))?;
                }
            }
            owner = owners.next() => {
                let owner = owner.ok_or("session bus subscription ended")?;
                let args = owner.args()?;
                if args.new_owner().is_none() || args.old_owner().is_some() {
                    return Err("sharing service disconnected".into());
                }
            }
            _ = heartbeat.tick() => {
                tokio::time::timeout(Duration::from_secs(5), service.keep_alive())
                    .await
                    .map_err(|_| "sharing service did not answer")??;
            }
        }
    }
}

impl ServiceState {
    /// Takes in what `change` says; `false` when it is of another interface.
    async fn apply_change(
        &mut self,
        change: &zbus::fdo::PropertiesChanged,
        properties: &zbus::fdo::PropertiesProxy<'_>,
    ) -> Result<bool, LinkFailure> {
        let args = change.args()?;
        if args.interface_name().as_str() != nd_service::dbus::INTERFACE {
            return Ok(false);
        }
        if args.invalidated_properties().is_empty() {
            for (name, value) in args.changed_properties() {
                let value = value.try_to_owned().map_err(|err| err.to_string())?;
                self.apply_property(name, value)?;
            }
        } else {
            *self = read_state(properties).await?;
        }
        Ok(true)
    }

    fn apply_property(&mut self, name: &str, value: zbus::OwnedVariant) -> Result<(), String> {
        use zbus::Error;
        match name {
            "Receivers" => self.receivers = value.try_into().map_err(|e: Error| e.to_string())?,
            "Session" => self.session = value.try_into().map_err(|e: Error| e.to_string())?,
            "LinkProbe" => self.link_probe = value.try_into().map_err(|e: Error| e.to_string())?,
            "Status" => self.status = value.try_into().map_err(|e: Error| e.to_string())?,
            "Issues" => self.issues = value.try_into().map_err(|e: Error| e.to_string())?,
            "Media" => self.media = value.try_into().map_err(|e: Error| e.to_string())?,
            "VirtualAvailable" => {
                self.virtual_available = value.try_into().map_err(|e: Error| e.to_string())?
            }
            _ => {}
        }
        Ok(())
    }

    /// The receivers, as the pages want them.
    pub(super) fn entries(&self) -> Vec<DeviceEntry> {
        self.receivers.iter().map(DeviceEntry::from_wire).collect()
    }

    /// What is shared right now: a session, or the files a receiver plays,
    /// which leave the session idle.
    pub(super) fn session_info(&self) -> Option<SessionInfo> {
        let session = &self.session;
        let stopping = self.status.is(StatusKind::Stopping);
        if session.is_idle() {
            let media = &self.media;
            return media
                .active
                .then(|| SessionInfo::playback(&media.title, media.index, media.total, stopping));
        }
        let kind = wire::kind_from_name(&session.kind);
        let round_trip =
            (self.link_probe == wire::link_probe::AVAILABLE).then_some(session.round_trip_ms);
        Some(SessionInfo {
            id: session.id.clone(),
            name: session.display_name.clone(),
            kind,
            protocol: kind
                .map(crate::pages::protocol_label)
                .unwrap_or_else(|| session.kind.clone()),
            address: session.address.clone(),
            // The mode the two ends negotiated, empty until they have: the
            // preference would misstate a link that settled lower.
            mode: super::wording::with_shortfall(
                crate::pages::describe_mode(
                    session.width,
                    session.height,
                    session.fps,
                    session.receivers,
                ),
                &self.status,
            ),
            activity: if stopping {
                tr!("Stopping…")
            } else {
                wire::state_from_name(&session.state)
                    .map(crate::pages::state_label)
                    .unwrap_or_default()
            },
            stopping,
            measurable: session.measurable,
            probe_failed: self.link_probe == wire::link_probe::UNREACHABLE,
            round_trip_ms: round_trip,
            access: (!session.url.is_empty()).then(|| nd_core::sink::SinkAccess {
                url: session.url.clone(),
                pin: session.pin.clone(),
            }),
        })
    }

    /// Whether the share asked of `id` some time ago is still opening, its
    /// source being chosen in the portal's dialog for example. A receiver that
    /// fetches files says nothing of its own, so a moment counts too.
    pub(super) fn opening(&self, id: &str, asked: Duration) -> bool {
        let connecting = self.status.is(StatusKind::Connecting) && self.session.id == id;
        connecting || (asked < DOUBLE_PRESS && !self.status.is(StatusKind::Stopping))
    }

    /// The status line under the window title.
    pub(super) fn describe(&self) -> String {
        // The service counts the receivers it can only list, too.
        let castable = self.receivers.iter().filter(|r| r.castable).count();
        describe_status(&self.status, &self.session, castable)
    }

    /// The playback the media page draws, from the service's [`wire::Media`].
    pub(super) fn media_status(&self) -> MediaStatus {
        let media = &self.media;
        MediaStatus {
            position: media.index as usize,
            total: media.total as usize,
            title: media.title.clone(),
            queue: media.queue.iter().map(PathBuf::from).collect(),
            playback: PlaybackState {
                paused: media.paused,
                seconds: media.position_ms as f64 / 1000.0,
                duration: (media.duration_ms > 0).then_some(media.duration_ms as f64 / 1000.0),
                can_pause: media.can_pause,
                can_seek: media.can_seek,
                ..Default::default()
            },
            finished: media.finished,
            error: (!media.detail.is_empty()).then(|| media.detail.clone()),
            control_error: (!media.control_detail.is_empty()).then(|| media.control_detail.clone()),
        }
    }
}

/// Reads every published property at once. A missing property fails the
/// connection instead of drawing its default as if the service had said so.
async fn read_state(
    properties: &zbus::fdo::PropertiesProxy<'_>,
) -> Result<ServiceState, LinkFailure> {
    let values = tokio::time::timeout(
        Duration::from_secs(5),
        properties.get_all(
            nd_service::dbus::INTERFACE
                .try_into()
                .map_err(|e: zbus::Error| e.to_string())?,
        ),
    )
    .await
    .map_err(|_| "sharing service did not answer")?
    .map_err(LinkFailure::from_call)?;
    let mut state = ServiceState::default();
    for required in [
        "Receivers",
        "Session",
        "LinkProbe",
        "Status",
        "Issues",
        "Media",
        "VirtualAvailable",
    ] {
        if !values.contains_key(required) {
            return Err(format!("service is missing {required}").into());
        }
    }
    for (name, value) in values {
        state.apply_property(&name, value)?;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_unknown_means_uninstalled() {
        let unknown = zbus::fdo::Error::ServiceUnknown("no .service file".into());
        assert_eq!(LinkFailure::from_call(unknown), LinkFailure::NotInstalled);
        let failed = zbus::fdo::Error::Failed("crashed".into());
        assert!(matches!(
            LinkFailure::from_call(failed),
            LinkFailure::Lost(_)
        ));
    }

    #[test]
    fn logged_state_hides_the_access() {
        let mut state = ServiceState::default();
        state.session.url = "http://192.168.1.20:8080/secret".into();
        state.session.pin = "4821".into();
        let logged = format!("{:?}", AppCmd::State(Box::new(state)));
        assert!(!logged.contains("secret"), "{logged}");
        assert!(!logged.contains("4821"), "{logged}");
    }

    #[test]
    fn files_playing_show_as_shared() {
        let mut state = ServiceState::default();
        assert_eq!(state.session_info(), None);
        state.media = wire::Media {
            active: true,
            title: "Song".into(),
            index: 1,
            total: 2,
            ..wire::Media::idle()
        };
        let playing = state.session_info().expect("files play");
        assert_eq!(playing.name, "Song");
        assert!(!playing.stopping);
        state.status = wire::Status::of(StatusKind::Stopping);
        assert!(state.session_info().is_some_and(|info| info.stopping));
    }

    #[test]
    fn share_opens_until_it_connects() {
        let (soon, later) = (Duration::from_millis(300), Duration::from_secs(30));
        let mut state = ServiceState::default();
        state.session.id = "tv".into();
        for (kind, just_pressed, waited) in [
            (StatusKind::Connecting, true, true),
            (StatusKind::Sending, true, false),
            (StatusKind::Streaming, true, false),
            (StatusKind::Stopping, false, false),
        ] {
            state.status = wire::Status::of(kind);
            assert_eq!(state.opening("tv", soon), just_pressed, "{kind:?}");
            assert_eq!(state.opening("tv", later), waited, "{kind:?}");
        }
        state.status = wire::Status::of(StatusKind::Connecting);
        assert!(!state.opening("other", later));
    }

    #[test]
    fn session_being_stopped_says_so() {
        let mut state = ServiceState::default();
        state.session.id = "tv".into();
        state.session.state = "streaming".into();
        assert_eq!(state.session_info().unwrap().activity, tr!("Streaming"));
        state.status = wire::Status::of(StatusKind::Stopping);
        let stopping = state.session_info().unwrap();
        assert_eq!(stopping.activity, tr!("Stopping…"));
        assert!(stopping.stopping);
    }

    #[test]
    fn media_reaches_page_complete() {
        let media = wire::Media {
            active: true,
            title: "Song".into(),
            queue: vec!["/music/a.mp3".into(), "/music/b.mp3".into()],
            index: 1,
            total: 2,
            position_ms: 30_500,
            duration_ms: 240_000,
            paused: true,
            can_pause: true,
            can_seek: false,
            finished: true,
            detail: String::new(),
            control_detail: "seek refused".into(),
        };
        let state = ServiceState {
            media,
            ..ServiceState::default()
        };
        let status = state.media_status();
        assert_eq!(
            (status.title.as_str(), status.position, status.total),
            ("Song", 1, 2)
        );
        let queue = ["/music/a.mp3", "/music/b.mp3"].map(PathBuf::from);
        assert_eq!(status.queue, queue);
        assert!(status.playback.paused && status.finished);
        assert_eq!(status.playback.seconds, 30.5);
        assert_eq!(status.playback.duration, Some(240.0));
        assert!(status.playback.can_pause && !status.playback.can_seek);
        assert_eq!(status.error, None);
        assert_eq!(status.control_error.as_deref(), Some("seek refused"));
    }
}
