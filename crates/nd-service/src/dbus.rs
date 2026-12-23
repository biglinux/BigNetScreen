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

use futures::{StreamExt, TryStreamExt};

use nd_capture::Requester;
use nd_chromecast::file_server::MediaFile;
use nd_chromecast::media::MediaItem;
use nd_core::media::{MediaCommand, PlaybackStart, Subtitle, TrackChoice};
use nd_core::subtitles::{MAX_SUBTITLE_BYTES, StyleValue, SubtitleStyle};

use crate::engine::{self, Command};
use crate::wire::{Issue, Media, PlayerSession, Receiver, Session, Status};
use crate::{BUS_NAME, OBJECT_PATH};

/// The interface name. The trailing `1` is the version, as D-Bus convention
/// has it: a second incompatible shape becomes `…BigNetScreen2` and both can
/// be served at once while clients catch up.
pub const INTERFACE: &str = "br.com.biglinux.BigNetScreen1";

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
fn check_screen_request(requester: Requester, screen: Option<&str>) -> zbus::fdo::Result<()> {
    if requester == Requester::Other && screen.is_some() {
        return Err(zbus::fdo::Error::NotSupported(
            crate::wire::refusal::SCREEN_NEEDS_WINDOW.into(),
        ));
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
    /// service kept from leaving meanwhile. A receiver that cannot take files
    /// is refused before, since reading can take long; the engine decides
    /// again when they are ready. A Stop meanwhile is for these files too.
    /// `controlled` says a player will control the playback.
    async fn with_files<T>(
        &self,
        target: &str,
        controlled: bool,
        send: impl AsyncFnOnce(tokio::sync::watch::Receiver<()>) -> zbus::fdo::Result<T>,
    ) -> zbus::fdo::Result<T> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.engine
            .send(Command::StartReading(reply))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let mut stops = answer
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        let unstopped = stops.clone();
        let refusal = self.engine.snapshot().file_refusal(target, controlled);
        let sent = match refusal {
            Some(why) => Err(zbus::fdo::Error::Failed(why.into())),
            None => tokio::select! {
                biased;
                Ok(()) = stops.changed() => {
                    Err(zbus::fdo::Error::Failed(crate::wire::refusal::STOPPED_READING.into()))
                }
                sent = send(unstopped) => sent,
            },
        };
        self.engine
            .send(Command::EndReading)
            .await
            .map_err(zbus::fdo::Error::Failed)?;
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
    ) -> zbus::fdo::Result<String> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::AccessDenied("missing sender".into()))?
            .to_string();
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.engine
            .send(Command::StartPlayer {
                sender: sender.clone(),
                target: target.into(),
                files,
                start,
                stops,
                reply,
            })
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let id = answer
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
            .map_err(zbus::fdo::Error::Failed)?;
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
                .map_err(zbus::fdo::Error::Failed)?;
            return Err(zbus::fdo::Error::Failed(
                "player disconnected while starting".into(),
            ));
        }
        Ok(id)
    }
}

#[zbus::interface(name = "br.com.biglinux.BigNetScreen1")]
impl Service {
    /// Keeps discovery available while an interactive client is open.
    async fn keep_alive(&self) -> zbus::fdo::Result<()> {
        self.engine
            .send(Command::KeepAlive)
            .await
            .map_err(zbus::fdo::Error::Failed)
    }
    /// Exits as soon as nothing is being shared, at once when idle, so the
    /// next call activates a fresh process. A runtime installed since this one
    /// started (NDI) loads only in a new process; `--foreground` ignores this.
    async fn restart_when_idle(&self) -> zbus::fdo::Result<()> {
        self.engine
            .send(Command::RestartWhenIdle)
            .await
            .map_err(zbus::fdo::Error::Failed)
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
    ) -> zbus::fdo::Result<()> {
        let (source, screen) = crate::wire::source_from_arg(source)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown source `{source}`")))?;
        let requester = crate::caller::requester(&header, connection).await;
        check_screen_request(requester, screen.as_deref())?;
        self.engine
            .cast(id.to_string(), source, screen, requester, page_text)
            .await
            .map_err(zbus::fdo::Error::Failed)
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
    async fn stop(&self) -> zbus::fdo::Result<()> {
        self.engine
            .send(Command::Stop)
            .await
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn rescan(&self) -> zbus::fdo::Result<()> {
        self.engine
            .send(Command::Rescan)
            .await
            .map_err(zbus::fdo::Error::Failed)
    }

    async fn set_auto_discovery(&self, on: bool) -> zbus::fdo::Result<()> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.engine
            .send(Command::SetAutoDiscovery(on, reply))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        result
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    /// Re-reads the preferences file and applies what changed.
    async fn reload_settings(&self) -> zbus::fdo::Result<()> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.engine
            .send(Command::ReloadSettings(reply))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        result
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
    }

    /// Sends files to a receiver. Paths are read here, so a caller does not
    /// have to know which of them this receiver can play.
    async fn send_media(&self, target: &str, paths: Vec<String>) -> zbus::fdo::Result<()> {
        self.with_files(target, false, async |stops| {
            let files = inspect_media(paths).await?;
            self.engine
                .send_media(target.to_string(), files, stops)
                .await
                .map_err(zbus::fdo::Error::Failed)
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
    ) -> zbus::fdo::Result<()> {
        let command = media_command(command, argument, path)?;
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.engine
            .send(Command::ControlMedia(command, reply))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        answer
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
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
    ) -> zbus::fdo::Result<String> {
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
    ) -> zbus::fdo::Result<String> {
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
    ) -> zbus::fdo::Result<String> {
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
    ) -> zbus::fdo::Result<()> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::AccessDenied("missing sender".into()))?
            .to_string();
        let command = if command == "stop" {
            None
        } else {
            Some(media_command(command, argument, path)?)
        };
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.engine
            .send(Command::ControlPlayer {
                sender,
                id: id.into(),
                command,
                reply,
            })
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        answer
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?
            .map_err(zbus::fdo::Error::Failed)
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
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::{mpsc, watch};

    use nd_core::settings::Settings;

    #[test]
    fn screen_named_by_window_only() {
        assert!(check_screen_request(Requester::Window, Some("DP-1")).is_ok());
        assert!(check_screen_request(Requester::Window, None).is_ok());
        assert!(check_screen_request(Requester::Other, None).is_ok());
        assert!(matches!(
            check_screen_request(Requester::Other, Some("DP-1")),
            Err(zbus::fdo::Error::NotSupported(reason))
                if reason == crate::wire::refusal::SCREEN_NEEDS_WINDOW
        ));
    }

    /// Bounds from the D-Bus contract: an absolute seek is a finite position
    /// from the start, a volume a finite level from 0 to 1.
    #[test]
    fn media_arguments_bounded() {
        let cases = [
            ("seek-to", 0.0, Some(MediaCommand::SeekTo(0.0))),
            ("seek-to", 90.5, Some(MediaCommand::SeekTo(90.5))),
            ("seek-to", -1.0, None),
            ("seek-to", f64::NAN, None),
            ("seek-to", f64::INFINITY, None),
            ("volume", 0.0, Some(MediaCommand::SetVolume(0.0))),
            ("volume", 1.0, Some(MediaCommand::SetVolume(1.0))),
            ("volume", 0.4, Some(MediaCommand::SetVolume(0.4))),
            ("volume", -0.1, None),
            ("volume", 1.1, None),
            ("volume", f64::NAN, None),
            ("volume", f64::NEG_INFINITY, None),
            ("seek", -10.0, Some(MediaCommand::SeekRelative(-10.0))),
            ("seek", f64::NAN, None),
            ("seek", f64::INFINITY, None),
            ("pause", f64::NAN, Some(MediaCommand::SetPaused(true))),
            ("play", 0.0, Some(MediaCommand::SetPaused(false))),
            ("mute", 0.0, Some(MediaCommand::SetMute(true))),
            ("unmute", 0.0, Some(MediaCommand::SetMute(false))),
            ("toggle-pause", 0.0, Some(MediaCommand::TogglePause)),
            ("next", 0.0, Some(MediaCommand::Next)),
            ("rewind", 0.0, None),
        ];
        for (command, argument, expected) in cases {
            assert_eq!(
                media_command(command, argument, "").ok(),
                expected,
                "{command} {argument}"
            );
        }
        assert_eq!(
            media_command("remove", 0.0, "/music/a.mp3").ok(),
            Some(MediaCommand::Remove("/music/a.mp3".into()))
        );
    }

    #[tokio::test]
    async fn unusable_file_lists_refused() {
        for count in [0, nd_core::media::MAX_FILES + 1] {
            let refused = inspect_media(vec!["/nonexistent.mp3".into(); count]).await;
            assert!(
                refused.is_err_and(|err| err.to_string().contains("select between")),
                "{count}"
            );
        }
        let missing = inspect_media(vec!["/nonexistent.mp3".into()]).await;
        assert!(missing.is_err_and(|err| err.to_string().contains("/nonexistent.mp3")));
    }

    #[tokio::test]
    async fn subtitle_files_checked_before_reading() {
        let folder = std::env::temp_dir().join(format!("bns-subtitles-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("folder.srt")).unwrap();
        for (name, size) in [
            ("at-the-limit.srt", MAX_SUBTITLE_BYTES),
            ("over.srt", MAX_SUBTITLE_BYTES + 1),
            ("letter.txt", 10),
        ] {
            let file = std::fs::File::create(folder.join(name)).unwrap();
            file.set_len(size).unwrap();
        }
        for (path, why) in [
            ("relative.srt".into(), "not an absolute path"),
            (folder.join("letter.txt"), "not a subtitle file"),
            (folder.join("folder.srt"), "not a regular file"),
            (folder.join("over.srt"), "too large"),
        ] {
            let refused = subtitle_path(path.display().to_string()).await;
            assert!(
                refused.is_err_and(|err| err.to_string().contains(why)),
                "{why}"
            );
        }
        let accepted = folder.join("at-the-limit.srt");
        assert_eq!(
            subtitle_path(accepted.display().to_string()).await.unwrap(),
            accepted
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn idle_snapshot() -> engine::Snapshot {
        engine::Snapshot::initial(nd_core::settings::Settings::default())
    }

    #[tokio::test(start_paused = true)]
    async fn idle_service_exits_despite_receivers() {
        // Receivers appear and vanish the whole time a machine is idle; a
        // deadline restarted by every change would never expire.
        let (tx, rx) = watch::channel(idle_snapshot());
        let churn = tokio::spawn(async move {
            for n in 0..50u32 {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let mut snapshot = idle_snapshot();
                snapshot.status = crate::wire::Status::found(n % 3);
                if tx.send(snapshot).is_err() {
                    return;
                }
            }
        });
        tokio::time::timeout(
            Duration::from_secs(30),
            idle_after(rx, Duration::from_secs(10)),
        )
        .await
        .expect("an idle service must leave while discovery churns");
        churn.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn running_session_keeps_service_alive() {
        let (tx, rx) = watch::channel(idle_snapshot());
        let mut busy = idle_snapshot();
        busy.session.id = "receiver".into();
        tx.send(busy).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            idle_after(rx, Duration::from_secs(10)),
        )
        .await;
        assert!(result.is_err(), "a live session must hold the service open");
    }

    #[tokio::test(start_paused = true)]
    async fn files_being_read_hold_the_service() {
        let mut reading = idle_snapshot();
        reading.reading = 1;
        reading.restart_requested = true;
        let (tx, rx) = watch::channel(reading);
        let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(180)));
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(!waiting.is_finished());
        tx.send_modify(|state| state.reading = 0);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("nothing is left to read")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn open_client_keeps_discovery_alive() {
        let (tx, rx) = watch::channel(idle_snapshot());
        let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(10)));
        tokio::task::yield_now().await;
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(8)).await;
            tx.send_modify(|state| state.last_client_activity = Some(tokio::time::Instant::now()));
            tokio::task::yield_now().await;
            assert!(!waiting.is_finished());
        }
        tokio::time::advance(Duration::from_secs(11)).await;
        waiting.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn restart_request_exits_idle_service() {
        let (tx, rx) = watch::channel(idle_snapshot());
        let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(180)));
        tokio::time::advance(Duration::from_secs(5)).await;
        tx.send_modify(|state| state.restart_requested = true);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("an idle service asked to restart must exit without its grace")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn restart_request_waits_for_running_session() {
        let mut busy = idle_snapshot();
        busy.session.id = "receiver".into();
        busy.restart_requested = true;
        let (tx, rx) = watch::channel(busy);
        let waiting = tokio::spawn(idle_after(rx, Duration::from_secs(180)));
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(
            !waiting.is_finished(),
            "a restart must never cut a running share"
        );
        tx.send_modify(|state| state.session = crate::wire::Session::idle());
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the service must restart as soon as the share ends")
            .unwrap();
    }

    #[tokio::test]
    async fn stop_ends_the_reading_of_files() {
        let (commands, mut incoming) = mpsc::channel(8);
        let mut ready = idle_snapshot();
        ready.receivers = vec![Receiver::of(&nd_ndi::NdiPublisher::new("TV".into()))];
        let target = ready.receivers[0].id.clone();
        assert_eq!(ready.file_refusal(&target, false), None);
        let (_snapshots, snapshots) = watch::channel(ready);
        let service = Service {
            engine: engine::Handle {
                commands,
                snapshots,
            },
        };
        let person = async {
            let Some(Command::StartReading(reply)) = incoming.recv().await else {
                panic!("the engine is told before anything is read");
            };
            let (stops, stopped) = watch::channel(());
            reply.send(stopped).unwrap();
            tokio::task::yield_now().await;
            stops.send_replace(());
            assert!(matches!(incoming.recv().await, Some(Command::EndReading)));
        };
        let endless =
            service.with_files::<()>(&target, false, async |_| std::future::pending().await);
        let both = async { tokio::join!(endless, person) };
        let (sent, ()) = tokio::time::timeout(Duration::from_secs(5), both)
            .await
            .expect("a Stop is for the files being read too");
        assert!(sent.is_err());
    }

    /// The next command but the ones around reading files, which `reading`
    /// counts: up when a call starts to read, down when it ends.
    async fn next_command(incoming: &mut mpsc::Receiver<Command>, reading: &mut i32) -> Command {
        loop {
            match incoming.recv().await.unwrap() {
                Command::StartReading(reply) => {
                    *reading += 1;
                    reply.send(watch::channel(()).1).unwrap();
                }
                Command::EndReading => *reading -= 1,
                command => return command,
            }
        }
    }

    /// Stands in for the engine: checks the commands the interface forwards
    /// for one start, one control, one URL start and the client leaving.
    fn answer_player_calls(
        mut incoming: mpsc::Receiver<Command>,
        expected_sender: String,
        expected_subtitle: std::path::PathBuf,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut reading = 0;
            match next_command(&mut incoming, &mut reading).await {
                Command::StartPlayer {
                    sender,
                    target,
                    files,
                    start,
                    reply,
                    ..
                } => {
                    assert_eq!(sender, expected_sender);
                    assert_eq!(target, "living-room");
                    assert_eq!(reading, 1, "the refused call has ended");
                    let [MediaItem::File(file)] = &files[..] else {
                        panic!("expected one file, got {files:?}");
                    };
                    assert_eq!(
                        file.tracks,
                        TrackChoice {
                            audio: Some(1),
                            subtitle: Some(Subtitle::File(expected_subtitle)),
                            subtitle_style: SubtitleStyle {
                                size: 48,
                                backdrop: nd_core::subtitles::Backdrop::Box,
                                ..SubtitleStyle::default()
                            },
                        }
                    );
                    assert_eq!(
                        start,
                        nd_core::media::PlaybackStart {
                            seconds: 1.0,
                            paused: true,
                            volume: 0.25,
                            muted: true,
                            height: 720,
                        }
                    );
                    reply.send(Ok("session-a".into())).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
            match next_command(&mut incoming, &mut reading).await {
                Command::ControlPlayer {
                    sender,
                    id,
                    command,
                    reply,
                } => {
                    assert_eq!(sender, expected_sender);
                    assert_eq!(id, "session-a");
                    assert_eq!(reading, 0);
                    assert_eq!(command, Some(MediaCommand::SetVolume(0.37)));
                    reply.send(Ok(())).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
            match next_command(&mut incoming, &mut reading).await {
                Command::StartPlayer {
                    sender,
                    target,
                    files,
                    start,
                    reply,
                    ..
                } => {
                    assert_eq!(sender, expected_sender);
                    assert_eq!(target, "living-room");
                    assert_eq!(start.seconds, 0.0);
                    assert!(matches!(
                        &files[..],
                        [MediaItem::Url {
                            kind: nd_core::media::MediaKind::Music,
                            ..
                        }]
                    ));
                    reply.send(Ok("session-url".into())).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
            match next_command(&mut incoming, &mut reading).await {
                Command::PlayerGone(sender) => assert_eq!(sender, expected_sender),
                other => panic!("unexpected {other:?}"),
            }
        })
    }

    /// The test binary calls, and it is not the window.
    #[tokio::test]
    #[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
    async fn other_program_cast_asks_desktop() {
        assert_eq!(std::env::var("BNS_TEST_PRIVATE_BUS").as_deref(), Ok("1"));
        let (commands, mut incoming) = mpsc::channel(32);
        let (_snapshots, receiver) = watch::channel(engine::Snapshot::initial(Settings::default()));
        let service = serve(engine::Handle {
            commands,
            snapshots: receiver,
        })
        .await
        .unwrap();
        let client = zbus::Connection::session().await.unwrap();
        let proxy = ServiceProxy::new(&client).await.unwrap();
        let engine = tokio::spawn(async move {
            match incoming.recv().await.unwrap() {
                Command::Cast {
                    id,
                    source,
                    screen,
                    requester,
                    reply,
                    ..
                } => {
                    assert_eq!(id, "living-room");
                    assert_eq!(source, nd_core::capture::SourceType::Monitor);
                    assert_eq!(screen, None);
                    assert_eq!(requester, Requester::Other);
                    reply.send(Ok(())).unwrap();
                }
                other => panic!("unexpected {other:?}"),
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let refused = proxy
                .cast("living-room", "screen:DP-1", &[])
                .await
                .unwrap_err();
            assert!(
                matches!(&refused, zbus::Error::FDO(error) if matches!(**error, zbus::fdo::Error::NotSupported(_))),
                "{refused:?}"
            );
            proxy.cast("living-room", "screen", &[]).await.unwrap();
            engine.await.unwrap();
        })
        .await
        .unwrap();
        drop(service);
    }

    #[tokio::test]
    #[ignore = "requires BNS_TEST_PRIVATE_BUS=1 and a private dbus-run-session"]
    async fn player_calls_use_caller_connection() {
        assert_eq!(std::env::var("BNS_TEST_PRIVATE_BUS").as_deref(), Ok("1"));
        let path = std::env::temp_dir().join(format!("bns-player-api-{}.mp3", std::process::id()));
        std::fs::write(&path, []).unwrap();
        let subtitle =
            std::env::temp_dir().join(format!("bns-player-api-{}.srt", std::process::id()));
        std::fs::write(&subtitle, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
        let (commands, incoming) = mpsc::channel(32);
        let mut listed = idle_snapshot();
        listed.receivers = vec![Receiver::of(&nd_ndi::NdiPublisher::new("TV".into()))];
        listed.receivers[0].id = "living-room".into();
        listed.receivers[0].kind = "chromecast".into();
        let (_snapshots, receiver) = watch::channel(listed);
        let service = serve(engine::Handle {
            commands,
            snapshots: receiver,
        })
        .await
        .unwrap();
        let client = zbus::Connection::session().await.unwrap();
        let proxy = ServiceProxy::new(&client).await.unwrap();
        let expected_sender = client.unique_name().unwrap().to_string();
        let engine = answer_player_calls(incoming, expected_sender, subtitle.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(proxy.player_api().await.unwrap(), 4);
            assert!(proxy.player_session().await.unwrap().id.is_empty());
            let file = [path.display().to_string()];
            let start = (1.0, true, 0.25, true, 720);
            // Refused before the engine hears of them.
            for tracks in [
                (64, -1, ""),
                (0, -2, ""),
                (0, -1, "relative.srt"),
                (0, -1, "/"),
            ] {
                assert!(
                    proxy
                        .start_player_with_tracks(
                            "living-room",
                            &file,
                            start,
                            tracks,
                            HashMap::new()
                        )
                        .await
                        .is_err(),
                    "{tracks:?}"
                );
            }
            for (key, value) in [
                ("color", zbus::Variant::from("white")),
                ("size", zbus::Variant::from(0)),
                ("bold", zbus::Variant::from("yes")),
            ] {
                assert!(
                    proxy
                        .start_player_with_tracks(
                            "living-room",
                            &file,
                            start,
                            (0, -1, ""),
                            HashMap::from([(key, value)])
                        )
                        .await
                        .is_err(),
                    "{key}"
                );
            }
            let unknown = proxy.start_player("bedroom", &file, start).await;
            assert!(unknown.is_err_and(|err| {
                err.to_string()
                    .contains(crate::wire::refusal::UNKNOWN_RECEIVER)
            }));
            let style = HashMap::from([
                ("size", zbus::Variant::from(48)),
                ("backdrop", zbus::Variant::from("box")),
                ("added-later", zbus::Variant::from(true)),
            ]);
            let id = proxy
                .start_player_with_tracks(
                    "living-room",
                    &file,
                    start,
                    (1, 0, &subtitle.display().to_string()),
                    style,
                )
                .await
                .unwrap();
            assert_eq!(id, "session-a");
            assert!(
                proxy
                    .control_player(&id, "volume", f64::NAN, "")
                    .await
                    .is_err()
            );
            proxy.control_player(&id, "volume", 0.37, "").await.unwrap();
            let id = proxy
                .start_player_url(
                    "living-room",
                    "https://example.invalid/radio",
                    "audio/mpeg",
                    "Test radio",
                    true,
                    (0.0, false, 1.0, false, 0),
                )
                .await
                .unwrap();
            assert_eq!(id, "session-url");
            drop(proxy);
            drop(client);
            engine.await.unwrap();
        })
        .await
        .unwrap();
        drop(service);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(subtitle).unwrap();
    }
}
