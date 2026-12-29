//! Commands for the Default Media Receiver, and what its `MEDIA_STATUS` says
//! of them: the live MPEG-TS stream of the HTTP path ([`crate::session`]) and
//! files from this computer ([`crate::media`]).

use serde_json::{Value, json};

use nd_core::{NdError, Result};

use super::{CastChannel, LaunchedApp, NS_MEDIA};

/// The receiver's report on its media sessions, sent on a change and in answer
/// to a command it applied.
const MEDIA_STATUS: &str = "MEDIA_STATUS";

/// The type of a message in the media namespace.
pub(crate) fn message_type(payload: &Value) -> Option<&str> {
    payload.get("type")?.as_str()
}

/// Whether `payload` is a `MEDIA_STATUS`. A media command was applied only when
/// one answers it: a refusal is a reply too.
pub(crate) fn is_media_status(payload: &Value) -> bool {
    message_type(payload) == Some(MEDIA_STATUS)
}

/// One entry of a `MEDIA_STATUS`: what the receiver says of one media session.
/// A field it left out, or sent as another type, reads as `None`.
#[derive(Clone, Copy)]
pub(crate) struct MediaEntry<'a>(&'a Value);

impl<'a> MediaEntry<'a> {
    pub(crate) fn all(payload: &'a Value) -> impl Iterator<Item = Self> {
        let entries = payload.get("status").and_then(Value::as_array);
        entries.into_iter().flatten().map(Self)
    }

    /// The first entry, whichever media session it is about.
    pub(crate) fn first(payload: &'a Value) -> Option<Self> {
        Self::all(payload).next()
    }

    /// The entry of media session `session_id`, unless it names another URL
    /// than `url`.
    pub(crate) fn of_session(payload: &'a Value, session_id: i64, url: &str) -> Option<Self> {
        if !is_media_status(payload) {
            return None;
        }
        Self::all(payload).find(|entry| {
            entry.session_id() == Some(session_id) && entry.content_id().is_none_or(|id| id == url)
        })
    }

    pub(crate) fn session_id(self) -> Option<i64> {
        self.0.get("mediaSessionId")?.as_i64()
    }

    /// Whether it says which media session it is about, readable or not.
    pub(crate) fn names_session(self) -> bool {
        self.0.get("mediaSessionId").is_some()
    }

    pub(crate) fn content_id(self) -> Option<&'a str> {
        self.0.pointer("/media/contentId")?.as_str()
    }

    pub(crate) fn player_state(self) -> Option<&'a str> {
        self.0.get("playerState")?.as_str()
    }

    /// Why the item ended. The receiver is `IDLE` without a reason before its
    /// first item, and may repeat the last reason while it plays the next.
    pub(crate) fn idle_reason(self) -> Option<&'a str> {
        if self.player_state() != Some("IDLE") {
            return None;
        }
        self.0.get("idleReason")?.as_str()
    }

    /// The position in seconds.
    pub(crate) fn current_time(self) -> Option<f64> {
        self.0.get("currentTime")?.as_f64()
    }

    /// In seconds.
    pub(crate) fn duration(self) -> Option<f64> {
        self.0.pointer("/media/duration")?.as_f64()
    }

    /// The bits of Cast's `supportedMediaCommands`.
    pub(crate) fn supported_commands(self) -> Option<u64> {
        self.0.get("supportedMediaCommands")?.as_u64()
    }

    pub(crate) fn volume_level(self) -> Option<f64> {
        self.0.pointer("/volume/level")?.as_f64()
    }

    pub(crate) fn muted(self) -> Option<bool> {
        self.0.pointer("/volume/muted")?.as_bool()
    }
}

impl CastChannel {
    /// Tells the receiver app to load a media URL (our HTTP stream). `None`
    /// when another sender's LOAD took its place.
    ///
    /// # Errors
    ///
    /// Those of [`CastChannel::request`], and [`NdError::Protocol`] when the
    /// receiver does not load the stream.
    pub async fn load_media(
        &self,
        app: &LaunchedApp,
        url: &str,
        content_type: &str,
    ) -> Result<Option<Value>> {
        let response = self
            .request(
                NS_MEDIA,
                &app.transport_id,
                json!({
                    "type": "LOAD",
                    "sessionId": app.session_id,
                    "autoplay": true,
                    "currentTime": 0,
                    "media": {
                        "contentId": url,
                        "contentType": content_type,
                        // Without this the receiver buffers the screen as if it
                        // were an on-demand video.
                        "streamType": "LIVE",
                    },
                }),
            )
            .await?;
        match message_type(&response) {
            Some(MEDIA_STATUS) => Ok(Some(response)),
            Some(LOAD_CANCELLED) => Ok(None),
            _ => Err(NdError::Protocol(
                "receiver did not acknowledge the live media LOAD".into(),
            )),
        }
    }

    /// Tells the receiver app to play a file from this computer.
    ///
    /// [`Self::load_media`] describes the live stream instead. Two
    /// differences decide whether the file plays properly:
    ///
    /// - `streamType: BUFFERED`. A file has a beginning and an end, so the
    ///   receiver may buffer ahead and offer a position bar. Declared `LIVE`,
    ///   as mirroring is, the receiver refuses to seek and shows no duration;
    /// - metadata. Without it the receiver shows a bare URL (the token and
    ///   an index). `metadataType` 0 is the
    ///   generic one, understood by every receiver.
    ///
    /// `subtitles` names the text track sent beside the file, shown at once:
    /// where the receiver fetches it and how it looks.
    ///
    /// `None` when another sender's LOAD took the place of this one.
    ///
    /// # Errors
    ///
    /// Those of [`CastChannel::request`], [`NdError::Unsupported`] when the
    /// receiver cannot play this item, and [`NdError::Protocol`] when it refuses
    /// the load or its start for another reason.
    pub async fn load_item(
        &self,
        app: &LaunchedApp,
        url: &str,
        file: &crate::media::MediaItem,
        sender_name: &str,
        start: Option<nd_core::media::PlaybackStart>,
        subtitles: Option<&TextTrack<'_>>,
    ) -> Result<Option<Value>> {
        let load = item_request(app, url, file, sender_name, start, subtitles);
        let response = self.request(NS_MEDIA, &app.transport_id, load).await?;

        // A refusal comes back as a message, not as a transport error: without
        // this check the queue would move on believing the item was playing.
        match message_type(&response) {
            Some(MEDIA_STATUS) => {}
            Some(LOAD_CANCELLED) => return Ok(None),
            Some("LOAD_FAILED") => {
                let reason = response
                    .get("detailedErrorCode")
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "no reason given".to_string());
                return Err(NdError::Unsupported(format!(
                    "the receiver could not play this file (error {reason})"
                )));
            }
            _ => {
                return Err(NdError::Protocol(
                    "receiver did not acknowledge the media LOAD".into(),
                ));
            }
        }
        match start {
            Some(start) => self.apply_start(app, url, file, &response, start).await,
            None => Ok(response),
        }
        .map(Some)
    }

    /// Applies the requested start to an item loaded paused: volume and mute
    /// before the first sound, then PLAY unless it starts paused. Each step
    /// must be confirmed by the receiver's status for this item.
    async fn apply_start(
        &self,
        app: &LaunchedApp,
        url: &str,
        file: &crate::media::MediaItem,
        loaded: &Value,
        start: nd_core::media::PlaybackStart,
    ) -> Result<Value> {
        let mut response = loaded.clone();
        let session = MediaEntry::first(loaded)
            .and_then(MediaEntry::session_id)
            .ok_or_else(|| NdError::Protocol("LOAD returned no media session".into()))?;
        if file.kind() != nd_core::media::MediaKind::Photo {
            response = self
                .start_step(
                    app,
                    json!({
                        "type": "SET_VOLUME", "mediaSessionId": session,
                        "volume": {"level": start.volume, "muted": start.muted},
                    }),
                )
                .await?;
            let entry = MediaEntry::of_session(&response, session, url).ok_or_else(|| {
                NdError::Protocol("receiver did not confirm initial volume".into())
            })?;
            if entry.muted() != Some(start.muted)
                || !entry
                    .volume_level()
                    .is_some_and(|level| (level - start.volume).abs() < 0.001)
            {
                return Err(NdError::Protocol(
                    "receiver did not apply initial volume and mute".into(),
                ));
            }
        }
        if !start.paused {
            response = self
                .start_step(app, json!({"type":"PLAY", "mediaSessionId": session}))
                .await?;
            if MediaEntry::of_session(&response, session, url).is_none() {
                return Err(NdError::Protocol(
                    "receiver did not acknowledge playback".into(),
                ));
            }
        }
        Ok(response)
    }

    /// One request of [`Self::apply_start`]. `INVALID_PLAYER_STATE` is the
    /// player's answer once it gave the item up, which it does after the LOAD
    /// it acknowledged.
    async fn start_step(&self, app: &LaunchedApp, request: Value) -> Result<Value> {
        let response = self.request(NS_MEDIA, &app.transport_id, request).await?;
        if message_type(&response) == Some("INVALID_PLAYER_STATE") {
            return Err(NdError::Unsupported(
                "the receiver loaded this file and could not start it".into(),
            ));
        }
        Ok(response)
    }
}

/// The LOAD of [`CastChannel::load_item`].
fn item_request(
    app: &LaunchedApp,
    url: &str,
    file: &crate::media::MediaItem,
    sender_name: &str,
    start: Option<nd_core::media::PlaybackStart>,
    subtitles: Option<&TextTrack<'_>>,
) -> Value {
    let mut load = json!({
        "type": "LOAD",
        "sessionId": app.session_id,
        "autoplay": start.is_none(),
        "currentTime": start.map(|s| s.seconds).unwrap_or(0.0),
        "media": {
            "contentId": url,
            "contentType": file.content_type(),
            "streamType": "BUFFERED",
            "metadata": {
                "metadataType": 0,
                "title": file.title(),
                "subtitle": sender_name,
            },
        },
    });
    if let Some(track) = subtitles {
        load["media"]["tracks"] = json!([{
            "trackId": SUBTITLE_TRACK_ID,
            "type": "TEXT",
            "subtype": "SUBTITLES",
            "trackContentId": track.url,
            "trackContentType": "text/vtt",
        }]);
        load["media"]["textTrackStyle"] = text_track_style(track.style);
        load["activeTrackIds"] = json!([SUBTITLE_TRACK_ID]);
    }
    load
}

/// The answer to a LOAD that a later one, from any sender, replaced before it
/// was done.
const LOAD_CANCELLED: &str = "LOAD_CANCELLED";

/// The id of the one text track an item is loaded with.
const SUBTITLE_TRACK_ID: u32 = 1;

/// A text track sent beside a file; see [`CastChannel::load_item`].
pub struct TextTrack<'a> {
    pub url: &'a str,
    pub style: &'a nd_core::subtitles::SubtitleStyle,
}

/// The player's subtitle style in Cast's `TextTrackStyle`. The receiver
/// takes no margin; a box is drawn as the text's background.
fn text_track_style(style: &nd_core::subtitles::SubtitleStyle) -> Value {
    use nd_core::subtitles::{Backdrop, NORMAL_SIZE};
    let (edge, edge_color, background) = match style.backdrop {
        Backdrop::Box => ("NONE", style.outline_color, style.shadow_color.css()),
        Backdrop::Outline if style.outline_size > 0.0 => {
            ("OUTLINE", style.outline_color, "#00000000".into())
        }
        Backdrop::Outline if style.shadow_offset > 0.0 => {
            ("DROP_SHADOW", style.shadow_color, "#00000000".into())
        }
        Backdrop::Outline => ("NONE", style.outline_color, "#00000000".into()),
    };
    let mut track_style = json!({
        "fontScale": f64::from(style.size) / f64::from(NORMAL_SIZE),
        "fontGenericFamily": "SANS_SERIF",
        "fontStyle": if style.bold { "BOLD" } else { "NORMAL" },
        "foregroundColor": style.color.css(),
        "edgeType": edge,
        "edgeColor": edge_color.css(),
        "backgroundColor": background,
        "windowType": "NONE",
    });
    if !style.font.is_empty() {
        track_style["fontFamily"] = json!(style.font);
    }
    track_style
}

#[cfg(test)]
mod tests {
    use super::*;
    use nd_core::subtitles::{Argb, Backdrop, SubtitleStyle};

    /// Oracle: Cast's `TextTrackStyle` (edge types, `#RRGGBBAA` colors).
    #[test]
    fn style_reaches_the_receiver() {
        let classic = text_track_style(&SubtitleStyle::default());
        assert_eq!(classic["edgeType"], "OUTLINE");
        assert_eq!(classic["edgeColor"], "#000000FF");
        assert_eq!(classic["foregroundColor"], "#FFFFFFFF");
        assert_eq!(classic["backgroundColor"], "#00000000");
        assert_eq!(classic["fontScale"], 1.0);
        assert!(classic.get("fontFamily").is_none());
        let boxed = text_track_style(&SubtitleStyle {
            backdrop: Backdrop::Box,
            shadow_color: Argb(0xC000_0000),
            size: 54,
            bold: true,
            font: "Cantarell".into(),
            ..SubtitleStyle::default()
        });
        assert_eq!(boxed["edgeType"], "NONE");
        assert_eq!(boxed["backgroundColor"], "#000000C0");
        assert_eq!(boxed["fontScale"], 1.5);
        assert_eq!(boxed["fontStyle"], "BOLD");
        assert_eq!(boxed["fontFamily"], "Cantarell");
        let shadow = text_track_style(&SubtitleStyle {
            outline_size: 0.0,
            shadow_offset: 2.0,
            ..SubtitleStyle::default()
        });
        assert_eq!(shadow["edgeType"], "DROP_SHADOW");
        assert_eq!(shadow["edgeColor"], "#00000080");
    }

    #[test]
    fn stale_status_keeps_current_item() {
        let status = json!({"type": "MEDIA_STATUS", "status": [{"mediaSessionId": 5, "media": {"contentId": "file-one"}, "playerState": "IDLE", "idleReason": "FINISHED"}]});
        assert!(MediaEntry::of_session(&status, 6, "file-two").is_none());
        assert!(MediaEntry::of_session(&status, 5, "file-two").is_none());
        assert!(MediaEntry::of_session(&status, 5, "file-one").is_some());
        assert!(MediaEntry::of_session(&json!({"type": "PING"}), 5, "file-one").is_none());
    }

    #[test]
    fn idle_ends_item_only_with_reason() {
        let ended = json!({"playerState": "IDLE", "idleReason": "FINISHED"});
        assert_eq!(MediaEntry(&ended).idle_reason(), Some("FINISHED"));
        // The receiver is IDLE when the app has just started.
        assert_eq!(
            MediaEntry(&json!({"playerState": "IDLE"})).idle_reason(),
            None
        );
        assert_eq!(MediaEntry(&Value::Null).idle_reason(), None);
        for state in ["PLAYING", "BUFFERING", "PAUSED"] {
            // A receiver may repeat the reason its last item ended.
            let playing = json!({"playerState": state, "idleReason": "FINISHED"});
            assert_eq!(MediaEntry(&playing).idle_reason(), None, "{state}");
        }
    }

    #[test]
    fn refused_rate_change_is_unapplied() {
        let refused = json!({"type": "INVALID_REQUEST", "reason": "INVALID_COMMAND"});
        assert!(!is_media_status(&refused));
        let applied = json!({"type": "MEDIA_STATUS", "status": [{"playbackRate": 1.2}]});
        assert!(is_media_status(&applied));
    }

    #[test]
    fn media_session_id_is_extracted() {
        let session_id = |payload| MediaEntry::first(payload).and_then(MediaEntry::session_id);
        let payload = json!({"status": [{"mediaSessionId": 7, "currentTime": 1.0}]});
        assert_eq!(session_id(&payload), Some(7));
        assert_eq!(session_id(&json!({"status": []})), None);
    }
}
