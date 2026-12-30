//! The service's D-Bus interface, and the proxy its clients use.
//!
//! Any language on the desktop can call it without a library of ours, and the
//! bus starts the service when a call arrives. `docs/dbus-api.md` documents the
//! interface for those clients.
//!
//! Preferences stay in the file [`nd_core::settings`] owns: a client writes it
//! and calls [`ServiceProxy::reload_settings`].

use std::collections::HashMap;

use futures::StreamExt;

use nd_capture::Requester;
use nd_chromecast::media::MediaItem;
use nd_core::media::PlaybackStart;

use crate::engine::{self, Command};
use crate::wire::{Issue, Media, PlayerSession, Receiver, Refusal, Session, Status};
use crate::{BUS_NAME, OBJECT_PATH};

mod arguments;

use arguments::{
    check_screen_request, inspect_media, media_command, playback_start, take_tracks, track_choice,
};

/// The interface name. The trailing `1` is the version, as D-Bus convention
/// has it: a second incompatible shape becomes `…BigNetScreen2` and both can
/// be served at once while clients catch up.
pub const INTERFACE: &str = "br.com.biglinux.BigNetScreen1";

/// Why a call failed: a [`Refusal`] under its own error name, anything else
/// under a standard one.
#[derive(Debug)]
enum CallError {
    Refused(Refusal, String),
    Bus(zbus::fdo::Error),
}

impl CallError {
    /// The engine's `reason`, which may end with a refusal.
    fn from_engine(reason: String) -> Self {
        match Refusal::of(&reason) {
            Some(refusal) => Self::Refused(refusal, reason),
            None => Self::Bus(zbus::fdo::Error::Failed(reason)),
        }
    }
}

impl From<Refusal> for CallError {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal, refusal.into())
    }
}

impl From<zbus::fdo::Error> for CallError {
    fn from(error: zbus::fdo::Error) -> Self {
        Self::Bus(error)
    }
}

impl From<zbus::Error> for CallError {
    fn from(error: zbus::Error) -> Self {
        Self::Bus(error.into())
    }
}

impl zbus::DBusError for CallError {
    fn create_reply(&self, call: &zbus::message::Header<'_>) -> zbus::Result<zbus::Message> {
        match self {
            Self::Refused(_, reason) => zbus::Message::error(call, self.name()).build(reason),
            Self::Bus(error) => error.create_reply(call),
        }
    }

    fn name(&self) -> zbus::names::ErrorName<'_> {
        match self {
            Self::Refused(refusal, _) => {
                zbus::names::ErrorName::from_static_str_unchecked(refusal.error_name())
            }
            Self::Bus(error) => error.name(),
        }
    }

    fn description(&self) -> Option<&str> {
        match self {
            Self::Refused(_, reason) => Some(reason),
            Self::Bus(error) => error.description(),
        }
    }
}

struct Service {
    engine: engine::Handle,
}

impl Service {
    /// Runs `send`, which reads files and hands them to the engine, with the
    /// service kept from leaving and a Stop meanwhile obeyed. A receiver that
    /// cannot take files is refused before the reading, which can take long.
    async fn with_files<T>(
        &self,
        target: &str,
        controlled: bool,
        send: impl AsyncFnOnce(tokio::sync::watch::Receiver<()>) -> Result<T, CallError>,
    ) -> Result<T, CallError> {
        let mut stops = self
            .engine
            .ask(Command::StartReading)
            .await
            .map_err(CallError::from_engine)?;
        let unstopped = stops.clone();
        let refusal = self.engine.snapshot().file_refusal(target, controlled);
        let sent = match refusal {
            Some(refusal) => Err(refusal.into()),
            None => tokio::select! {
                biased;
                Ok(()) = stops.changed() => Err(Refusal::StoppedReading.into()),
                sent = send(unstopped) => sent,
            },
        };
        self.engine
            .send(Command::EndReading)
            .await
            .map_err(CallError::from_engine)?;
        sent
    }

    async fn start_items(
        &self,
        target: &str,
        files: Vec<MediaItem>,
        start: PlaybackStart,
        stops: Option<tokio::sync::watch::Receiver<()>>,
        header: zbus::message::Header<'_>,
        connection: &zbus::Connection,
    ) -> Result<String, CallError> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::AccessDenied("missing sender".into()))?
            .to_string();
        let id = self
            .engine
            .ask(|reply| Command::StartPlayer {
                sender: sender.clone(),
                target: target.into(),
                files,
                start,
                stops,
                reply,
            })
            .await
            .flatten()
            .map_err(CallError::from_engine)?;
        // The caller may disappear during file inspection, before the engine
        // records ownership. Close that gap after the start acknowledgement.
        let bus = zbus::fdo::DBusProxy::new(connection).await?;
        let name = sender
            .as_str()
            .try_into()
            .map_err(|err: zbus::Error| zbus::fdo::Error::Failed(err.to_string()))?;
        if !bus.name_has_owner(name).await? {
            self.engine
                .send(Command::PlayerGone(sender))
                .await
                .map_err(CallError::from_engine)?;
            return Err(CallError::from_engine(
                "player disconnected while starting".into(),
            ));
        }
        Ok(id)
    }
}

#[zbus::interface(name = "br.com.biglinux.BigNetScreen1")]
impl Service {
    /// Keeps discovery available while an interactive client is open.
    async fn keep_alive(&self) -> Result<(), CallError> {
        self.engine
            .send(Command::KeepAlive)
            .await
            .map_err(CallError::from_engine)
    }

    /// Exits as soon as nothing is being shared, so the next call activates a
    /// process that can load a runtime installed meanwhile (NDI). A service
    /// started by hand in the foreground ignores this.
    async fn restart_when_idle(&self) -> Result<(), CallError> {
        self.engine
            .send(Command::RestartWhenIdle)
            .await
            .map_err(CallError::from_engine)
    }

    /// Starts sharing `source` to a receiver: `monitor`, `window`, `virtual`,
    /// or `monitor:DP-1` for one of [`Self::screens`], which only the window
    /// may name; other callers go through the desktop portal, which asks the
    /// person every time. `page_text` is for the page of a web share and may be
    /// empty; see [`crate::web_page_text`].
    async fn cast(
        &self,
        id: &str,
        source: &str,
        page_text: Vec<(String, String)>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), CallError> {
        let (source, screen) = crate::wire::source_from_arg(source)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown source `{source}`")))?;
        let requester = crate::caller::requester(&header, connection).await;
        check_screen_request(requester, screen.as_deref())?;
        self.engine
            .cast(id.to_string(), source, screen, requester, page_text)
            .await
            .map_err(CallError::from_engine)
    }

    /// The screens a `monitor` cast can name, as (connector, description).
    ///
    /// Empty where the compositor does not stream screens directly: there
    /// the portal asks the person which one.
    async fn screens(&self) -> Vec<(String, String)> {
        nd_capture::screens()
            .await
            .into_iter()
            .map(|screen| (screen.name, screen.description))
            .collect()
    }

    /// Ends whatever is running: the stream, the file sending, or both.
    async fn stop(&self) -> Result<(), CallError> {
        self.engine
            .send(Command::Stop)
            .await
            .map_err(CallError::from_engine)
    }

    async fn rescan(&self) -> Result<(), CallError> {
        self.engine
            .send(Command::Rescan)
            .await
            .map_err(CallError::from_engine)
    }

    async fn set_auto_discovery(&self, on: bool) -> Result<(), CallError> {
        self.engine
            .ask(|reply| Command::SetAutoDiscovery(on, reply))
            .await
            .flatten()
            .map_err(CallError::from_engine)
    }

    /// Forgets the device remembered for a Chromecast that was refused for
    /// proving another identity. The next one that answers is trusted, so only
    /// the window, which asks the person, may call this.
    async fn forget_identity(
        &self,
        id: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<(), CallError> {
        if crate::caller::requester(&header, connection).await != Requester::Window {
            let why = "only the BigNetScreen window forgets an identity";
            return Err(zbus::fdo::Error::AccessDenied(why.into()).into());
        }
        self.engine
            .ask(|reply| Command::ForgetIdentity(id, reply))
            .await
            .flatten()
            .map_err(CallError::from_engine)
    }

    /// Re-reads the preferences file and applies what changed.
    async fn reload_settings(&self) -> Result<(), CallError> {
        self.engine
            .ask(Command::ReloadSettings)
            .await
            .flatten()
            .map_err(CallError::from_engine)
    }

    /// Sends files to a receiver. Paths are read here, so a caller does not
    /// have to know which of them this receiver can play.
    async fn send_media(&self, target: &str, paths: Vec<String>) -> Result<(), CallError> {
        self.with_files(target, false, async |stops| {
            let files = inspect_media(paths).await?;
            self.engine
                .send_media(target.to_string(), files, stops)
                .await
                .map_err(CallError::from_engine)
        })
        .await
    }

    /// `play`, `pause`, `toggle-pause`, `next`, `mute`, `unmute`, `seek` (with
    /// `argument` in seconds, signed), `seek-to` (seconds from the start),
    /// `volume` (0 to 1) or `remove` (with `path`).
    async fn control_media(
        &self,
        command: &str,
        argument: f64,
        path: &str,
    ) -> Result<(), CallError> {
        let command = media_command(command, argument, path)?;
        self.engine
            .ask(|reply| Command::ControlMedia(command, reply))
            .await
            .flatten()
            .map_err(CallError::from_engine)
    }

    /// Starts only while idle and returns a session id unique across restarts,
    /// sending each file's first audio track and no subtitle.
    async fn start_player(
        &self,
        target: &str,
        paths: Vec<String>,
        start: (f64, bool, f64, bool, u32),
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, CallError> {
        self.start_player_with_tracks(
            target,
            paths,
            start,
            (0, -1, String::new()),
            HashMap::new(),
            header,
            connection,
        )
        .await
    }

    /// [`Self::start_player`] with the tracks of the first file, the one the
    /// player shows (see [`track_choice`]), and how the player draws
    /// subtitles (see [`arguments::subtitle_style`]).
    #[expect(
        clippy::too_many_arguments,
        reason = "zbus injects the header and connection after the D-Bus arguments"
    )]
    async fn start_player_with_tracks(
        &self,
        target: &str,
        paths: Vec<String>,
        start: (f64, bool, f64, bool, u32),
        tracks: (i32, i32, String),
        subtitle_style: HashMap<String, zbus::OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, CallError> {
        let start = playback_start(start)?;
        let subtitle_style = arguments::subtitle_style(&subtitle_style)?;
        self.with_files(target, true, async |stops| {
            let tracks = track_choice(tracks, subtitle_style).await?;
            let mut files = inspect_media(paths).await?;
            if let Some(first) = files.first_mut() {
                take_tracks(first, tracks).await?;
            }
            let files = files.into_iter().map(MediaItem::File).collect();
            self.start_items(target, files, start, Some(stops), header, connection)
                .await
        })
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "zbus injects the header and connection after the D-Bus arguments"
    )]
    async fn start_player_url(
        &self,
        target: &str,
        uri: String,
        content_type: String,
        title: String,
        audio: bool,
        start: (f64, bool, f64, bool, u32),
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> Result<String, CallError> {
        let item = MediaItem::url(uri, content_type, title, audio)
            .map_err(|err| zbus::fdo::Error::InvalidArgs(err.to_string()))?;
        self.start_items(
            target,
            vec![item],
            playback_start(start)?,
            None,
            header,
            connection,
        )
        .await
    }

    /// A stale id or another application's D-Bus connection cannot stop or
    /// control a replacement session. The sender comes from the bus header.
    async fn control_player(
        &self,
        id: &str,
        command: &str,
        argument: f64,
        path: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), CallError> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::AccessDenied("missing sender".into()))?
            .to_string();
        let command = if command == "stop" {
            None
        } else {
            Some(media_command(command, argument, path)?)
        };
        self.engine
            .ask(|reply| Command::ControlPlayer {
                sender,
                id: id.into(),
                command,
                reply,
            })
            .await
            .flatten()
            .map_err(CallError::from_engine)
    }

    #[zbus(property)]
    /// 4: `StartPlayerWithTracks` takes the tracks to send and the subtitle
    /// style. 2: the start tuple carries the frame height as a fifth field.
    async fn player_api(&self) -> u32 {
        4
    }

    #[zbus(property)]
    async fn player_session(&self) -> PlayerSession {
        let snapshot = self.engine.snapshot();
        let owner = snapshot.media_owner.as_ref();
        PlayerSession {
            id: owner.map(|owner| owner.id.clone()).unwrap_or_default(),
            owner: owner.map(|owner| owner.sender.clone()).unwrap_or_default(),
            receiver: owner
                .map(|owner| owner.receiver.clone())
                .unwrap_or_default(),
            volume: snapshot.media_volume.unwrap_or(1.0),
            muted: snapshot.media_muted.unwrap_or(false),
            can_volume: snapshot.media_volume.is_some(),
            can_mute: snapshot.media_muted.is_some(),
        }
    }

    #[zbus(property)]
    async fn receivers(&self) -> Vec<Receiver> {
        self.engine.snapshot().receivers.clone()
    }

    #[zbus(property)]
    async fn session(&self) -> Session {
        self.engine.snapshot().session.clone()
    }

    #[zbus(property)]
    async fn link_probe(&self) -> String {
        self.engine.snapshot().link_probe.clone()
    }

    #[zbus(property)]
    async fn status(&self) -> Status {
        self.engine.snapshot().status.clone()
    }

    #[zbus(property)]
    async fn issues(&self) -> Vec<Issue> {
        self.engine.snapshot().issues.clone()
    }

    #[zbus(property)]
    async fn media(&self) -> Media {
        self.engine.snapshot().media.clone()
    }

    /// Can this desktop make a screen that exists only for the cast?
    #[zbus(property)]
    async fn virtual_available(&self) -> bool {
        self.engine.snapshot().virtual_available
    }
}

/// The client side. Generated from the same interface, so the two cannot drift.
#[zbus::proxy(
    interface = "br.com.biglinux.BigNetScreen1",
    default_service = "br.com.biglinux.BigNetScreen.Service",
    default_path = "/br/com/biglinux/BigNetScreen"
)]
pub trait Service {
    fn keep_alive(&self) -> zbus::Result<()>;
    fn restart_when_idle(&self) -> zbus::Result<()>;
    fn cast(&self, id: &str, source: &str, page_text: &[(String, String)]) -> zbus::Result<()>;
    fn screens(&self) -> zbus::Result<Vec<(String, String)>>;
    fn stop(&self) -> zbus::Result<()>;
    fn rescan(&self) -> zbus::Result<()>;
    fn set_auto_discovery(&self, on: bool) -> zbus::Result<()>;
    fn forget_identity(&self, id: &str) -> zbus::Result<()>;
    fn reload_settings(&self) -> zbus::Result<()>;
    fn send_media(&self, target: &str, paths: &[String]) -> zbus::Result<()>;
    fn start_player(
        &self,
        target: &str,
        paths: &[String],
        start: (f64, bool, f64, bool, u32),
    ) -> zbus::Result<String>;
    fn start_player_with_tracks(
        &self,
        target: &str,
        paths: &[String],
        start: (f64, bool, f64, bool, u32),
        tracks: (i32, i32, &str),
        subtitle_style: HashMap<&str, zbus::Variant<'_>>,
    ) -> zbus::Result<String>;
    fn start_player_url(
        &self,
        target: &str,
        uri: &str,
        content_type: &str,
        title: &str,
        audio: bool,
        start: (f64, bool, f64, bool, u32),
    ) -> zbus::Result<String>;
    fn control_player(
        &self,
        id: &str,
        command: &str,
        argument: f64,
        path: &str,
    ) -> zbus::Result<()>;
    #[zbus(property)]
    fn player_api(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn player_session(&self) -> zbus::Result<PlayerSession>;
    fn control_media(&self, command: &str, argument: f64, path: &str) -> zbus::Result<()>;

    #[zbus(property)]
    fn receivers(&self) -> zbus::Result<Vec<Receiver>>;
    #[zbus(property)]
    fn session(&self) -> zbus::Result<Session>;
    #[zbus(property)]
    fn link_probe(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn status(&self) -> zbus::Result<Status>;
    #[zbus(property)]
    fn issues(&self) -> zbus::Result<Vec<Issue>>;
    #[zbus(property)]
    fn media(&self) -> zbus::Result<Media>;
    #[zbus(property)]
    fn virtual_available(&self) -> zbus::Result<bool>;
}

/// Serves the interface on the session bus until the process ends.
///
/// # Errors
///
/// The session bus is unreachable or another process keeps the name.
pub async fn serve(engine: engine::Handle) -> zbus::Result<zbus::Connection> {
    let connection = zbus::connection::Builder::session()
        .serve_at(
            OBJECT_PATH,
            Service {
                engine: engine.clone(),
            },
        )
        .build()
        .await?;
    forward_disconnects(&connection, engine).await?;
    emit_property_changes(&connection).await?;
    // Last: a client that finds the service hears of every change from then on.
    connection.request_name(BUS_NAME).await?;
    Ok(connection)
}

/// Tells the engine about every client connection that leaves the bus, so a
/// player's session ends with its owner.
async fn forward_disconnects(
    connection: &zbus::Connection,
    engine: engine::Handle,
) -> zbus::Result<()> {
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let mut owners = bus.receive_name_owner_changed().await?;
    tokio::spawn(async move {
        while let Some(change) = owners.next().await {
            let Ok(args) = change.args() else {
                continue;
            };
            if args.new_owner().is_none()
                && args.name().as_str().starts_with(':')
                && engine
                    .send(Command::PlayerGone(args.name().to_string()))
                    .await
                    .is_err()
            {
                break;
            }
        }
    });
    Ok(())
}

/// A client redraws only on a property's change signal.
async fn emit_property_changes(connection: &zbus::Connection) -> zbus::Result<()> {
    let emitter = connection
        .object_server()
        .interface::<_, Service>(OBJECT_PATH)
        .await?;
    let mut snapshots = emitter.get().await.engine.subscribe();
    let mut previous = snapshots.borrow_and_update().clone();
    tokio::spawn(async move {
        while snapshots.changed().await.is_ok() {
            let current = snapshots.borrow().clone();
            let interface = emitter.get().await;
            let context = emitter.signal_emitter();
            if current.receivers != previous.receivers {
                let _ = interface.receivers_changed(context).await;
            }
            if current.session != previous.session {
                let _ = interface.session_changed(context).await;
            }
            if current.link_probe != previous.link_probe {
                let _ = interface.link_probe_changed(context).await;
            }
            if current.status != previous.status {
                let _ = interface.status_changed(context).await;
            }
            if current.issues != previous.issues {
                let _ = interface.issues_changed(context).await;
            }
            if current.media != previous.media {
                let _ = interface.media_changed(context).await;
            }
            if current.media_owner != previous.media_owner
                || current.media_volume != previous.media_volume
                || current.media_muted != previous.media_muted
            {
                let _ = interface.player_session_changed(context).await;
            }
            if current.virtual_available != previous.virtual_available {
                let _ = interface.virtual_available_changed(context).await;
            }
            previous = current;
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests;
