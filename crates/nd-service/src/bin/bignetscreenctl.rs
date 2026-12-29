//! The command line client.
//!
//! Every word of it goes through the same D-Bus interface a panel applet would
//! use, so the interface is exercised without the window.
//!
//! Calling any command starts the service if it is not running (D-Bus
//! activation), so `bignetscreenctl cast …` from a keyboard shortcut works on a
//! machine where nothing of ours is running yet.

use std::io::Write;
use std::process::ExitCode;

use futures::StreamExt;

use nd_core::capture::SourceType;
use nd_service::dbus::ServiceProxy;
use nd_service::wire::{Refusal, Session, Status, StatusKind, WITHOUT_SOUND, source_from_name};
use zbus::names::OwnedUniqueName;

const USAGE: &str = "\
bignetscreenctl: share a screen from the command line

  list                     receivers found, one per line, tab separated:
                           id, name, kind, state, address, and whether it
                           can be shared to (yes or no)
  status                   what the service is doing
  watch                    follow the status until interrupted
  rescan                   look for receivers again
  discovery on|off         look for receivers on its own, or only on rescan
  screens                  screens the window can stream directly, when
                           the compositor allows it (connector, description)
  cast <id> [source]       start sharing; source is screen (default), window
                           or virtual. The desktop's screen-sharing dialog
                           asks what to share every time; a virtual screen
                           is what that dialog offers, if it offers one.
                           Besides a receiver from the list, the id can be
                           local:webrtc-publisher (web browsers) or
                           local:ndi-publisher (NDI)
  stop                     end whatever is running
  restart                  restart the service once nothing is shared,
                           to use a runtime installed since it started (NDI)
  send <id> <file>...      send files to a receiver
  media <command> [value]  control what is playing:
                             play, pause, toggle-pause, next
                             seek <seconds>      back or forward, signed
                             seek-to <seconds>   from the start
                             volume <level>      from 0 to 1
                             mute, unmute
                             remove <file>       take a file off the queue
  -h, --help               show this help
  -V, --version            show the version

The service starts on demand and exits a few minutes after the last
session ends, so the screen keeps being shared with no window open.";

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect();
    let outcome = match args {
        Ok(args) => run(&args).await,
        // D-Bus carries text, so a file name that is not cannot be sent.
        Err(raw) => Err(Failure::Usage(format!(
            "`{}` is not valid UTF-8",
            raw.to_string_lossy().escape_debug()
        ))),
    };
    match outcome {
        Ok(()) | Err(Failure::ReaderLeft) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
        Err(Failure::Service(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// Why a command failed, which decides the exit status.
enum Failure {
    /// The words make no command: exit status 2.
    Usage(String),
    /// The bus, the service or the receiver said no: exit status 1.
    Service(String),
    /// Whoever read standard output closed it, as `| head` does.
    ReaderLeft,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Usage(message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Failure::Usage(message.to_owned())
    }
}

/// Prints one line, without the panic `println!` raises on a closed pipe.
fn say(line: &str) -> Result<(), Failure> {
    writeln!(std::io::stdout(), "{line}").map_err(|err| {
        if err.kind() == std::io::ErrorKind::BrokenPipe {
            Failure::ReaderLeft
        } else {
            Failure::Service(format!("could not write the output: {err}"))
        }
    })
}

/// Refuses words after the first `taken`, which a command would ignore.
fn no_more(args: &[String], taken: usize) -> Result<(), String> {
    match args.get(taken) {
        None => Ok(()),
        Some(extra) => Err(format!(
            "unexpected `{}` after `{}`",
            extra.escape_debug(),
            args[..taken].join(" ")
        )),
    }
}

/// Reaches the service, starting it if needed. Called only once a command's
/// words are known to be valid, so a usage error never touches the bus.
async fn connect() -> Result<ServiceProxy<'static>, Failure> {
    let connection = zbus::Connection::session()
        .await
        .map_err(|err| Failure::Service(format!("no session bus: {err}")))?;
    ServiceProxy::new(&connection)
        .await
        .map_err(|err| Failure::Service(format!("the session service is unreachable: {err}")))
}

async fn run(args: &[String]) -> Result<(), Failure> {
    let Some(command) = args.first().map(String::as_str) else {
        return say(USAGE);
    };
    if command == "help" || args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return say(USAGE);
    }
    if let "list" | "screens" | "status" | "watch" | "rescan" | "stop" | "restart" | "-V"
    | "--version" = command
    {
        no_more(args, 1)?;
    }

    match command {
        "-V" | "--version" => say(&format!("bignetscreenctl {}", nd_service::VERSION))?,
        "list" => print_receivers(&connect().await?).await?,
        "screens" => {
            for (name, description) in connect().await?.screens().await.map_err(bus)? {
                say(&format!(
                    "{}\t{}",
                    printable(&name),
                    printable(&description)
                ))?;
            }
        }
        "status" => say(&read_status(&connect().await?).await?)?,
        "watch" => watch(&connect().await?).await?,
        "rescan" => connect().await?.rescan().await.map_err(bus)?,
        "discovery" => {
            let on = match args.get(1).map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => return Err("discovery takes on or off".into()),
            };
            no_more(args, 2)?;
            connect().await?.set_auto_discovery(on).await.map_err(bus)?;
        }
        "cast" => {
            let (id, source) = cast_arguments(&args[1..])?;
            no_more(args, 3)?;
            connect().await?.cast(id, &source, &[]).await.map_err(bus)?;
        }
        "stop" => connect().await?.stop().await.map_err(bus)?,
        "restart" => connect().await?.restart_when_idle().await.map_err(bus)?,
        "send" => {
            let (id, paths) = send_arguments(&args[1..])?;
            connect().await?.send_media(id, &paths).await.map_err(bus)?;
        }
        "media" => {
            let (what, value, path) = media_arguments(&args[1..])?;
            let service = connect().await?;
            service
                .control_media(what, value, &path)
                .await
                .map_err(bus)?;
        }
        other => return Err(format!("unknown command `{other}`\n\n{USAGE}").into()),
    }
    Ok(())
}

/// The receiver and the source `Cast` takes, from the words after `cast`. A
/// monitor is called a screen here.
fn cast_arguments(args: &[String]) -> Result<(&str, String), String> {
    let id = args.first().ok_or("cast needs the id of a receiver")?;
    let word = args.get(1).map_or("screen", String::as_str);
    let source = match word.strip_prefix("screen") {
        Some(name) => format!("{}{name}", SourceType::Monitor.as_str()),
        None => word.to_owned(),
    };
    if nd_service::wire::source_from_arg(&source).is_none() {
        return Err(format!("unknown source `{}`", word.escape_debug()));
    }
    Ok((id, source))
}

/// `path` as the service, which has a working directory of its own, finds it.
/// A link to a file whose name D-Bus cannot carry is not followed.
fn absolute(path: &str) -> String {
    std::fs::canonicalize(path)
        .and_then(|target| match target.to_str() {
            Some(_) => Ok(target),
            None => std::path::absolute(path),
        })
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or_else(|| path.to_owned())
}

/// The receiver and the absolute paths `SendMedia` takes, from the words
/// after `send`.
fn send_arguments(args: &[String]) -> Result<(&str, Vec<String>), String> {
    let id = args.first().ok_or("send needs the id of a receiver")?;
    let paths: Vec<String> = args[1..].iter().map(|path| absolute(path)).collect();
    if paths.is_empty() {
        return Err("send needs at least one file".into());
    }
    Ok((id, paths))
}

/// The receivers, one per line, tab separated.
async fn print_receivers(service: &ServiceProxy<'_>) -> Result<(), Failure> {
    for receiver in service.receivers().await.map_err(bus)? {
        say(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            printable(&receiver.id),
            printable(&receiver.display_name),
            printable(&receiver.kind),
            printable(&receiver.state),
            printable(&receiver.address),
            if receiver.castable { "yes" } else { "no" }
        ))?;
    }
    Ok(())
}

/// The status now and again at every change. A service that leaves is said,
/// not started again, and followed once another client starts it.
async fn watch(service: &ServiceProxy<'_>) -> Result<(), Failure> {
    let mut statuses = service.receive_status_changed().await;
    let mut sessions = service.receive_session_changed().await;
    let mut owners = service.inner().receive_owner_changed().await.map_err(bus)?;
    let mut current = service.clone();
    let mut shown = read_status(service).await?;
    say(&shown)?;
    let mut followed = owner(service).await?;
    loop {
        tokio::select! {
            Some(_) = statuses.next() => {}
            Some(_) = sessions.next() => {}
            Some(owner) = owners.next() => {
                followed = owner.map(Into::into);
                if followed.is_some() {
                    // The other proxy keeps what the service before said.
                    current = ServiceProxy::new(service.inner().connection())
                        .await
                        .map_err(bus)?;
                    statuses = current.receive_status_changed().await;
                    sessions = current.receive_session_changed().await;
                }
            }
            else => return Ok(()),
        }
        let status = if followed.is_some() {
            match read_status(&current).await {
                // It left before it answered.
                Err(_) if owner(service).await? != followed => None,
                status => Some(status?),
            }
        } else {
            None
        };
        let line = status.unwrap_or_else(|| "the session service is not running".to_owned());
        if line != shown {
            say(&line)?;
            shown = line;
        }
    }
}

/// Who runs the service, if anybody does.
async fn owner(service: &ServiceProxy<'_>) -> Result<Option<OwnedUniqueName>, Failure> {
    let proxy = service.inner();
    let owner = zbus::fdo::DBusProxy::new(proxy.connection())
        .await
        .map_err(bus)?
        .get_name_owner(proxy.destination().clone())
        .await;
    match owner {
        Ok(owner) => Ok(Some(owner)),
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => Ok(None),
        Err(err) => Err(bus(err.into())),
    }
}

/// The command, number and path `ControlMedia` takes, from the words after
/// `media`, refused here when the service would refuse them.
fn media_arguments(args: &[String]) -> Result<(&str, f64, String), String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(format!("media needs a command\n\n{USAGE}"));
    };
    let value = args.get(1);
    if args.len() > 2 {
        return Err(format!("media {command} takes at most one value"));
    }
    match command {
        "seek" | "seek-to" | "volume" => {
            let value = value.ok_or_else(|| format!("media {command} needs a number"))?;
            let number = value.parse().map_err(|_| {
                format!(
                    "media {command}: `{}` is not a number",
                    value.escape_debug()
                )
            })?;
            Ok((command, number, String::new()))
        }
        "remove" => {
            let file = value.ok_or("media remove needs the file to take off the queue")?;
            // The queue holds absolute paths, as `send` gave them.
            Ok((command, 0.0, absolute(file)))
        }
        _ if value.is_some() => Err(format!("media {command} takes no value")),
        _ => Ok((command, 0.0, String::new())),
    }
    .and_then(|(command, number, path)| {
        nd_service::wire::media_command_from_args(command, number, &path)
            .map(|_| (command, number, path))
            .ok_or_else(|| format!("media {command}: not a command, or a value out of range"))
    })
}

async fn read_status(service: &ServiceProxy<'_>) -> Result<String, Failure> {
    let status = service.status().await.map_err(bus)?;
    let session = service.session().await.map_err(bus)?;
    Ok(describe(&status, &session))
}

/// The status in one line.
///
/// The service reports a shape, never a sentence: it has no locale worth
/// trusting and its clients may each have a different one.
fn describe(status: &Status, session: &Session) -> String {
    let line = match status.kind() {
        Some(StatusKind::Searching) => "searching for receivers".to_string(),
        Some(StatusKind::Found) => format!("{} receiver(s) found", status.count),
        Some(StatusKind::Empty) => "no receivers found".to_string(),
        Some(StatusKind::DiscoveryOff) => "automatic discovery is off".to_string(),
        Some(StatusKind::Connecting) => format!("connecting to {}", status.display_name),
        Some(StatusKind::Stopping) => "stopping".to_string(),
        Some(StatusKind::Sending) => "sending files".to_string(),
        Some(StatusKind::NdiRuntimeMissing) => "the NDI runtime is not installed".to_string(),
        Some(StatusKind::Error) => format!("error: {}", explain(&status.detail)),
        Some(StatusKind::Streaming) => {
            let source = match source_from_name(&session.source) {
                Some(SourceType::Monitor) => "the screen",
                Some(SourceType::Window) => "a window",
                Some(SourceType::Virtual) => "a virtual screen",
                None if session.source.is_empty() => "files",
                None => &session.source,
            };
            let mut line = format!("sharing {source} with {}", status.display_name);
            if session.width > 0 {
                line.push_str(&format!(
                    " at {}x{}, {} FPS",
                    session.width, session.height, session.fps
                ));
            }
            if status.detail == WITHOUT_SOUND {
                line.push_str(", without sound");
            }
            if session.round_trip_ms > 0 {
                line.push_str(&format!(" ({} ms away)", session.round_trip_ms));
            }
            if !session.url.is_empty() {
                line.push_str(&format!(", open {} with PIN {}", session.url, session.pin));
            }
            line
        }
        Some(StatusKind::Idle) | None => status.kind.clone(),
    };
    printable(&line)
}

fn bus(err: zbus::Error) -> Failure {
    let refused = match &err {
        zbus::Error::MethodError(_, detail, _) => detail.as_deref(),
        zbus::Error::FDO(error) => zbus::DBusError::description(error.as_ref()),
        _ => None,
    };
    Failure::Service(match refused {
        Some(reason) => format!(
            "the session service refused: {}",
            printable(explain(reason))
        ),
        None => format!(
            "the session service did not answer: {}",
            printable(&err.to_string())
        ),
    })
}

/// A refusal whose text is only a tag as a sentence, any other reason as it is.
fn explain(reason: &str) -> &str {
    let Some(refusal) = Refusal::of(reason) else {
        return reason;
    };
    match refusal {
        Refusal::UnknownReceiver => "no receiver with that id is on the network now",
        Refusal::NotCastable => "this receiver can be found, but not shared to",
        Refusal::NdiUnavailable => "NDI support could not be loaded",
        Refusal::NdiCpuUnsupported => "the NDI runtime does not support this processor",
        Refusal::WebRtcUnavailable => "GStreamer's WebRTC plugins are not installed",
        // The reason names the file and why.
        Refusal::SettingsUnreadable => reason.trim_suffix(refusal.text()).trim_suffix(": "),
        // What comes before the tag says it.
        Refusal::IdentityChanged => reason.trim_suffix(refusal.text()).trim_suffix(": "),
        Refusal::StreamRunning
        | Refusal::StoppedReading
        | Refusal::NoPlayerControls
        | Refusal::NotThePlayer
        | Refusal::NothingPlaying
        | Refusal::ScreenNeedsWindow
        | Refusal::IdentityUnanswered => reason,
    }
}

/// `text` with every control character, tab and newline included, and every
/// bidirectional override escaped: names and details come from receivers on
/// the network, and an escape sequence would drive the terminal.
fn printable(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn network_text_escaped() {
        assert_eq!(printable("Living room TV"), "Living room TV");
        assert_eq!(printable("Sala de estar \u{e9}"), "Sala de estar \u{e9}");
        assert_eq!(
            printable("TV\u{1b}]52;c;aGk=\u{7}"),
            "TV\\u{1b}]52;c;aGk=\\u{7}"
        );
        assert_eq!(printable("a\tb\nc"), "a\\u{9}b\\u{a}c");
        assert_eq!(printable("\u{9b}2J"), "\\u{9b}2J");
        assert_eq!(printable("x\u{202e}y"), "x\\u{202e}y");
    }

    #[test]
    fn status_words_match_commands() {
        let mut session = Session::idle();
        session.source = SourceType::Monitor.as_str().into();
        (session.width, session.height, session.fps) = (1920, 1080, 30);
        let status = Status::about(StatusKind::Streaming, "TV".into());
        assert_eq!(
            describe(&status, &session),
            "sharing the screen with TV at 1920x1080, 30 FPS"
        );
        let files = describe(&status, &Session::idle());
        assert_eq!(files, "sharing files with TV");
        let refused = Status::error(format!("protocol: {}", Refusal::UnknownReceiver.text()));
        assert_eq!(
            describe(&refused, &Session::idle()),
            "error: no receiver with that id is on the network now"
        );
        let unread = format!(
            "/x/settings.conf: denied: {}",
            Refusal::SettingsUnreadable.text()
        );
        assert_eq!(
            describe(&Status::error(unread), &Session::idle()),
            "error: /x/settings.conf: denied"
        );
    }

    #[test]
    fn screen_asks_for_a_monitor() {
        let source = |line| cast_arguments(&words(line)).map(|(_, source)| source);
        assert_eq!(source("tv"), Ok("monitor".into()));
        assert_eq!(source("tv screen"), Ok("monitor".into()));
        assert_eq!(source("tv screen:DP-1"), Ok("monitor:DP-1".into()));
        assert_eq!(source("tv window"), Ok("window".into()));
        assert!(source("tv screenshot").is_err());
        assert!(source("tv nonsense").is_err());
    }

    #[test]
    fn media_values_parsed_or_refused() {
        let accepted = [
            ("pause", ("pause", 0.0)),
            ("play", ("play", 0.0)),
            ("toggle-pause", ("toggle-pause", 0.0)),
            ("next", ("next", 0.0)),
            ("mute", ("mute", 0.0)),
            ("unmute", ("unmute", 0.0)),
            ("seek -10", ("seek", -10.0)),
            ("seek-to 90.5", ("seek-to", 90.5)),
            ("volume 0.4", ("volume", 0.4)),
        ];
        for (line, (command, value)) in accepted {
            let args = words(line);
            let parsed = media_arguments(&args).map(|(c, v, _)| (c, v));
            assert_eq!(parsed, Ok((command, value)), "{line}");
        }
        for line in [
            "",
            "seek abc",
            "seek",
            "seek-to",
            "volume loud",
            "pause 3",
            "seek 1 2",
            "remove",
        ] {
            assert!(media_arguments(&words(line)).is_err(), "{line:?}");
        }
    }
}
