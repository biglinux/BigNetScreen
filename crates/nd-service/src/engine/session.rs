//! What is being shared, a screen or files, from the request until its cleanup
//! ends.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use nd_capture::Requester;
use nd_chromecast::media::{MediaItem, MediaSession};
use nd_core::capture::SourceType;
use nd_core::media::{MediaCommand, PlaybackStart};
use nd_core::sink::{Sink, SinkKind, SinkState};

use super::{Engine, Event, LINK_PROBE_INTERVAL, read_settings};
use crate::cast::Outcome;
use crate::wire::{Refusal, Status, StatusKind, WITHOUT_SOUND};

/// The D-Bus connection and session that may issue player controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaOwner {
    pub id: String,
    pub sender: String,
    pub receiver: String,
}

pub(super) enum Share {
    Screen {
        source: SourceType,
        cancel: watch::Sender<bool>,
    },
    Files {
        session: MediaSession,
        /// The player that started them, when one did.
        owner: Option<MediaOwner>,
    },
}

/// The session under way.
pub(super) struct Running {
    /// Its place among the sessions of this service.
    number: u64,
    pub(super) sink: Arc<dyn Sink>,
    pub(super) share: Share,
    /// The last link measurement. The outer `None` means *not measured yet*,
    /// the inner one means *the receiver did not answer*.
    pub(super) measured: Option<Option<Duration>>,
    probing: bool,
}

impl Running {
    pub(super) fn files(&self) -> Option<&MediaSession> {
        match &self.share {
            Share::Files { session, .. } => Some(session),
            Share::Screen { .. } => None,
        }
    }

    pub(super) fn owner(&self) -> Option<&MediaOwner> {
        match &self.share {
            Share::Files { owner, .. } => owner.as_ref(),
            Share::Screen { .. } => None,
        }
    }

    /// The sink that carries a stream of this computer; `None` while the
    /// receiver fetches the files itself.
    pub(super) fn streaming(&self) -> Option<&Arc<dyn Sink>> {
        let fetched = self.files().is_some_and(MediaSession::receiver_fetches);
        (!fetched).then_some(&self.sink)
    }

    /// Only the sink knows whether the receiver has started to show a stream.
    pub(super) fn status(&self) -> Status {
        let Some(sink) = self.streaming() else {
            return Status::of(StatusKind::Sending);
        };
        let kind = match sink.state() {
            SinkState::Streaming => StatusKind::Streaming,
            _ => StatusKind::Connecting,
        };
        let mut status = Status::about(kind, sink.info().display_name);
        if kind == StatusKind::Streaming && sink.link().is_some_and(|link| link.without_sound) {
            status.detail = WITHOUT_SOUND.into();
        }
        status
    }

    fn stop(&self) {
        match &self.share {
            Share::Screen { cancel, .. } => {
                cancel.send_replace(true);
            }
            Share::Files { session, .. } => session.stop(),
        }
    }
}

impl Engine {
    /// The receiver `id` as the running session holds it, if it is in one.
    pub(super) fn running_sink(&self, id: &str) -> Option<&Arc<dyn Sink>> {
        let sink = &self.running.as_ref()?.sink;
        (sink.info().id == id).then_some(sink)
    }

    pub(super) fn owns_player(&self, sender: &str) -> bool {
        self.running
            .as_ref()
            .and_then(Running::owner)
            .is_some_and(|owner| owner.sender == sender)
    }

    pub(super) fn begin_cast(
        &mut self,
        id: String,
        source: SourceType,
        screen: Option<String>,
        requester: Requester,
        page_text: Vec<(String, String)>,
    ) -> Result<(), String> {
        if self.running.is_some() {
            return Err(Refusal::StreamRunning.into());
        }
        // From the file, every time. The engine's own copy is left for
        // `apply_settings`, which acts on what differs.
        let settings = read_settings()?;
        self.refused.take_if(|(refused, _)| *refused == id);

        let sink = self.cast_target(&id, settings.display_name(), &page_text)?;
        tracing::info!(
            name = %sink.info().display_name,
            ?source,
            ?screen,
            ?requester,
            "starting the stream"
        );
        let (cancel, cancelled) = watch::channel(false);
        let cast = tokio::spawn(crate::cast::run(
            sink.clone(),
            source,
            screen,
            requester,
            cancelled,
        ));
        self.report_when_finished(cast);
        self.start_session(sink, Share::Screen { source, cancel });
        Ok(())
    }

    pub(super) fn start_session(&mut self, sink: Arc<dyn Sink>, share: Share) {
        self.sessions += 1;
        let running = self.running.insert(Running {
            number: self.sessions,
            sink,
            share,
            measured: None,
            probing: false,
        });
        self.status = running.status();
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
            nd_ndi::ID if !nd_ndi::available() => Err(Refusal::NdiUnavailable.into()),
            nd_ndi::ID => Ok(Arc::new(nd_ndi::NdiPublisher::new(name))),
            nd_webrtc::ID if !nd_webrtc::available() => Err(Refusal::WebRtcUnavailable.into()),
            nd_webrtc::ID => Ok(Arc::new(nd_webrtc::WebRtcPublisher::new(
                name.clone(),
                nd_core::pipeline::GpuDriver::detect(),
                crate::web_page_text(name, page_text),
            ))),
            _ => self.castable_receiver(id),
        }
    }

    fn report_when_finished(&self, cast: tokio::task::JoinHandle<Outcome>) {
        let events = self.events.clone();
        tokio::spawn(async move {
            // Unreported, a panic would leave this cast running for good.
            let outcome = cast
                .await
                .unwrap_or_else(|err| Outcome::failed(err.to_string()));
            let _ = events.send(Event::CastFinished(outcome)).await;
        });
    }

    /// The only thing that clears a cast, so a client sees a session end only
    /// once the cast task has finished its teardown.
    pub(super) fn cast_finished(&mut self, outcome: Outcome) {
        let name = self.running.take().map(|ran| ran.sink.info().display_name);
        match outcome.error {
            Some(err) => {
                tracing::warn!(name, %err, "cast session ended with an error");
                self.status = Status::error(err);
            }
            None if outcome.ndi_runtime_unavailable => {
                self.status = Status::of(StatusKind::NdiRuntimeMissing);
            }
            None => {
                tracing::info!(name, "cast session ended");
                self.status = Status::of(StatusKind::Idle);
                self.refresh_status();
            }
        }
    }

    fn castable_receiver(&self, id: &str) -> Result<Arc<dyn Sink>, String> {
        let sink = self.registry.get(id).ok_or(Refusal::UnknownReceiver)?;
        if !sink.info().kind.is_castable() {
            return Err(Refusal::NotCastable.into());
        }
        Ok(sink.clone())
    }

    /// Starts sending files to the receiver a client chose. A Chromecast or a
    /// DLNA television plays them from a URL served here; a Miracast receiver
    /// only shows a picture, so they are decoded here and streamed.
    pub(super) fn send_media(
        &mut self,
        target: &str,
        files: Vec<MediaItem>,
        player: Option<(MediaOwner, PlaybackStart)>,
    ) -> Result<(), String> {
        let sink = self.castable_receiver(target)?;
        // Sending files and mirroring the screen are two things the receiver
        // cannot do at once.
        if self.running.is_some() {
            return Err(Refusal::StreamRunning.into());
        }
        let sink_info = sink.info();
        if player.is_some() && !sink_info.kind.takes_player_controls() {
            return Err(Refusal::NoPlayerControls.into());
        }
        let settings = read_settings()?;
        self.refused.take_if(|(refused, _)| *refused == target);
        tracing::info!(name = %sink_info.display_name, count = files.len(), "sending files");

        let (owner, start) = player.unzip();
        // A Chromecast fetches its own formats directly; anything else is
        // decoded here and streamed, the way DLNA always is.
        let fetchable = files.iter().all(|item| match item {
            MediaItem::File(file) => file.cast_fetches(),
            MediaItem::Url { .. } => true,
        });
        let session = if sink_info.kind == SinkKind::Chromecast && fetchable {
            let endpoint = sink.control_endpoint().ok_or(Refusal::UnknownReceiver)?;
            let name = settings.display_name();
            MediaSession::start(endpoint, sink_info.id, files, settings.port, name, start)
        } else if let Some(renderer) = sink.upnp_renderer() {
            // Asked first whether it plays the files itself.
            MediaSession::start_upnp(sink.clone(), renderer, files, settings.port, start)
        } else {
            MediaSession::start_mirroring(sink.clone(), files, start)
        }
        .map_err(|err| err.to_string())?;
        self.start_session(sink, Share::Files { session, owner });
        Ok(())
    }

    /// Starts files for an external player and makes `sender` their owner.
    /// The returned id is what [`super::Command::ControlPlayer`] must quote.
    pub(super) fn start_player(
        &mut self,
        sender: String,
        target: String,
        files: Vec<MediaItem>,
        start: PlaybackStart,
    ) -> Result<String, String> {
        let id = nd_core::secret::random_token().map_err(|err| err.to_string())?;
        let owner = MediaOwner {
            id: id.clone(),
            sender,
            receiver: target.clone(),
        };
        self.send_media(&target, files, Some((owner, start)))?;
        Ok(id)
    }

    pub(super) fn control_media(&self, command: MediaCommand) -> Result<(), String> {
        self.running
            .as_ref()
            .and_then(Running::files)
            .ok_or(Refusal::NothingPlaying)?
            .command(command)
            .map_err(|err| err.to_string())
    }

    /// `None` for `command` stops the session.
    pub(super) fn control_player(
        &mut self,
        sender: &str,
        id: &str,
        command: Option<MediaCommand>,
    ) -> Result<(), String> {
        let owner = self.running.as_ref().and_then(Running::owner);
        if !owner.is_some_and(|owner| owner.sender == sender && owner.id == id) {
            return Err(Refusal::NotThePlayer.into());
        }
        match command {
            Some(command) => self.control_media(command),
            None => {
                self.stop_everything();
                Ok(())
            }
        }
    }

    /// Ends whatever is running. The session stays until its cleanup ends:
    /// before that, the receiver has not had its STOP and refuses the next one.
    pub(super) fn stop_everything(&mut self) {
        let Some(running) = &self.running else {
            self.status = Status::of(StatusKind::Idle);
            self.refresh_status();
            return;
        };
        tracing::info!(name = %running.sink.info().display_name, "stopping the session");
        running.stop();
        self.status = Status::of(StatusKind::Stopping);
    }

    /// A finished queue clears itself: leaving "playing 3 of 3" published after
    /// the last file ended would be untrue within a second.
    pub(super) fn reap_finished_media(&mut self) {
        let Some(running) = self
            .running
            .take_if(|running| running.files().is_some_and(MediaSession::is_finished))
        else {
            return;
        };
        match running.files().and_then(|session| session.status().error) {
            Some(error) => {
                if Refusal::of(&error) == Some(Refusal::IdentityChanged) {
                    self.refused = Some((running.sink.info().id, error.clone()));
                }
                self.status = Status::error(error);
            }
            None => {
                self.status = Status::of(StatusKind::Idle);
                self.refresh_status();
            }
        }
    }

    /// Measures the link, at most one probe at a time, while something is
    /// streaming. A Miracast receiver has no address until its Wi-Fi Direct
    /// group forms.
    pub(super) fn measure_link(&mut self) {
        let Some(running) = self.running.as_mut().filter(|running| !running.probing) else {
            return;
        };
        let link = running.streaming().and_then(|sink| sink.link());
        let Some(endpoint) = link.and_then(|link| link.endpoint) else {
            return;
        };
        running.probing = true;
        let number = running.number;
        let events = self.events.clone();
        tokio::spawn(async move {
            // Spaced out: each measurement opens a connection to the receiver.
            tokio::time::sleep(LINK_PROBE_INTERVAL).await;
            let round_trip = nd_net::probe::round_trip(endpoint).await;
            let _ = events.send(Event::LinkMeasured(number, round_trip)).await;
        });
    }

    /// Takes the measurement of session `number`, unless that one has ended.
    pub(super) fn link_measured(&mut self, number: u64, round_trip: Option<Duration>) {
        if let Some(running) = &mut self.running
            && running.number == number
        {
            running.probing = false;
            running.measured = Some(round_trip);
        }
    }

    /// Forgets the device remembered for `id`, and what its refusal left to
    /// read.
    pub(super) async fn forget_identity(&mut self, id: String) -> Result<(), String> {
        let receiver = id.clone();
        tokio::task::spawn_blocking(move || nd_chromecast::identity::forget(&receiver))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
        self.refused.take_if(|(refused, _)| *refused == id);
        // Discovery may have replaced the sink the session still holds.
        for sink in self
            .running_sink(&id)
            .into_iter()
            .chain(self.registry.get(&id))
        {
            sink.clear_error();
        }
        if self.status.is(StatusKind::Error)
            && Refusal::of(&self.status.detail) == Some(Refusal::IdentityChanged)
        {
            self.status = Status::of(StatusKind::Idle);
            self.refresh_status();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::engine::tests::{
        casting, engine, photo, sending, sink, sink_of, start, streaming_sink,
    };

    #[tokio::test]
    async fn requests_refused_by_receiver_and_session() {
        let file_refusal = |engine: &Engine, id: &str, controlled| {
            engine.snapshots.borrow().file_refusal(id, controlled)
        };
        nd_core::test_support::use_plain_settings();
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
            ("gone", Refusal::UnknownReceiver),
            ("airplay", Refusal::NotCastable),
        ] {
            assert_eq!(cast(&mut engine, id), Err(why.into()));
            let files = engine.send_media(id, vec![photo()], None);
            assert_eq!(files, Err(why.into()));
            engine.publish();
            assert_eq!(file_refusal(&engine, id, false), Some(why));
        }
        assert_eq!(file_refusal(&engine, "tv", true), None);
        assert_eq!(file_refusal(&engine, "miracast", false), None);
        assert_eq!(
            file_refusal(&engine, "miracast", true),
            Some(Refusal::NoPlayerControls)
        );
        let owner = MediaOwner {
            id: "session".into(),
            sender: ":1.10".into(),
            receiver: "miracast".into(),
        };
        let player = engine.send_media("miracast", vec![photo()], Some((owner, start())));
        assert_eq!(player, Err(Refusal::NoPlayerControls.into()));
        assert!(engine.running.is_none());

        casting(&mut engine, sink_of("tv", SinkKind::Chromecast));
        engine.publish();
        let running = Err(Refusal::StreamRunning.into());
        assert_eq!(cast(&mut engine, "tv"), running);
        assert_eq!(engine.send_media("tv", vec![photo()], None), running);
        assert_eq!(
            file_refusal(&engine, "tv", false),
            Some(Refusal::StreamRunning)
        );
    }

    #[tokio::test]
    async fn cancelled_playback_waits_for_cleanup() {
        let mut engine = engine();
        let owner = MediaOwner {
            id: "current-session".into(),
            sender: ":1.10".into(),
            receiver: "test".into(),
        };
        sending(&mut engine, sink("test"), Some(owner));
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
        assert!(engine.running.is_some());
        assert!(engine.status.is(StatusKind::Stopping));
        tokio::time::timeout(Duration::from_secs(2), async {
            while engine.running.is_some() {
                tokio::task::yield_now().await;
                engine.reap_finished_media();
            }
        })
        .await
        .expect("cancelled file session must finish cleanup");
        assert!(!engine.status.is(StatusKind::Stopping));
    }

    #[test]
    fn an_older_session_measures_nothing() {
        let mut engine = engine();
        casting(&mut engine, streaming_sink("a"));
        engine.running.as_mut().unwrap().probing = true;
        let probe = |engine: &Engine| {
            let running = engine.running.as_ref().unwrap();
            (running.probing, running.measured)
        };
        engine.event(Event::LinkMeasured(engine.sessions - 1, None));
        assert_eq!(probe(&engine), (true, None));
        engine.event(Event::LinkMeasured(engine.sessions, None));
        assert_eq!(probe(&engine), (false, Some(None)));
    }

    #[tokio::test]
    async fn fetched_files_are_no_stream() {
        let mut engine = engine();
        sending(&mut engine, sink("tv"), None);
        engine.publish();
        let published = engine.snapshots.borrow();
        assert!(published.session.is_idle() && published.media.active);
        assert!(published.status.is(StatusKind::Sending));
    }
}
