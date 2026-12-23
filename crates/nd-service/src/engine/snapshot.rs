//! The published state: one value a client can draw from.

use nd_chromecast::media::MediaStatus;
use nd_core::settings::Settings;
use nd_core::sink::SinkState;

use super::Engine;
use crate::wire::{self, Issue, Media, Receiver, Session, Status, StatusKind, refusal};

/// Everything a client needs to draw, in one value.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub receivers: Vec<Receiver>,
    pub session: Session,
    pub link_probe: String,
    pub status: Status,
    pub issues: Vec<Issue>,
    pub media: Media,
    pub media_owner: Option<MediaOwner>,
    pub media_volume: Option<f64>,
    pub media_muted: Option<bool>,
    /// How many calls are still reading the files they were given.
    pub reading: u32,
    pub virtual_available: bool,
    pub settings: Settings,
    pub last_client_activity: Option<tokio::time::Instant>,
    /// A client asked for a fresh process: exit as soon as nothing is shared.
    pub restart_requested: bool,
}

impl Snapshot {
    /// The state before anything has happened. Takes the preferences rather
    /// than inventing them: `Settings` is read from disk, and a default here
    /// would publish "discovery is on" to a client whose file says otherwise.
    pub fn initial(settings: Settings) -> Self {
        Self {
            receivers: Vec::new(),
            session: Session::idle(),
            link_probe: wire::link_probe::PENDING.into(),
            status: Status::of(if settings.auto_discovery {
                StatusKind::Searching
            } else {
                StatusKind::DiscoveryOff
            }),
            issues: Vec::new(),
            media: Media::idle(),
            media_owner: None,
            media_volume: None,
            media_muted: None,
            reading: 0,
            virtual_available: false,
            settings,
            last_client_activity: None,
            restart_requested: false,
        }
    }

    /// Why files for `target` would be refused as things stand, from a player
    /// when `controlled`.
    pub(crate) fn file_refusal(&self, target: &str, controlled: bool) -> Option<&'static str> {
        match self.receivers.iter().find(|receiver| receiver.id == target) {
            None => Some(refusal::UNKNOWN_RECEIVER),
            Some(receiver) if !receiver.castable => Some(refusal::NOT_CASTABLE),
            Some(_) if !self.session.is_idle() || self.media.active => {
                Some(refusal::STREAM_RUNNING)
            }
            Some(receiver) if controlled && !takes_player_controls(receiver) => {
                Some(refusal::NO_PLAYER_CONTROLS)
            }
            Some(_) => None,
        }
    }
}

fn takes_player_controls(receiver: &Receiver) -> bool {
    wire::kind_from_name(&receiver.kind).is_some_and(|kind| kind.takes_player_controls())
}

/// The D-Bus connection and session that may issue player controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaOwner {
    pub id: String,
    pub sender: String,
    pub receiver: String,
}

impl Engine {
    /// The receivers in the order they are shown, a refused one with its reason.
    fn published_receivers(&self) -> Vec<Receiver> {
        self.order
            .iter()
            .filter_map(|id| {
                let sink = self.running_sink(id).or_else(|| self.registry.get(id))?;
                let mut receiver = Receiver::of(sink.as_ref());
                if let Some((refused, why)) = &self.refused
                    && refused == id
                {
                    receiver.state = wire::state_name(SinkState::Error).to_string();
                    receiver.detail = why.clone();
                }
                Some(receiver)
            })
            .collect()
    }

    fn published_session(&self) -> Session {
        match &self.active_sink {
            Some(sink) => wire::session_of(
                sink.as_ref(),
                // Files decoded here are no capture.
                if self.media_session.is_some() {
                    ""
                } else {
                    self.cast_source.as_str()
                },
                self.measured
                    .flatten()
                    .map(|rtt| rtt.as_millis() as u64)
                    .unwrap_or(0),
            ),
            None => Session::idle(),
        }
    }

    pub(super) fn publish(&mut self) {
        let media_status = self.media_session.as_ref().map(|s| s.status());
        let media_volume = media_status
            .as_ref()
            .and_then(|status| status.playback.volume);
        let media_muted = media_status
            .as_ref()
            .and_then(|status| status.playback.muted);
        let media = media_status.map_or_else(Media::idle, published_media);
        let next = Snapshot {
            receivers: self.published_receivers(),
            session: self.published_session(),
            link_probe: match self.measured {
                None => wire::link_probe::PENDING,
                Some(None) => wire::link_probe::UNREACHABLE,
                Some(Some(_)) => wire::link_probe::AVAILABLE,
            }
            .into(),
            status: self.status.clone(),
            issues: self.issues.clone(),
            media,
            media_owner: self.media_owner.clone(),
            media_volume,
            media_muted,
            reading: self.reading,
            virtual_available: self.virtual_available,
            settings: self.settings.clone(),
            last_client_activity: self.last_client_activity,
            restart_requested: self.restart_requested,
        };
        // Only when something moved. This runs every poll tick, and
        // `send_replace` would wake every watcher on each tick, including the
        // task that decides the service has been idle long enough to leave.
        self.snapshots.send_if_modified(|current| {
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
    }
}

/// The file session as [`Media`] carries it over D-Bus.
fn published_media(status: MediaStatus) -> Media {
    Media {
        active: true,
        title: status.title,
        queue: status
            .queue
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        index: status.position as u32,
        total: status.total as u32,
        position_ms: (status.playback.seconds * 1000.0) as u64,
        duration_ms: status
            .playback
            .duration
            .map(|d| (d * 1000.0) as u64)
            .unwrap_or(0),
        paused: status.playback.paused,
        can_pause: status.playback.can_pause,
        can_seek: status.playback.can_seek,
        finished: status.finished,
        detail: status.error.unwrap_or_default(),
        control_detail: status.control_error.unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::watch;

    use crate::engine::tests::sink;

    #[test]
    fn file_refusal_shows_on_row() {
        let (tx, snapshots) = watch::channel(Snapshot::initial(Settings::default()));
        let mut engine = Engine::new(tx, Settings::default());
        engine.registry.insert("a".into(), sink("a"));
        engine.registry.insert("b".into(), sink("b"));
        engine.order = vec!["a".into(), "b".into()];
        let why = format!(
            "protocol: changed: {}",
            nd_chromecast::identity::IDENTITY_CHANGED
        );
        engine.refused = Some(("a".into(), why.clone()));
        engine.publish();
        let receivers = snapshots.borrow().receivers.clone();
        assert_eq!(
            (receivers[0].state.as_str(), receivers[0].detail.as_str()),
            ("error", why.as_str())
        );
        assert_eq!(
            receivers[1].state, "disconnected",
            "only the refused receiver"
        );
    }
}
