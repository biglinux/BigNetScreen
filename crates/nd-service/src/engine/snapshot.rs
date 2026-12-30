//! The published state: one value a client can draw from.

use nd_chromecast::media::{MediaSession, MediaStatus};
use nd_core::settings::Settings;
use nd_core::sink::SinkState;

use super::Engine;
use super::session::{MediaOwner, Running, Share};
use crate::wire::{self, Issue, Media, Receiver, Refusal, Session, Status, StatusKind};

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
    pub(crate) fn file_refusal(&self, target: &str, controlled: bool) -> Option<Refusal> {
        match self.receivers.iter().find(|receiver| receiver.id == target) {
            None => Some(Refusal::UnknownReceiver),
            Some(receiver) if !receiver.castable => Some(Refusal::NotCastable),
            Some(_) if !self.session.is_idle() || self.media.active => Some(Refusal::StreamRunning),
            Some(receiver) if controlled && !takes_player_controls(receiver) => {
                Some(Refusal::NoPlayerControls)
            }
            Some(_) => None,
        }
    }
}

fn takes_player_controls(receiver: &Receiver) -> bool {
    wire::kind_from_name(&receiver.kind).is_some_and(|kind| kind.takes_player_controls())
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
        let Some(running) = &self.running else {
            return Session::idle();
        };
        let Some(sink) = running.streaming() else {
            return Session::idle();
        };
        let source = match &running.share {
            Share::Screen { source, .. } => source.as_str(),
            // Files decoded here are no capture.
            Share::Files { .. } => "",
        };
        let round_trip = running.measured.flatten().unwrap_or_default();
        wire::session_of(sink.as_ref(), source, round_trip.as_millis() as u64)
    }

    pub(super) fn publish(&mut self) {
        let running = self.running.as_ref();
        let media_status = running.and_then(Running::files).map(MediaSession::status);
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
            link_probe: match running.and_then(|running| running.measured) {
                None => wire::link_probe::PENDING,
                Some(None) => wire::link_probe::UNREACHABLE,
                Some(Some(_)) => wire::link_probe::AVAILABLE,
            }
            .into(),
            status: self.status.clone(),
            issues: self.issues.clone(),
            media,
            media_owner: running.and_then(Running::owner).cloned(),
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
    use crate::engine::tests::{engine, sink};

    #[test]
    fn file_refusal_shows_on_row() {
        let mut engine = engine();
        engine.registry.insert("a".into(), sink("a"));
        engine.registry.insert("b".into(), sink("b"));
        engine.order = vec!["a".into(), "b".into()];
        let why = format!("protocol: changed: {}", Refusal::IdentityChanged.text());
        engine.refused = Some(("a".into(), why.clone()));
        engine.publish();
        let receivers = engine.snapshots.borrow().receivers.clone();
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
