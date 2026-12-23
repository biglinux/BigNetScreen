//! Commands for the Default Media Receiver: the live MPEG-TS stream of the
//! HTTP path ([`crate::session`]) and files from this computer
//! ([`crate::media`]).

use serde_json::{Value, json};

use nd_core::{NdError, Result};

use super::{CastChannel, LaunchedApp, NS_MEDIA};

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
        match response.get("type").and_then(Value::as_str) {
            Some("MEDIA_STATUS") => Ok(Some(response)),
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
        match response.get("type").and_then(Value::as_str) {
            Some("MEDIA_STATUS") => {}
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
        let session = loaded
            .pointer("/status/0/mediaSessionId")
            .and_then(Value::as_i64)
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
            let entry = crate::media::active_status(&response, session, url).ok_or_else(|| {
                NdError::Protocol("receiver did not confirm initial volume".into())
            })?;
            if entry.pointer("/volume/muted").and_then(Value::as_bool) != Some(start.muted)
                || !entry
                    .pointer("/volume/level")
                    .and_then(Value::as_f64)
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
            if crate::media::active_status(&response, session, url).is_none() {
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
        if response.get("type").and_then(Value::as_str) == Some("INVALID_PLAYER_STATE") {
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
}
