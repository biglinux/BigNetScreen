//! One item on the Cast receiver: what its `MEDIA_STATUS` says of it, and the
//! requests that control it.

use serde_json::{Value, json};

use nd_core::Result;
use nd_core::media::{MediaCommand, PlaybackState, seek_target};

use super::Shared;
use crate::cast::{CastChannel, LaunchedApp, MediaEntry, NS_MEDIA};

/// The item the receiver is playing: where its commands go, and which status
/// entries are its own.
pub(super) struct PlayingItem<'a> {
    pub(super) channel: &'a CastChannel,
    pub(super) app: &'a LaunchedApp,
    pub(super) url: String,
    pub(super) session_id: i64,
    pub(super) photo: bool,
}

impl PlayingItem<'_> {
    /// This item's entry in a `MEDIA_STATUS`, never an earlier item's.
    pub(super) fn entry<'v>(&self, payload: &'v Value) -> Option<MediaEntry<'v>> {
        MediaEntry::of_session(payload, self.session_id, &self.url)
    }

    /// A media request for this item; `mediaSessionId` is filled in.
    pub(super) async fn request(&self, mut payload: Value) -> Result<Value> {
        payload["mediaSessionId"] = json!(self.session_id);
        self.channel
            .request(NS_MEDIA, &self.app.transport_id, payload)
            .await
    }

    /// Carries out a player command, publishing why when it cannot. The
    /// receiver's confirming status, when it gave one.
    pub(super) async fn control(&self, command: &MediaCommand, shared: &Shared) -> Option<Value> {
        if matches!(command, MediaCommand::Remove(_)) {
            return None;
        }
        let playback = shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .playback
            .clone();
        let Some(request) = control_request(command, self.session_id, &playback) else {
            shared.update(|status| {
                status.control_error =
                    Some("playback control is not available for this item".into())
            });
            return None;
        };
        let error = match self.request(request).await {
            Ok(reply) if self.entry(&reply).is_some() => {
                shared.update(|status| status.control_error = None);
                return Some(reply);
            }
            Ok(_) => "receiver rejected the playback control".to_string(),
            Err(err) => err.to_string(),
        };
        shared.update(|status| status.control_error = Some(error));
        None
    }
}

pub(super) fn update_playback(playback: &mut PlaybackState, entry: MediaEntry<'_>, photo: bool) {
    if let Some(seconds) = entry.current_time().filter(|v| v.is_finite() && *v >= 0.0) {
        playback.seconds = seconds;
    }
    if let Some(duration) = entry.duration().filter(|v| v.is_finite() && *v > 0.0) {
        playback.duration = Some(duration);
    }
    if let Some(state) = entry.player_state() {
        playback.paused = state == "PAUSED";
    }
    let volume = entry
        .volume_level()
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
        .or(playback.volume);
    let muted = entry.muted().or(playback.muted);
    let (takes_volume, takes_mute) = match entry.supported_commands() {
        Some(flags) => {
            playback.can_pause = !photo && flags & 1 != 0;
            playback.can_seek = !photo && flags & 2 != 0;
            (!photo && flags & 4 != 0, !photo && flags & 8 != 0)
        }
        None => (playback.volume.is_some(), playback.muted.is_some()),
    };
    playback.volume = volume.filter(|_| takes_volume);
    playback.muted = muted.filter(|_| takes_mute);
}

fn control_request(
    command: &MediaCommand,
    session_id: i64,
    state: &PlaybackState,
) -> Option<Value> {
    match command {
        MediaCommand::TogglePause if state.can_pause => Some(
            json!({"type": if state.paused {"PLAY"} else {"PAUSE"}, "mediaSessionId": session_id}),
        ),
        MediaCommand::SetPaused(paused) if state.can_pause => {
            Some(json!({"type": if *paused {"PAUSE"} else {"PLAY"}, "mediaSessionId": session_id}))
        }
        MediaCommand::SeekTo(seconds) if state.can_seek => {
            Some(json!({"type": "SEEK", "mediaSessionId": session_id,
            "currentTime": seek_target(0.0, *seconds, state.duration)?}))
        }
        MediaCommand::SetVolume(level)
            if state.volume.is_some() && level.is_finite() && (0.0..=1.0).contains(level) =>
        {
            Some(
                json!({"type": "SET_VOLUME", "mediaSessionId": session_id, "volume": {"level": level}}),
            )
        }
        MediaCommand::SetMute(muted) if state.muted.is_some() => Some(
            json!({"type": "SET_VOLUME", "mediaSessionId": session_id, "volume": {"muted": muted}}),
        ),
        MediaCommand::SeekRelative(offset) if state.can_seek => {
            Some(json!({"type": "SEEK", "mediaSessionId": session_id,
            "currentTime": seek_target(state.seconds, *offset, state.duration)?}))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(playback: &mut PlaybackState, entry: Value) {
        let payload = json!({"status": [entry]});
        update_playback(playback, MediaEntry::first(&payload).unwrap(), false);
    }

    #[test]
    fn receiver_updates_keep_duration() {
        let mut playback = PlaybackState::default();
        update(
            &mut playback,
            json!({"currentTime": 8.0, "media": {"duration": 50.0}, "playerState": "PLAYING", "supportedMediaCommands": 3}),
        );
        assert!(playback.can_seek && playback.can_pause);
        update(
            &mut playback,
            json!({"currentTime": 9.0, "playerState": "PAUSED"}),
        );
        assert_eq!(playback.duration, Some(50.0));
        assert!(playback.paused);
        let request = control_request(&MediaCommand::TogglePause, 7, &playback).unwrap();
        assert_eq!(request, json!({"type": "PLAY", "mediaSessionId": 7}));
        let request = control_request(&MediaCommand::SeekRelative(-10.0), 7, &playback).unwrap();
        assert_eq!(request["currentTime"], 0.0);
        assert!(
            request.get("resumeState").is_none(),
            "seeking preserves pause"
        );
        update(&mut playback, json!({"supportedMediaCommands": 0}));
        assert!(control_request(&MediaCommand::TogglePause, 7, &playback).is_none());
    }

    #[test]
    fn controls_target_owned_media_only() {
        let mut state = PlaybackState::default();
        update(
            &mut state,
            json!({"supportedMediaCommands": 15,
            "volume": {"level": 0.5, "muted": false}, "media": {"duration": 60.0}}),
        );
        for (command, expected) in [
            (
                MediaCommand::SetPaused(true),
                json!({"type":"PAUSE", "mediaSessionId":7}),
            ),
            (
                MediaCommand::SetPaused(false),
                json!({"type":"PLAY", "mediaSessionId":7}),
            ),
            (
                MediaCommand::SeekTo(90.0),
                json!({"type":"SEEK", "mediaSessionId":7, "currentTime":60.0}),
            ),
            (
                MediaCommand::SetVolume(0.37),
                json!({"type":"SET_VOLUME", "mediaSessionId":7, "volume":{"level":0.37}}),
            ),
            (
                MediaCommand::SetMute(true),
                json!({"type":"SET_VOLUME", "mediaSessionId":7, "volume":{"muted":true}}),
            ),
        ] {
            assert_eq!(control_request(&command, 7, &state), Some(expected));
        }
        for level in [f64::NAN, f64::INFINITY, -0.1, 1.01] {
            assert!(control_request(&MediaCommand::SetVolume(level), 7, &state).is_none());
        }
        update(&mut state, json!({"volume":{"level":0.83, "muted":true}}));
        assert_eq!(state.volume, Some(0.83));
        assert_eq!(state.muted, Some(true));
        update(&mut state, json!({"supportedMediaCommands":0}));
        assert!(control_request(&MediaCommand::SetVolume(0.5), 7, &state).is_none());
        assert!(control_request(&MediaCommand::SetMute(false), 7, &state).is_none());
    }
}
