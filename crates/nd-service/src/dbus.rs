//! The D-Bus face of the service, and the proxy its clients use.
//!
//! D-Bus and not a socket of our own: it is what a panel applet already
//! speaks, from QML or JavaScript, with no library from us; it gives us
//! start-on-demand for free, so nothing runs while nothing is sharing; and
//! `zbus` is already in this tree for the portal and NetworkManager.
//!
//! Preferences live in the file `nd_core::settings` owns. A client
//! that changes them writes the file and calls [`ServiceProxy::reload_settings`],
//! which is one method instead of a second copy of every field.

use std::collections::HashMap;

use futures::{FutureExt, StreamExt, TryStreamExt};
use zbus::fdo::RequestNameFlags;

use nd_capture::Requester;
use nd_chromecast::file_server::MediaFile;
use nd_chromecast::media::MediaItem;
use nd_core::media::{MediaCommand, PlaybackStart, Subtitle, TrackChoice};
use nd_core::subtitles::{MAX_SUBTITLE_BYTES, StyleValue, SubtitleStyle};

use crate::engine::{self, Command};
use crate::wire::{Issue, Media, PlayerSession, Receiver, Refusal, Session, Status};
use crate::{BUS_NAME, OBJECT_PATH};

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

/// How many files one call reads at once, for a long list to be ready in the
/// time a caller waits.
const INSPECTED_AT_ONCE: usize = 8;

/// Reads the files to send, codecs included, off the bus's thread.
async fn inspect_media(paths: Vec<String>) -> zbus::fdo::Result<Vec<MediaFile>> {
    if paths.is_empty() || paths.len() > nd_core::media::MAX_FILES {
        return Err(zbus::fdo::Error::InvalidArgs(format!(
            "select between 1 and {} files",
            nd_core::media::MAX_FILES
        )));
    }
    futures::stream::iter(paths)
        .map(|path| async move {
            tokio::task::spawn_blocking(move || {
                MediaFile::inspect(std::path::Path::new(&path))
                    .map(MediaFile::check_streams)
                    .map_err(|err| zbus::fdo::Error::InvalidArgs(format!("{path}: {err}")))
            })
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
        })
        .buffered(INSPECTED_AT_ONCE)
        .try_collect()
        .await
}

/// The subtitle formats `subparse` reads, by extension.
const SUBTITLE_EXTENSIONS: [&str; 7] = ["srt", "sub", "smi", "sami", "ssa", "ass", "vtt"];

/// Reads the player's subtitle style: its `sub-*` settings by the names
/// [`SubtitleStyle::set`] takes, each left as the player's default when the
/// caller does not send it.
fn subtitle_style(
    settings: &HashMap<String, zbus::OwnedVariant>,
) -> zbus::fdo::Result<SubtitleStyle> {
    let mut style = SubtitleStyle::default();
    for (key, value) in settings {
        let value = match &**value {
            zbus::Variant::Str(text) => StyleValue::Text(text.as_str()),
            zbus::Variant::I32(number) => StyleValue::Integer(i64::from(*number)),
            zbus::Variant::I64(number) => StyleValue::Integer(*number),
            zbus::Variant::F64(number) => StyleValue::Number(*number),
            zbus::Variant::Bool(flag) => StyleValue::Flag(*flag),
            other => {
                return Err(zbus::fdo::Error::InvalidArgs(format!(
                    "subtitle style {key}: a {} value is not taken",
                    other.value_signature()
                )));
            }
        };
        style
            .set(key, value)
            .map_err(|err| zbus::fdo::Error::InvalidArgs(err.to_string()))?;
    }
    Ok(style)
}

/// Reads the player's track choice: the audio track's place or -1 for none,
/// the subtitle track's place or -1 for none, and a subtitle file, which
/// wins over a subtitle track when not empty.
async fn track_choice(
    (audio, subtitle, subtitle_file): (i32, i32, String),
    subtitle_style: SubtitleStyle,
) -> zbus::fdo::Result<TrackChoice> {
    let place = |place: i32| {
        u32::try_from(place)
            .ok()
            .filter(|place| *place <= nd_core::media::MAX_TRACK_PLACE)
            .ok_or_else(|| {
                zbus::fdo::Error::InvalidArgs(format!(
                    "track place {place} is not between -1 and {}",
                    nd_core::media::MAX_TRACK_PLACE
                ))
            })
    };
    let audio = if audio == -1 {
        None
    } else {
        Some(place(audio)?)
    };
    let subtitle = if !subtitle_file.is_empty() {
        Some(Subtitle::File(subtitle_path(subtitle_file).await?))
    } else if subtitle == -1 {
        None
    } else {
        Some(Subtitle::Track(place(subtitle)?))
    };
    Ok(TrackChoice {
        audio,
        subtitle,
        subtitle_style,
    })
}

/// A subtitle file a caller named: an absolute path to a regular file of a
/// format `subparse` reads, within [`MAX_SUBTITLE_BYTES`].
async fn subtitle_path(path: String) -> zbus::fdo::Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(path);
    let invalid = |why: &str| zbus::fdo::Error::InvalidArgs(format!("{}: {why}", path.display()));
    if !path.is_absolute() {
        return Err(invalid("not an absolute path"));
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if !extension.is_some_and(|extension| SUBTITLE_EXTENSIONS.contains(&extension.as_str())) {
        return Err(invalid("not a subtitle file"));
    }
    let checked = path.clone();
    let metadata = tokio::task::spawn_blocking(move || std::fs::metadata(checked))
        .await
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
        .map_err(|err| invalid(&err.to_string()))?;
    if !metadata.is_file() {
        return Err(invalid("not a regular file"));
    }
    if metadata.len() > MAX_SUBTITLE_BYTES {
        return Err(invalid("too large for a subtitle file"));
    }
    Ok(path)
}

/// Only the window may name a screen: any other caller captures through the
/// portal, which asks the person and cannot be told one.
fn check_screen_request(requester: Requester, screen: Option<&str>) -> Result<(), Refusal> {
    if requester == Requester::Other && screen.is_some() {
        return Err(Refusal::ScreenNeedsWindow);
    }
    Ok(())
}

fn media_command(command: &str, argument: f64, path: &str) -> zbus::fdo::Result<MediaCommand> {
    crate::wire::media_command_from_args(command, argument, path)
        .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown media command `{command}`")))
}

fn playback_start(
    (seconds, paused, volume, muted, height): (f64, bool, f64, bool, u32),
) -> zbus::fdo::Result<PlaybackStart> {
    PlaybackStart {
        seconds,
        paused,
        volume,
        muted,
        height,
    }
    .validate()
    .map_err(|err| zbus::fdo::Error::InvalidArgs(err.to_string()))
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

    /// Exits as soon as nothing is being shared, at once when idle, so the
    /// next call activates a fresh process. A runtime installed since this one
    /// started (NDI) loads only in a new process. A service started by hand in
    /// the foreground ignores this.
    async fn restart_when_idle(&self) -> Result<(), CallError> {
        self.engine
            .send(Command::RestartWhenIdle)
            .await
            .map_err(CallError::from_engine)
    }

    /// Starts sharing to a receiver.
    ///
    /// `source` is `monitor`, `window` or `virtual`; `monitor:DP-1` names
    /// one of [`Self::screens`]. `page_text` is for the browser page of a web
    /// share and may be empty; see [`crate::web_page_text`].
    ///
    /// A caller other than the window captures through the desktop portal,
    /// which asks the person every time and cannot be told a screen.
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
    /// subtitles (see [`subtitle_style`]).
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
        let subtitle_style = self::subtitle_style(&subtitle_style)?;
        self.with_files(target, true, async |stops| {
            let tracks = track_choice(tracks, subtitle_style).await?;
            let mut files = inspect_media(paths).await?;
            if let Some(first) = files.first_mut() {
                if let Some(Subtitle::Track(place)) = tracks.subtitle {
                    let source = nd_core::media::MediaSource::File(first.path.clone());
                    first.text_subtitle = tokio::task::spawn_blocking(move || {
                        nd_core::media::subtitle_is_text(&source, place)
                    })
                    .await
                    .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
                    .ok_or_else(|| {
                        zbus::fdo::Error::InvalidArgs(format!(
                            "the file has no subtitle track {place}"
                        ))
                    })?;
                }
                let replan = tracks.audio != first.tracks.audio;
                first.tracks = tracks;
                if replan {
                    let mut file = first.clone();
                    *first = tokio::task::spawn_blocking(move || {
                        file.plan_remux();
                        file
                    })
                    .await
                    .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
                }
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
/// Claiming the name is what makes D-Bus activation work: a client calls the
/// name, the bus starts this, and the call lands on the object below.
///
/// # Errors
///
/// The session bus is unreachable or another process keeps the name.
pub async fn serve(engine: engine::Handle) -> zbus::Result<zbus::Connection> {
    let connection = zbus::connection::Builder::session()
        .name(BUS_NAME)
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
    Ok(connection)
}

/// How long a call may take to reach the engine: `Cast` first asks the bus who
/// called.
const CALL_ON_ITS_WAY: std::time::Duration = std::time::Duration::from_secs(1);

/// The calls to the service that arrive on its connection. Every wait goes on
/// reading them: a full queue would hold back the bus's answers.
pub struct Calls {
    messages: zbus::MessageStream,
    last: Option<std::time::Instant>,
}

impl Calls {
    pub fn on(connection: &zbus::Connection) -> Self {
        Self {
            messages: connection.into(),
            last: None,
        }
    }

    /// Follows the calls until the bus disconnects. Cancel safe.
    pub async fn follow(&mut self) {
        while let Some(Ok(message)) = self.messages.next().await {
            self.note(&message);
        }
    }

    /// Follows the calls while `work` runs.
    pub async fn during<T>(&mut self, work: impl Future<Output = T>) -> T {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return done,
                Some(Ok(message)) = self.messages.next() => self.note(&message),
            }
        }
    }

    /// Reading a property or asking for a restart is no reason to stay.
    fn note(&mut self, message: &zbus::Message) {
        let header = message.header();
        if message.message_type() == zbus::message::Type::MethodCall
            && header.interface().is_none_or(|name| name == INTERFACE)
            && header.member().is_none_or(|name| name != "RestartWhenIdle")
        {
            self.last = Some(std::time::Instant::now());
        }
    }

    /// The time left for the last call to reach the engine.
    fn on_its_way(&self) -> Option<std::time::Duration> {
        CALL_ON_ITS_WAY
            .checked_sub(self.last?.elapsed())
            .filter(|rest| !rest.is_zero())
    }

    /// Gives the bus name up, for the next call to start another service, and
    /// tells whether this one can leave. It stays for a call on its way to the
    /// engine: leaving would end what the call is starting.
    ///
    /// # Errors
    ///
    /// The bus's, when it can neither release the name nor give it back.
    pub async fn release_name(&mut self, connection: &zbus::Connection) -> zbus::Result<bool> {
        if self.on_its_way().is_none() {
            self.during(connection.release_name(BUS_NAME)).await?;
            // The bus delivers in order: every call to the name is here by now.
            while let Some(Some(Ok(message))) = self.messages.next().now_or_never() {
                self.note(&message);
            }
            if self.on_its_way().is_none() {
                return Ok(true);
            }
            let flags = RequestNameFlags::ALLOW_REPLACEMENT | RequestNameFlags::DO_NOT_QUEUE;
            let taken_back = connection.request_name_with_flags(BUS_NAME, flags);
            match self.during(taken_back).await {
                Ok(_) => {}
                // A service just started has it, and clients reach only that one.
                Err(zbus::Error::NameTaken) => return Ok(true),
                Err(err) => return Err(err),
            }
        }
        if let Some(rest) = self.on_its_way() {
            let _ = tokio::time::timeout(rest, self.follow()).await;
        }
        Ok(false)
    }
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

/// A property is only useful to an applet if it says when it changed.
/// Everything published comes from one snapshot, so one task watching it
/// emits every notification there is.
async fn emit_property_changes(connection: &zbus::Connection) -> zbus::Result<()> {
    let emitter = connection
        .object_server()
        .interface::<_, Service>(OBJECT_PATH)
        .await?;
    let mut snapshots = emitter.get().await.engine.subscribe();
    tokio::spawn(async move {
        let mut previous = snapshots.borrow().clone();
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

/// Returns once the service has had nothing to do for `grace`, or at once
/// when idle after a client asked for a restart.
///
/// This is what keeps "start on demand" from meaning "start once and stay
/// forever". Sessions and explicit client keepalives extend its lifetime.
/// Discovery updates do not: receivers can keep appearing while no client
/// needs the service, and resetting the deadline for each update prevents exit.
pub async fn idle_after(
    mut snapshots: tokio::sync::watch::Receiver<engine::Snapshot>,
    grace: std::time::Duration,
) {
    fn idle(snapshot: &engine::Snapshot) -> bool {
        snapshot.session.is_idle() && !snapshot.media.active && snapshot.reading == 0
    }

    loop {
        while !idle(&snapshots.borrow()) {
            if snapshots.changed().await.is_err() {
                return;
            }
        }
        if snapshots.borrow().restart_requested {
            return;
        }
        let mut deadline = tokio::time::Instant::now() + grace;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    if idle(&snapshots.borrow()) {
                        return;
                    }
                    break;
                }
                result = snapshots.changed() => {
                    if result.is_err() {
                        return;
                    }
                    let current = snapshots.borrow();
                    if !idle(&current) || current.restart_requested {
                        break;
                    }
                    if let Some(activity) = current.last_client_activity {
                        deadline = deadline.max(activity + grace);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
