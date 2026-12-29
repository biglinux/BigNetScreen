//! The session, with nobody watching.
//!
//! Everything that outlives a window: the receivers discovery has found, the
//! running stream, the files being sent, and the preferences the next session
//! will obey. Closing the window stops drawing and nothing else.
//!
//! `discovery` finds receivers, `session` starts and reaps casts and file
//! sessions, `snapshot` builds what clients see; `crate::dbus` exports it.
//!
//! It runs as one task that owns its state outright. Callers send a
//! [`Command`]; the state is published as a [`Snapshot`] on a `watch` channel.
//! No locks are handed out: a client that could hold the state while it renders
//! could also hold it while a receiver disconnects.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use nd_capture::Requester;
use nd_chromecast::file_server::MediaFile;
use nd_chromecast::media::{MediaItem, MediaSession};
use nd_core::capture::SourceType;
use nd_core::media::MediaCommand;
use nd_core::provider::DiscoveryEvent;
use nd_core::settings::{self, Settings};
use nd_core::sink::{Sink, SinkState};

use crate::wire::{Issue, Refusal, Status, StatusKind, WITHOUT_SOUND};

mod discovery;
mod session;
mod snapshot;

pub use snapshot::{MediaOwner, Snapshot};

/// After this long with no receiver, the service stops saying "searching".
const EMPTY_HINT_AFTER: Duration = Duration::from_secs(12);
/// How long a search lasts with automatic discovery off. Long enough to
/// choose a receiver: the Wi-Fi Direct ones are forgotten soon after it.
const SEARCH_ONCE_FOR: Duration = Duration::from_secs(120);
/// The prefix of every failure to change the virtual sound card, so a later
/// settings change knows to try again.
const SOUND_CARD_FAILED: &str = "could not change the virtual sound card";
/// How often receiver state is re-read and republished.
const STATE_POLL: Duration = Duration::from_millis(400);
/// How long between measurements of the link.
///
/// Long enough to be unnoticeable to the receiver, short enough that the
/// reading reflects a Wi-Fi that has just got worse.
const LINK_PROBE_INTERVAL: Duration = Duration::from_secs(3);
/// How long the service, on its way out, waits for firewalld, which gives up
/// on its password dialog after 60 seconds.
const FIREWALL_WAIT: Duration = Duration::from_secs(65);

/// What a client asks the service to do.
#[derive(Debug)]
pub enum Command {
    Cast {
        id: String,
        source: SourceType,
        /// The connector of the screen to stream, when the compositor streams
        /// one directly and more than one is connected.
        screen: Option<String>,
        requester: Requester,
        /// Text for the page a web browser sees, already in the client's
        /// language. Empty leaves the source-language wording: see
        /// [`crate::web_page_text`].
        page_text: Vec<(String, String)>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Stop,
    Rescan,
    KeepAlive,
    /// A call starts reading the files it was given: the service stays until
    /// it ends. The answer changes at the next [`Self::Stop`], and goes with
    /// the files for them to be refused after one.
    StartReading(oneshot::Sender<watch::Receiver<()>>),
    EndReading,
    /// Exit once nothing is being shared, so the next call starts a process
    /// that loads runtimes installed since this one started.
    RestartWhenIdle,
    SetAutoDiscovery(bool, oneshot::Sender<Result<(), String>>),
    /// Re-reads the preferences file and applies what changed. Read here, in
    /// turn with the changes the engine itself saves to it.
    ReloadSettings(oneshot::Sender<Result<(), String>>),
    SendMedia {
        target: String,
        files: Vec<MediaFile>,
        stops: watch::Receiver<()>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ControlMedia(MediaCommand, oneshot::Sender<Result<(), String>>),
    StartPlayer {
        sender: String,
        target: String,
        files: Vec<MediaItem>,
        start: nd_core::media::PlaybackStart,
        /// None for addresses, which take no reading.
        stops: Option<watch::Receiver<()>>,
        reply: oneshot::Sender<Result<String, String>>,
    },
    ControlPlayer {
        sender: String,
        id: String,
        /// None stops only this player's media session.
        command: Option<MediaCommand>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    PlayerGone(String),
    /// End everything and let the task finish.
    Shutdown,
}

/// What the engine tells itself.
enum Event {
    Discovery(DiscoveryEvent, u64),
    SearchTimedOut(u64),
    SearchEnded(u64),
    VirtualSupported(bool),
    LinkMeasured(u64, Option<Duration>),
    CastFinished {
        id: String,
        error: Option<String>,
        ndi_runtime_unavailable: bool,
    },
}

/// A handle on the running engine.
#[derive(Clone)]
pub struct Handle {
    pub(crate) commands: mpsc::Sender<Command>,
    pub(crate) snapshots: watch::Receiver<Snapshot>,
}

impl Handle {
    pub fn snapshot(&self) -> watch::Ref<'_, Snapshot> {
        self.snapshots.borrow()
    }

    /// A receiver that fires whenever the snapshot changes.
    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.snapshots.clone()
    }

    /// # Errors
    ///
    /// The engine has stopped.
    pub async fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .send(command)
            .await
            .map_err(|_| "the session service is not running".to_string())
    }

    /// Sends the command `ask` makes around a reply channel and waits for the
    /// engine's answer.
    ///
    /// # Errors
    ///
    /// The engine has stopped.
    pub(crate) async fn ask<T>(
        &self,
        ask: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, String> {
        let (reply, answer) = oneshot::channel();
        self.send(ask(reply)).await?;
        answer
            .await
            .map_err(|_| "the session service stopped answering".to_string())
    }

    /// # Errors
    ///
    /// The reason the engine refused the session, or that it has stopped.
    pub async fn cast(
        &self,
        id: String,
        source: SourceType,
        screen: Option<String>,
        requester: Requester,
        page_text: Vec<(String, String)>,
    ) -> Result<(), String> {
        self.ask(|reply| Command::Cast {
            id,
            source,
            screen,
            requester,
            page_text,
            reply,
        })
        .await
        .flatten()
    }

    /// # Errors
    ///
    /// The reason the engine refused the files, or that it has stopped.
    pub(crate) async fn send_media(
        &self,
        target: String,
        files: Vec<MediaFile>,
        stops: watch::Receiver<()>,
    ) -> Result<(), String> {
        self.ask(|reply| Command::SendMedia {
            target,
            files,
            stops,
            reply,
        })
        .await
        .flatten()
    }
}

/// Starts the engine and returns a handle on it.
pub fn start() -> Handle {
    let (commands, command_rx) = mpsc::channel(32);
    let settings = settings::current();
    let (snapshots_tx, snapshots) = watch::channel(Snapshot::initial(settings.clone()));
    let handle = Handle {
        commands,
        snapshots,
    };
    tokio::spawn(Engine::new(snapshots_tx, settings).run(command_rx));
    handle
}

/// The preferences as the file holds them, which the window writes.
fn read_settings() -> Result<Settings, String> {
    settings::reload().map_err(|err| format!("{err}: {}", Refusal::SettingsUnreadable.text()))
}

/// Refuses files that were still being read when a Stop came.
fn still_wanted(stops: Option<&watch::Receiver<()>>) -> Result<(), String> {
    if stops.is_some_and(|stops| stops.has_changed().unwrap_or(true)) {
        return Err(Refusal::StoppedReading.into());
    }
    Ok(())
}

struct Engine {
    registry: HashMap<String, Arc<dyn Sink>>,
    order: Vec<String>,
    issues: Vec<Issue>,
    searching: bool,
    active_cast: Option<String>,
    active_sink: Option<Arc<dyn Sink>>,
    cast_cancel: Option<watch::Sender<bool>>,
    cast_source: SourceType,
    discovery: Option<futures::future::AbortHandle>,
    virtual_available: bool,
    generation: u64,
    settings: Settings,
    audio_pending: bool,
    last_client_activity: Option<tokio::time::Instant>,
    restart_requested: bool,
    media_session: Option<MediaSession>,
    media_owner: Option<MediaOwner>,
    /// The receiver files are being sent to.
    media_target: Option<Arc<dyn Sink>>,
    reading: u32,
    /// Told of each Stop a client asks for.
    stops: watch::Sender<()>,
    /// A receiver refused for proving another identity while files were sent
    /// to it, and why. Its row says so, like a refused screen does, until the
    /// next attempt to it: that is where the person can trust it again.
    refused: Option<(String, String)>,
    /// The last link measurement. The outer `None` means *not measured yet*,
    /// the inner one means *the receiver did not answer*.
    measured: Option<Option<Duration>>,
    probing: bool,
    operation_generation: u64,
    status: Status,
    events: mpsc::Sender<Event>,
    snapshots: watch::Sender<Snapshot>,
}

impl Engine {
    fn new(snapshots: watch::Sender<Snapshot>, settings: Settings) -> Self {
        // Placeholder: `run` replaces it with the live sender before anything
        // can emit. Kept non-optional so no call site has to unwrap it.
        let (events, _) = mpsc::channel(1);
        let audio_pending = settings.virtual_audio && settings.system_audio;
        Self {
            registry: HashMap::new(),
            order: Vec::new(),
            issues: Vec::new(),
            searching: settings.auto_discovery,
            active_cast: None,
            active_sink: None,
            cast_cancel: None,
            cast_source: SourceType::Monitor,
            discovery: None,
            virtual_available: false,
            generation: 0,
            media_session: None,
            media_target: None,
            reading: 0,
            stops: watch::Sender::new(()),
            refused: None,
            media_owner: None,
            measured: None,
            probing: false,
            operation_generation: 0,
            status: if settings.auto_discovery {
                Status::of(StatusKind::Searching)
            } else {
                Status::of(StatusKind::DiscoveryOff)
            },
            settings,
            audio_pending,
            last_client_activity: None,
            restart_requested: false,
            events,
            snapshots,
        }
    }

    async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        let (events, mut event_rx) = mpsc::channel(256);
        self.events = events;

        // Ports a crashed run left open in firewalld are closed before
        // anything else. Under Flatpak the system bus is out of reach anyway.
        if !nd_capture::is_sandboxed() {
            tokio::spawn(nd_net::firewall::release_stale());
        }
        self.probe_virtual_support();
        if self.settings.auto_discovery {
            self.start_discovery();
        }
        self.publish();

        let mut poll = tokio::time::interval(STATE_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(Command::Shutdown) | None => break,
                    // Every client that leaves the bus is reported.
                    Some(Command::PlayerGone(sender)) if !self.owns_player(&sender) => continue,
                    Some(command) => self.command(command).await,
                },
                Some(event) = event_rx.recv() => self.event(event),
                _ = poll.tick(), if self.active_cast.is_some() || self.media_session.is_some() || self.audio_pending => {
                    self.reap_finished_media();
                    self.measure_link();
                    // A session's progress raises no event of its own. Without
                    // this the status would only catch up when discovery
                    // chatters, and SSDP speaks only when something changed,
                    // so a DLNA session could read "connecting" for minutes.
                    self.refresh_status();
                }
            }
            if let Err(err) = self.reconcile_audio().await {
                self.status = Status::error(err);
            }
            self.publish();
        }
        // Refuse what arrives from here on, instead of leaving it unanswered
        // until the cleanup ends.
        commands.close();
        while commands.try_recv().is_ok() {}
        self.finish_shutdown(&mut event_rx).await;
        // The card goes with the service: left behind, a sink that discards
        // everything stays on the output list, and whoever picked it, or a
        // session manager that fell back to it, has a computer with no sound.
        // The next start puts it back (`reconcile_audio`, and every cast that
        // needs it), and the session manager remembers by name what was routed
        // to it, so the routing survives the gap.
        if let Err(err) = nd_core::virtual_sink::remove().await {
            tracing::warn!(%err, "could not remove the virtual sound card on the way out");
        }
        let firewall = nd_net::firewall::wait_until_idle();
        if tokio::time::timeout(FIREWALL_WAIT, firewall).await.is_err() {
            tracing::warn!("firewalld did not answer; its ports are left for the next start");
        }
    }

    async fn finish_shutdown(&mut self, events: &mut mpsc::Receiver<Event>) {
        self.stop_everything();
        self.abort_discovery();
        let mut poll = tokio::time::interval(STATE_POLL);
        let cleanup = async {
            while self.media_session.is_some() || self.active_cast.is_some() {
                tokio::select! {
                    Some(event) = events.recv() => self.event(event),
                    _ = poll.tick() => self.reap_finished_media(),
                }
                self.publish();
            }
        };
        // A Cast LAUNCH can take 45 seconds; allow it to finish so its app can
        // be explicitly stopped. Bound shutdown if a protocol never returns.
        if tokio::time::timeout(Duration::from_secs(60), cleanup)
            .await
            .is_err()
        {
            tracing::warn!("session cleanup did not finish before service shutdown");
        }
    }

    async fn command(&mut self, command: Command) {
        if !matches!(command, Command::PlayerGone(_)) {
            self.last_client_activity = Some(tokio::time::Instant::now());
        }
        match command {
            Command::Cast {
                id,
                source,
                screen,
                requester,
                page_text,
                reply,
            } => {
                let _ = reply.send(self.begin_cast(id, source, screen, requester, page_text));
            }
            Command::Stop => {
                self.stops.send_replace(());
                self.stop_everything();
            }
            Command::Rescan => self.rescan(),
            Command::RestartWhenIdle => self.restart_requested = true,
            Command::SetAutoDiscovery(on, reply) => {
                let _ = reply.send(self.set_auto_discovery(on).await);
            }
            Command::ReloadSettings(reply) => {
                let reloaded = match read_settings() {
                    Ok(new) => {
                        self.apply_settings(new).await;
                        Ok(())
                    }
                    Err(err) => Err(err),
                };
                let _ = reply.send(reloaded);
            }
            Command::SendMedia {
                target,
                files,
                stops,
                reply,
            } => {
                let files = files.into_iter().map(MediaItem::File).collect();
                let sent =
                    still_wanted(Some(&stops)).and_then(|()| self.send_media(target, files, None));
                let _ = reply.send(sent);
            }
            Command::ControlMedia(command, reply) => {
                let result = match &self.media_session {
                    Some(session) => session.command(command).map_err(|err| err.to_string()),
                    None => Err(Refusal::NothingPlaying.into()),
                };
                let _ = reply.send(result);
            }
            Command::StartPlayer {
                sender,
                target,
                files,
                start,
                stops,
                reply,
            } => {
                let started = still_wanted(stops.as_ref())
                    .and_then(|()| self.start_player(sender, target, files, start));
                let _ = reply.send(started);
            }
            Command::ControlPlayer {
                sender,
                id,
                command,
                reply,
            } => {
                let result = self.control_player(&sender, &id, command);
                let _ = reply.send(result);
            }
            Command::PlayerGone(sender) => {
                if self.owns_player(&sender) {
                    self.stop_everything();
                }
            }
            Command::StartReading(reply) => {
                self.reading += 1;
                let _ = reply.send(self.stops.subscribe());
            }
            Command::EndReading => self.reading -= 1,
            Command::KeepAlive | Command::Shutdown => {}
        }
    }

    /// The receiver `id` as the running session holds it, if it is in one.
    fn running_sink(&self, id: &str) -> Option<&Arc<dyn Sink>> {
        if self.active_cast.as_deref() == Some(id) {
            return self.active_sink.as_ref();
        }
        self.media_target
            .as_ref()
            .filter(|sink| sink.info().id == id)
    }

    fn owns_player(&self, sender: &str) -> bool {
        self.media_owner
            .as_ref()
            .is_some_and(|owner| owner.sender == sender)
    }

    async fn set_auto_discovery(&mut self, on: bool) -> Result<(), String> {
        // The whole file is written back: what the window or an editor saved
        // since this process read it must be in it.
        let new = Settings {
            auto_discovery: on,
            ..settings::refresh()
        };
        settings::set_in_memory(&new);
        // Before the rest is applied, which can wait seconds for the sound
        // server while the window saves something else.
        let persisted = tokio::task::spawn_blocking(|| settings::persist().map(drop))
            .await
            .map_err(|err| err.to_string())
            .and_then(|result| result.map_err(|err| err.to_string()));
        // Asked again, it still starts or ends a search.
        if self.settings.auto_discovery == on && self.settings.protocol == new.protocol {
            self.apply_discovery_preference();
        }
        self.apply_settings(new).await;
        persisted
    }

    /// Takes the preferences this process has just read or saved, acting at
    /// once on the ones that cannot wait for the next session. A sound card
    /// that fails shows in the status: files are sent without it, and a cast
    /// that needs it refuses.
    async fn apply_settings(&mut self, new: Settings) {
        let protocol_changed = new.protocol != self.settings.protocol;
        let discovery_changed = new.auto_discovery != self.settings.auto_discovery;
        let card_changed = (new.virtual_audio && new.system_audio)
            != (self.settings.virtual_audio && self.settings.system_audio);
        self.settings = new;
        self.audio_pending |= card_changed || self.sound_card_failed();
        // The receiver list a client is showing is the result of the old
        // protocol choice, so discovery restarts now.
        if discovery_changed || protocol_changed {
            self.apply_discovery_preference();
        }
        if let Err(err) = self.reconcile_audio().await {
            self.status = Status::error(err);
        }
    }

    fn sound_card_failed(&self) -> bool {
        self.status.is(StatusKind::Error) && self.status.detail.starts_with(SOUND_CARD_FAILED)
    }

    /// Starts files for an external player and makes `sender` their owner.
    /// The returned id is what [`Command::ControlPlayer`] must quote.
    fn start_player(
        &mut self,
        sender: String,
        target: String,
        files: Vec<MediaItem>,
        start: nd_core::media::PlaybackStart,
    ) -> Result<String, String> {
        let id = nd_core::secret::random_token().map_err(|err| err.to_string())?;
        self.send_media(target.clone(), files, Some(start))?;
        self.media_owner = Some(MediaOwner {
            id: id.clone(),
            sender,
            receiver: target,
        });
        Ok(id)
    }

    async fn reconcile_audio(&mut self) -> Result<(), String> {
        if !self.audio_pending || self.active_cast.is_some() || self.media_session.is_some() {
            return Ok(());
        }
        self.audio_pending = false;
        let result = if self.settings.virtual_audio && self.settings.system_audio {
            // One on its way out takes its card with it: asked again until then.
            let free = nd_core::virtual_sink::ensure_if_free().await;
            free.map(|free| self.audio_pending = !free)
        } else {
            nd_core::virtual_sink::remove().await
        };
        result.map_err(|err| format!("{SOUND_CARD_FAILED}: {err}"))?;
        if !self.audio_pending && self.sound_card_failed() {
            self.status = Status::of(StatusKind::Idle);
            self.refresh_status();
        }
        Ok(())
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Discovery(event, generation) => {
                if generation != self.generation {
                    return;
                }
                self.discovery_event(event);
            }
            Event::SearchTimedOut(generation) => {
                if generation == self.generation && self.registry.is_empty() {
                    self.searching = false;
                    self.refresh_status();
                }
            }
            Event::SearchEnded(generation) => {
                if generation == self.generation && !self.settings.auto_discovery {
                    self.abort_discovery();
                    self.refresh_status();
                }
            }
            Event::VirtualSupported(available) => {
                tracing::info!(available, "virtual monitor support");
                self.virtual_available = available;
            }
            Event::LinkMeasured(generation, round_trip) => {
                if generation != self.operation_generation {
                    // A newer session owns `probing` now; leave it alone.
                    return;
                }
                self.probing = false;
                // The session may have ended while the probe was in flight, and
                // a reading for a link that has gone is not published.
                if self.active_sink.is_some() {
                    self.measured = Some(round_trip);
                }
            }
            Event::CastFinished {
                id,
                error,
                ndi_runtime_unavailable,
            } => self.cast_finished(&id, error, ndi_runtime_unavailable),
        }
    }

    /// The only thing that clears a cast, so a client sees a session end only
    /// once the cast task has finished its teardown.
    fn cast_finished(&mut self, id: &str, error: Option<String>, ndi_runtime_unavailable: bool) {
        tracing::info!(%id, failed = error.is_some(), "the cast task returned");
        if self.active_cast.as_deref() != Some(id) {
            tracing::warn!(%id, active = ?self.active_cast, "for a session that is not the current one");
            return;
        }
        self.active_cast = None;
        self.active_sink = None;
        self.cast_cancel = None;
        self.measured = None;
        self.probing = false;
        match error {
            Some(err) => {
                tracing::warn!(%id, %err, "cast session ended with an error");
                self.status = Status::error(err);
            }
            None if ndi_runtime_unavailable => {
                self.status = Status::of(StatusKind::NdiRuntimeMissing);
            }
            None => {
                tracing::info!(%id, "cast session ended");
                self.status = Status::of(StatusKind::Idle);
                self.refresh_status();
            }
        }
    }

    fn refresh_status(&mut self) {
        if matches!(
            self.status.kind(),
            Some(StatusKind::Error | StatusKind::NdiRuntimeMissing | StatusKind::Stopping)
        ) {
            return;
        }
        // A running session outranks the receiver count: "3 receivers found"
        // while one of them is on the wall is true and useless.
        //
        // Which of the two it is comes from the sink, not from the mere
        // existence of one. Reporting "streaming" the moment a cast is
        // requested says the screen is on the wall before any receiver has
        // fetched a byte of it.
        if self
            .media_session
            .as_ref()
            .is_some_and(MediaSession::receiver_fetches)
        {
            self.status = Status::of(StatusKind::Sending);
            return;
        }
        if let Some(sink) = &self.active_sink {
            let kind = match sink.state() {
                SinkState::Streaming => StatusKind::Streaming,
                _ => StatusKind::Connecting,
            };
            self.status = Status::about(kind, sink.info().display_name);
            if kind == StatusKind::Streaming && sink.link().is_some_and(|link| link.without_sound) {
                self.status.detail = WITHOUT_SOUND.into();
            }
            return;
        }
        if self.media_session.is_some() {
            self.status = Status::of(StatusKind::Sending);
            return;
        }
        if !self.settings.auto_discovery
            && !self.searching
            && self.discovery.is_none()
            && self.registry.is_empty()
        {
            self.status = Status::of(StatusKind::DiscoveryOff);
            return;
        }
        let count = self.registry.len() as u32;
        self.status = match (count, self.searching) {
            (0, true) => Status::of(StatusKind::Searching),
            (0, false) => Status::of(StatusKind::Empty),
            (count, _) => Status::found(count),
        };
    }

    /// Ends whatever is running: the stream, the file sending, or both.
    fn stop_everything(&mut self) {
        if let Some(session) = &self.media_session {
            session.stop();
        }
        if let Some(cancel) = &self.cast_cancel {
            cancel.send_replace(true);
        }
        if self.active_sink.is_none() && self.media_session.is_none() {
            self.status = Status::of(StatusKind::Idle);
            self.refresh_status();
            return;
        }
        // Cancelling is enough. The cast task owns the orderly teardown (STOP
        // for the session, CLOSE for both virtual connections, then the
        // socket) and it reports back with `CastFinished`, which is
        // what clears the session here.
        //
        // Calling `stop_stream` here as well would race the task: whichever
        // closed the writer first could leave the other's STOP unsent, and a
        // receiver that never got a STOP keeps the session and refuses the
        // next connection.
        tracing::info!(id = ?self.active_cast, "stopping: cancelling the capture");
        self.status = Status::of(StatusKind::Stopping);
    }

    fn control_player(
        &mut self,
        sender: &str,
        id: &str,
        command: Option<MediaCommand>,
    ) -> Result<(), String> {
        if !self
            .media_owner
            .as_ref()
            .is_some_and(|owner| owner.sender == sender && owner.id == id)
        {
            return Err(Refusal::NotThePlayer.into());
        }
        let session = self.media_session.as_ref().ok_or(Refusal::NothingPlaying)?;
        match command {
            Some(command) => session.command(command).map_err(|err| err.to_string()),
            None => {
                self.stop_everything();
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests;
