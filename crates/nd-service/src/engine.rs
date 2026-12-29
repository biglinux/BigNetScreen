//! What goes on when no window is open: the receivers found, the running
//! stream, the files being sent and the preferences the next session obeys.
//!
//! - `discovery` finds receivers.
//! - `session` is the cast or the files being shared, from start to cleanup.
//! - `snapshot` builds what clients see, which [`crate::dbus`] exports.
//!
//! One task owns the state. Callers send it a [`Command`] and read a
//! [`Snapshot`] from a `watch` channel, so no client can hold a lock while a
//! receiver disconnects.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};

use nd_capture::Requester;
use nd_chromecast::file_server::MediaFile;
use nd_chromecast::media::MediaItem;
use nd_core::capture::SourceType;
use nd_core::media::MediaCommand;
use nd_core::provider::DiscoveryEvent;
use nd_core::settings::{self, Settings};
use nd_core::sink::Sink;

use crate::cast::Outcome;
use crate::wire::{Issue, Refusal, Status, StatusKind};

mod discovery;
mod session;
mod snapshot;

pub use session::MediaOwner;
use session::Running;
pub use snapshot::Snapshot;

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
/// How long between measurements of the link: a Wi-Fi that got worse shows, and
/// the receiver does not notice.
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
    /// Forgets the device remembered for this receiver, for the next one that
    /// answers to be remembered.
    ForgetIdentity(String, oneshot::Sender<Result<(), String>>),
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
    CastFinished(Outcome),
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
    let (events, event_rx) = mpsc::channel(256);
    tokio::spawn(Engine::new(snapshots_tx, settings, events).run(command_rx, event_rx));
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
    running: Option<Running>,
    /// How many sessions have started, which numbers each.
    sessions: u64,
    discovery: Option<futures::future::AbortHandle>,
    virtual_available: bool,
    generation: u64,
    settings: Settings,
    audio_pending: bool,
    last_client_activity: Option<tokio::time::Instant>,
    restart_requested: bool,
    reading: u32,
    /// Told of each Stop a client asks for.
    stops: watch::Sender<()>,
    /// A receiver refused for proving another identity while files were sent
    /// to it, and why. Its row says so, like a refused screen does, until the
    /// next attempt to it: that is where the person can trust it again.
    refused: Option<(String, String)>,
    status: Status,
    events: mpsc::Sender<Event>,
    snapshots: watch::Sender<Snapshot>,
}

impl Engine {
    fn new(
        snapshots: watch::Sender<Snapshot>,
        settings: Settings,
        events: mpsc::Sender<Event>,
    ) -> Self {
        let audio_pending = settings.virtual_audio && settings.system_audio;
        Self {
            registry: HashMap::new(),
            order: Vec::new(),
            issues: Vec::new(),
            searching: settings.auto_discovery,
            running: None,
            sessions: 0,
            discovery: None,
            virtual_available: false,
            generation: 0,
            reading: 0,
            stops: watch::Sender::new(()),
            refused: None,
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

    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Command>,
        mut events: mpsc::Receiver<Event>,
    ) {
        // Ports a crashed run left open in firewalld are closed before
        // anything else. Under Flatpak the system bus is out of reach anyway.
        if !nd_core::is_sandboxed() {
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
                Some(event) = events.recv() => self.event(event),
                _ = poll.tick(), if self.running.is_some() || self.audio_pending => {
                    self.reap_finished_media();
                    self.measure_link();
                    // A session's progress raises no event, and discovery can
                    // be silent for minutes.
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
        self.finish_shutdown(&mut events).await;
        // Left behind, the card discards the sound of whoever picked it as
        // output. The next start puts it back (`reconcile_audio`), and the
        // session manager restores by name what was routed to it.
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
            while self.running.is_some() {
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
            Command::ForgetIdentity(id, reply) => {
                let _ = reply.send(self.forget_identity(id).await);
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
                    still_wanted(Some(&stops)).and_then(|()| self.send_media(&target, files, None));
                let _ = reply.send(sent);
            }
            Command::ControlMedia(command, reply) => {
                let _ = reply.send(self.control_media(command));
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

    async fn reconcile_audio(&mut self) -> Result<(), String> {
        if !self.audio_pending || self.running.is_some() {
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
            Event::LinkMeasured(session, round_trip) => self.link_measured(session, round_trip),
            Event::CastFinished(outcome) => self.cast_finished(outcome),
        }
    }

    fn refresh_status(&mut self) {
        if matches!(
            self.status.kind(),
            Some(StatusKind::Error | StatusKind::NdiRuntimeMissing | StatusKind::Stopping)
        ) {
            return;
        }
        if let Some(running) = &self.running {
            self.status = running.status();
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
}

#[cfg(test)]
mod tests;
