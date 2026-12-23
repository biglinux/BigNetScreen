//! The session service.
//!
//! Started by D-Bus when a client asks for it, and gone again a few minutes
//! after the last thing it was doing finished. Run it by hand to watch it
//! work; `--foreground` only changes whether it exits when idle.

use futures::StreamExt;
use nd_service::dbus::{CALL_ON_ITS_WAY, Calls, idle_after};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

const USAGE: &str = "\
Usage: bignetscreend [--foreground]

The BigNetScreen session service. D-Bus starts it when a client asks.

  --foreground  stay running when idle instead of exiting
  -h, --help    show this help
  -V, --version show the version";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Invocation {
    Serve { foreground: bool },
    Help,
    Version,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Invocation, String> {
    let mut foreground = false;
    for arg in args {
        match arg.as_str() {
            "--foreground" => foreground = true,
            "-h" | "--help" => return Ok(Invocation::Help),
            "-V" | "--version" => return Ok(Invocation::Version),
            other => return Err(format!("unknown argument `{}`", other.escape_debug())),
        }
    }
    Ok(Invocation::Serve { foreground })
}

/// How long to stay after the last session ends.
///
/// Long enough that closing a window and opening it again does not pay for a
/// fresh start; short enough that a forgotten service is not a resident cost.
const IDLE_GRACE: Duration = Duration::from_secs(180);

/// How long the process waits, once done, for files still being read: a read
/// from a network folder that went away never ends.
const READS_GRACE: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    let foreground = match parse(
        std::env::args_os()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned()),
    ) {
        Ok(Invocation::Serve { foreground }) => foreground,
        Ok(Invocation::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Invocation::Version) => {
            println!("bignetscreend {}", nd_service::VERSION);
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("bignetscreend: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let served = tokio::runtime::Runtime::new()
        .map_err(Into::into)
        .and_then(|runtime| {
            let served = runtime.block_on(serve(foreground));
            runtime.shutdown_timeout(READS_GRACE);
            served
        });
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bignetscreend: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(foreground: bool) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    // Useful in a bug report, and cheap: which encoder this machine will use.
    let driver = nd_core::pipeline::GpuDriver::detect();
    match nd_core::pipeline::best_encoder(driver, nd_core::pipeline::Acceleration::preferred()) {
        Ok(encoder) => tracing::info!(?driver, ?encoder, "video encoding"),
        Err(err) => tracing::error!(?driver, %err, "no H.264 encoder available"),
    }

    let engine = nd_service::engine::start();
    let connection = nd_service::dbus::serve(engine.clone()).await?;
    tracing::info!(name = nd_service::BUS_NAME, "session service ready");

    serve_until_over(&engine, &connection, foreground).await?;
    let mut snapshots = engine.subscribe();
    let _ = engine.send(nd_service::engine::Command::Shutdown).await;
    // Keep Tokio alive until the engine's session owners finish STOP/CLOSE.
    while snapshots.changed().await.is_ok() {}
    Ok(())
}

/// Returns once the service is to end: idle, asked to stop, or replaced.
async fn serve_until_over(
    engine: &nd_service::engine::Handle,
    connection: &zbus::Connection,
    foreground: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut calls = Calls::on(connection);
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let mut name_lost = bus.receive_name_lost().await?;
    // Being asked to stop (the session ending, the service manager, Ctrl+C) goes
    // through the same shutdown as going idle; SIGTERM's default action would
    // skip it, and with it the removal of the virtual sound card.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    loop {
        tokio::select! {
            () = calls.follow() => {
                tracing::info!("session bus disconnected; stopping the service");
                return Ok(());
            }
            // A service started later takes the name over; this one would
            // otherwise keep its sessions with no client able to reach it.
            Some(_) = name_lost.next() => {
                let owner = bus.get_name_owner(nd_service::BUS_NAME.try_into()?).await;
                // It is also told of the name this service gave up and took back.
                if owner.ok().as_ref() != connection.unique_name() {
                    tracing::info!("another service took the bus name over; stopping this one");
                    return Ok(());
                }
            }
            _ = terminate.recv() => {
                tracing::info!("asked to stop; stopping the service");
                return Ok(());
            }
            _ = interrupt.recv() => {
                tracing::info!("interrupted; stopping the service");
                return Ok(());
            }
            () = idle_after(engine.subscribe(), IDLE_GRACE), if !foreground => {
                let now = Instant::now();
                // The call that asked for a restart is no reason to stay.
                let since = if engine.snapshot().restart_requested {
                    now
                } else {
                    now.checked_sub(CALL_ON_ITS_WAY).unwrap_or(now)
                };
                match calls.release_name(connection, since).await {
                    Ok(false) => tracing::info!("called while leaving; staying"),
                    Ok(true) => {
                        tracing::info!("idle; exiting until something asks again");
                        return Ok(());
                    }
                    Err(err) => {
                        tracing::warn!(%err, "could not release the bus name");
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Invocation, String> {
        parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn arguments_parsed_or_refused() {
        assert_eq!(parsed(&[]), Ok(Invocation::Serve { foreground: false }));
        assert_eq!(
            parsed(&["--foreground"]),
            Ok(Invocation::Serve { foreground: true })
        );
        assert_eq!(parsed(&["--help"]), Ok(Invocation::Help));
        assert_eq!(parsed(&["-h"]), Ok(Invocation::Help));
        assert_eq!(parsed(&["--version"]), Ok(Invocation::Version));
        assert_eq!(parsed(&["-V"]), Ok(Invocation::Version));
        for refused in [&["--forground"][..], &["serve"], &["--foreground", "-x"]] {
            assert!(parsed(refused).is_err(), "{refused:?}");
        }
    }
}
