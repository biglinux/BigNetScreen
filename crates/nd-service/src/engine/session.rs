//! Starting a cast or a file session, and clearing one that has finished.

use std::sync::Arc;

use tokio::sync::watch;

use nd_capture::Requester;
use nd_chromecast::media::{MediaItem, MediaSession};
use nd_core::capture::SourceType;
use nd_core::sink::{Sink, SinkKind};

use super::{Engine, Event, LINK_PROBE_INTERVAL, read_settings};
use crate::wire::{Status, StatusKind, refusal};

impl Engine {
    pub(super) fn begin_cast(
        &mut self,
        id: String,
        source: SourceType,
        screen: Option<String>,
        requester: Requester,
        page_text: Vec<(String, String)>,
    ) -> Result<(), String> {
        if self.active_cast.is_some() || self.media_session.is_some() {
            return Err(refusal::STREAM_RUNNING.into());
        }
        // From the file, every time. The engine's own copy is left for
        // `apply_settings`, which acts on what differs.
        let settings = read_settings()?;
        self.refused.take_if(|(refused, _)| *refused == id);
        self.media_owner = None;

        let sink = self.cast_target(&id, settings.display_name(), &page_text)?;
        let sink_info = sink.info();

        tracing::info!(
            name = %sink_info.display_name,
            ?source,
            ?screen,
            ?requester,
            "starting the stream"
        );
        self.status = Status::about(StatusKind::Connecting, sink_info.display_name);
        self.operation_generation += 1;
        self.probing = false;
        self.measured = None;
        self.cast_source = source;
        self.active_cast = Some(id.clone());
        self.active_sink = Some(sink.clone());
        let (cancel, cancelled) = watch::channel(false);
        self.cast_cancel = Some(cancel);

        let cast = tokio::spawn(crate::cast::run(
            sink,
            id.clone(),
            source,
            screen,
            requester,
            cancelled,
        ));
        self.report_when_finished(id, cast);
        Ok(())
    }

    /// What `id` names: this computer's own NDI source or web page, shown as
    /// `name`, or a receiver.
    fn cast_target(
        &self,
        id: &str,
        name: String,
        page_text: &[(String, String)],
    ) -> Result<Arc<dyn Sink>, String> {
        match id {
            nd_ndi::ID if !nd_ndi::available() => Err(refusal::NDI_UNAVAILABLE.into()),
            nd_ndi::ID => Ok(Arc::new(nd_ndi::NdiPublisher::new(name))),
            nd_webrtc::ID if !nd_webrtc::available() => Err(refusal::WEBRTC_UNAVAILABLE.into()),
            nd_webrtc::ID => Ok(Arc::new(nd_webrtc::WebRtcPublisher::new(
                name.clone(),
                nd_core::pipeline::GpuDriver::detect(),
                crate::web_page_text(name, page_text),
            ))),
            _ => self.castable_receiver(id),
        }
    }

    fn report_when_finished(
        &self,
        id: String,
        cast: tokio::task::JoinHandle<crate::cast::Outcome>,
    ) {
        let events = self.events.clone();
        tokio::spawn(async move {
            // Unreported, a panic would leave this cast running for good.
            let outcome = cast
                .await
                .unwrap_or_else(|err| crate::cast::Outcome::failed(err.to_string()));
            let _ = events
                .send(Event::CastFinished {
                    id,
                    error: outcome.error,
                    ndi_runtime_unavailable: outcome.ndi_runtime_unavailable,
                })
                .await;
        });
    }

    fn castable_receiver(&self, id: &str) -> Result<Arc<dyn Sink>, String> {
        let sink = self.registry.get(id).ok_or(refusal::UNKNOWN_RECEIVER)?;
        if !sink.info().kind.is_castable() {
            return Err(refusal::NOT_CASTABLE.into());
        }
        Ok(sink.clone())
    }

    /// Starts sending files to the receiver a client chose.
    ///
    /// The two protocols do genuinely different things here: a Chromecast is
    /// given a URL and plays the file itself, so this computer only serves
    /// bytes; a Miracast receiver is a screen and nothing else, so the file
    /// is decoded here and streamed as the picture.
    pub(super) fn send_media(
        &mut self,
        target: String,
        files: Vec<MediaItem>,
        start: Option<nd_core::media::PlaybackStart>,
    ) -> Result<(), String> {
        let sink = self.castable_receiver(&target)?;
        // Sending files and mirroring the screen are two things the receiver
        // cannot do at once.
        if self.active_cast.is_some() || self.media_session.is_some() {
            return Err(refusal::STREAM_RUNNING.into());
        }
        let sink_info = sink.info();
        if start.is_some() && !sink_info.kind.takes_player_controls() {
            return Err(refusal::NO_PLAYER_CONTROLS.into());
        }
        let settings = read_settings()?;
        self.refused.take_if(|(refused, _)| *refused == target);
        tracing::info!(name = %sink_info.display_name, count = files.len(), "sending files");
        self.media_owner = None;

        // A Chromecast fetches its own formats directly; anything else is
        // decoded here and streamed, the way DLNA always is.
        let fetchable = files.iter().all(|item| match item {
            MediaItem::File(file) => file.cast_fetches(),
            MediaItem::Url { .. } => true,
        });
        if sink_info.kind == SinkKind::Chromecast && fetchable {
            let endpoint = sink.control_endpoint().ok_or(refusal::UNKNOWN_RECEIVER)?;
            let session = MediaSession::start(
                endpoint,
                sink_info.id,
                files,
                settings.port,
                settings.display_name(),
                start,
            )
            .map_err(|err| err.to_string())?;
            self.sending(session, sink);
            return Ok(());
        }

        self.operation_generation += 1;
        self.probing = false;
        self.measured = None;
        // A DLNA television is asked first whether it plays the files itself.
        let session = match sink.upnp_renderer() {
            Some(renderer) => {
                MediaSession::start_upnp(sink.clone(), renderer, files, settings.port, start)
            }
            None => MediaSession::start_mirroring(sink.clone(), files, start),
        }
        .map_err(|err| err.to_string())?;
        self.active_cast = Some(target);
        self.active_sink = Some(sink.clone());
        self.sending(session, sink);
        Ok(())
    }

    fn sending(&mut self, session: MediaSession, target: Arc<dyn Sink>) {
        self.media_session = Some(session);
        self.media_target = Some(target);
        self.status = Status::of(StatusKind::Sending);
        self.refresh_status();
    }

    /// A finished queue clears itself: leaving "playing 3 of 3" published after
    /// the last file ended would be untrue within a second.
    pub(super) fn reap_finished_media(&mut self) {
        let Some(status) = self.media_session.as_ref().map(|s| s.status()) else {
            return;
        };
        if !status.finished {
            return;
        }
        self.media_session = None;
        self.media_owner = None;
        let target = self.media_target.take();
        self.active_cast = None;
        self.active_sink = None;
        self.cast_cancel = None;
        self.measured = None;
        self.probing = false;
        match status.error {
            Some(error) => {
                if nd_chromecast::identity::refused_for_identity(&error)
                    && let Some(target) = target
                {
                    self.refused = Some((target.info().id, error.clone()));
                }
                self.status = Status::error(error);
            }
            None => {
                self.status = Status::of(StatusKind::Idle);
                self.refresh_status();
            }
        }
    }

    /// Measures the link, at most one probe at a time.
    ///
    /// Only while something is streaming, and only when the protocol has said
    /// where the receiver is: a Miracast receiver is announced by MAC and has
    /// no address at all until the Wi-Fi Direct group exists.
    pub(super) fn measure_link(&mut self) {
        if self.probing {
            return;
        }
        let Some(endpoint) = self
            .active_sink
            .as_ref()
            .and_then(|sink| sink.link())
            .and_then(|link| link.endpoint)
        else {
            return;
        };
        self.probing = true;
        let generation = self.operation_generation;
        let events = self.events.clone();
        tokio::spawn(async move {
            // Spaced out rather than run on every poll: the poll keeps the list
            // fresh, and opening a connection to the receiver two and a half
            // times a second would be rude to its firmware.
            tokio::time::sleep(LINK_PROBE_INTERVAL).await;
            let _ = events
                .send(Event::LinkMeasured(
                    generation,
                    nd_net::probe::round_trip(endpoint).await,
                ))
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use nd_chromecast::file_server::MediaFile;
    use nd_core::media::MediaCommand;

    use crate::engine::MediaOwner;
    use crate::engine::tests::{engine, sink_of};
    use crate::wire::refusal;

    fn photo() -> MediaItem {
        MediaItem::File(MediaFile {
            path: "/nonexistent/photo.png".into(),
            kind: nd_core::media::MediaKind::Photo,
            content_type: "image/png",
            native: true,
            size: 0,
            tracks: nd_core::media::TrackChoice::default(),
            text_subtitle: false,
            remux: None,
        })
    }

    #[tokio::test]
    async fn requests_refused_by_receiver_and_session() {
        let file_refusal = |engine: &Engine, id: &str, controlled| {
            engine.snapshots.borrow().file_refusal(id, controlled)
        };
        let mut engine = engine();
        for (id, kind) in [
            ("tv", SinkKind::Chromecast),
            ("airplay", SinkKind::AirPlay),
            ("miracast", SinkKind::WfdP2p),
        ] {
            engine.registry.insert(id.into(), sink_of(id, kind));
            engine.order.push(id.into());
        }
        let cast = |engine: &mut Engine, id: &str| {
            let requester = Requester::Other;
            engine.begin_cast(id.into(), SourceType::Monitor, None, requester, Vec::new())
        };
        for (id, why) in [
            ("gone", refusal::UNKNOWN_RECEIVER),
            ("airplay", refusal::NOT_CASTABLE),
        ] {
            assert_eq!(cast(&mut engine, id), Err(why.into()));
            let files = engine.send_media(id.into(), vec![photo()], None);
            assert_eq!(files, Err(why.into()));
            engine.publish();
            assert_eq!(file_refusal(&engine, id, false), Some(why));
        }
        assert_eq!(file_refusal(&engine, "tv", true), None);
        assert_eq!(file_refusal(&engine, "miracast", false), None);
        assert_eq!(
            file_refusal(&engine, "miracast", true),
            Some(refusal::NO_PLAYER_CONTROLS)
        );
        let start = nd_core::media::PlaybackStart {
            seconds: 0.0,
            paused: false,
            volume: 1.0,
            muted: false,
            height: 0,
        };
        let player = engine.send_media("miracast".into(), vec![photo()], Some(start));
        assert_eq!(player, Err(refusal::NO_PLAYER_CONTROLS.into()));
        assert!(engine.active_cast.is_none() && engine.media_session.is_none());

        engine.active_cast = Some("tv".into());
        engine.active_sink = Some(sink_of("tv", SinkKind::Chromecast));
        engine.publish();
        let running = Err(refusal::STREAM_RUNNING.to_string());
        assert_eq!(cast(&mut engine, "tv"), running);
        assert_eq!(engine.send_media("tv".into(), vec![photo()], None), running);
        assert_eq!(
            file_refusal(&engine, "tv", false),
            Some(refusal::STREAM_RUNNING)
        );
    }

    #[tokio::test]
    async fn cancelled_playback_waits_for_cleanup() {
        let mut engine = engine();
        engine.media_session = Some(
            MediaSession::start(
                "127.0.0.1:9".parse().unwrap(),
                "test".into(),
                vec![photo()],
                0,
                "test".into(),
                None,
            )
            .unwrap(),
        );
        engine.media_owner = Some(MediaOwner {
            id: "current-session".into(),
            sender: ":1.10".into(),
            receiver: "test".into(),
        });
        for (sender, id) in [(":1.11", "current-session"), (":1.10", "previous-session")] {
            assert!(engine.control_player(sender, id, None).is_err());
            assert!(
                engine
                    .control_player(sender, id, Some(MediaCommand::SetPaused(true)))
                    .is_err()
            );
        }
        assert!(!engine.status.is(StatusKind::Stopping));
        engine
            .control_player(":1.10", "current-session", None)
            .unwrap();
        engine.refresh_status();
        assert!(engine.media_session.is_some());
        assert!(engine.status.is(StatusKind::Stopping));
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.media_session.is_some() {
                tokio::task::yield_now().await;
                engine.reap_finished_media();
            }
        })
        .await
        .expect("cancelled file session must finish cleanup");
        assert!(!engine.status.is(StatusKind::Stopping));
    }
}
