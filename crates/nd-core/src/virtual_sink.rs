//! A virtual sound card, so a transmission can carry *chosen* audio.
//!
//! Capturing the default output's monitor sends whatever the computer is
//! playing: a notification, a private call, the video the person is watching
//! on the other screen. This module adds a second, fake output device. Anything
//! routed to it in the system's sound settings is transmitted; everything else
//! stays on the computer.
//!
//! The card is a PipeWire/PulseAudio `module-null-sink`: a sink that discards
//! what it receives and exposes a `.monitor` source carrying the same audio.
//! We load it and read its monitor.
//!
//! ## It lives as long as the service
//!
//! The module belongs to the audio server, not to this process, so nothing
//! takes it away but us: the service calls [`remove`] on its way out, and
//! [`ensure`] when it starts with the option on or a cast needs it. Routing
//! survives the removal, because the session manager remembers a stream's
//! target by the sink's name. Left loaded, the card would sit on the output
//! list of a machine that is not transmitting, discarding the sound of anyone
//! who picked it.
//!
//! Nothing here changes a default device. Adding an output is not choosing one.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::Duration;

use tokio::sync::{Mutex, MutexGuard};

use crate::{NdError, Result};

/// The sink's name in the audio server. Also the prefix of its monitor.
pub const SINK_NAME: &str = "bignetscreen";

/// The monitor source to capture from: what was routed to the card.
pub const MONITOR: &str = "bignetscreen.monitor";

/// What the person sees in their sound settings.
const DESCRIPTION: &str = "BigNetScreen";

/// `pactl` answers in milliseconds; this only bounds a server that is wedged.
const PACTL_TIMEOUT: Duration = Duration::from_secs(3);
/// How long to wait for a service on its way out to take its card with it.
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
/// The lock file, held from the first use to the end of the process: only the
/// service that holds it creates or removes the card.
static CARD: Mutex<Option<File>> = Mutex::const_new(None);

/// Takes the lock file at `path`, or `None` while another process holds it.
fn lock_file(path: &Path) -> std::io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        crate::persistence::create_private_dir(dir)?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// The right to change the card, or `None` while another service has it.
async fn own_card() -> Result<Option<MutexGuard<'static, Option<File>>>> {
    let mut card = CARD.lock().await;
    if card.is_none() {
        let path = crate::persistence::app_dir(crate::persistence::BaseDir::State)
            .ok_or_else(|| NdError::Audio("no state directory for the sound card's lock".into()))?
            .join("sound-card.lock");
        *card = lock_file(&path)
            .map_err(|err| NdError::Audio(format!("could not lock {}: {err}", path.display())))?;
    }
    Ok(card.is_some().then_some(card))
}

async fn pactl(args: &[&str]) -> Result<String> {
    let output = tokio::time::timeout(
        PACTL_TIMEOUT,
        tokio::process::Command::new("pactl")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| NdError::Audio("the sound server did not answer `pactl`".into()))?
    .map_err(|e| NdError::Audio(format!("could not run `pactl`: {e}")))?;

    if !output.status.success() {
        return Err(NdError::Audio(format!(
            "`pactl {}` failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The index of the module backing our card, if it is loaded.
///
/// Matched on the arguments rather than on the module name: `module-null-sink`
/// is what a dozen other programs use for their own cards, and unloading by
/// name would take theirs down with ours.
async fn module_index() -> Result<Option<u32>> {
    let listing = pactl(&["list", "modules", "short"]).await?;
    Ok(listing.lines().find_map(|line| {
        let mut fields = line.split('\t');
        let index = fields.next()?;
        if fields.next()? != "module-null-sink" {
            return None;
        }
        fields
            .next()?
            .split_whitespace()
            .any(|argument| argument == format!("sink_name={SINK_NAME}"))
            .then(|| index.parse().ok())
            .flatten()
    }))
}

/// Whether the card is there right now.
///
/// # Errors
///
/// [`NdError::Audio`] when the sound server does not answer.
pub async fn exists() -> Result<bool> {
    Ok(module_index().await?.is_some())
}

/// Makes sure the card exists, waiting for another service to let go of it.
///
/// # Errors
///
/// [`NdError::Audio`] when the sound server does not answer or refuses the
/// card, or another service keeps it.
pub async fn ensure() -> Result<()> {
    let deadline = tokio::time::Instant::now() + HANDOVER_TIMEOUT;
    while !ensure_if_free().await? {
        if tokio::time::Instant::now() >= deadline {
            return Err(NdError::Audio(
                "another BigNetScreen service has the sound card".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Makes sure the card exists, or answers `false` at once while another service
/// has it. Doing it twice is not an error.
///
/// # Errors
///
/// [`NdError::Audio`] when the sound server does not answer or refuses the
/// card.
pub async fn ensure_if_free() -> Result<bool> {
    let Some(_card) = own_card().await? else {
        return Ok(false);
    };
    if exists().await? {
        return Ok(true);
    }
    // The quotes are part of the value `pactl` parses, not shell syntax: it
    // joins its arguments with spaces, so the property list needs its own.
    // `biglinux.output.destination` asks BigDesktop's audio applet to list the
    // card as an output a person chooses; it folds other virtual sinks away.
    pactl(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={SINK_NAME}"),
        &format!(
            "sink_properties='device.description=\"{DESCRIPTION}\" \
             biglinux.output.destination=true'"
        ),
    ])
    .await?;
    tracing::info!(sink = SINK_NAME, "virtual sound card created");
    Ok(true)
}

/// Removes the card. Removing one that is not there, or that another service
/// has taken over, is not an error.
///
/// # Errors
///
/// [`NdError::Audio`] when the sound server does not answer or refuses the
/// removal.
pub async fn remove() -> Result<()> {
    let Some(_card) = own_card().await? else {
        return Ok(());
    };
    let Some(index) = module_index().await? else {
        return Ok(());
    };
    pactl(&["unload-module", &index.to_string()]).await?;
    tracing::info!(sink = SINK_NAME, "virtual sound card removed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_has_one_service() {
        let path = std::env::temp_dir()
            .join(format!("nd-card-{}", std::process::id()))
            .join("sound-card.lock");
        let leaving = lock_file(&path).unwrap();
        assert!(leaving.is_some());
        assert!(lock_file(&path).unwrap().is_none());
        drop(leaving);
        assert!(lock_file(&path).unwrap().is_some());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Only meaningful against a running sound server, so it is not part of the
    /// ordinary gate. `cargo test -p nd-core -- --ignored virtual_sound_card`
    #[tokio::test]
    #[ignore = "needs a running PipeWire"]
    async fn virtual_sound_card_lifecycle() {
        let was_there = exists().await.unwrap();
        ensure().await.expect("create");
        assert!(exists().await.unwrap(), "created but not found");
        // Idempotent: a second call must not load a second module.
        ensure().await.expect("create again");
        let listing = pactl(&["list", "modules", "short"]).await.unwrap();
        let ours = listing
            .lines()
            .filter(|l| l.contains(&format!("sink_name={SINK_NAME}")))
            .count();
        assert_eq!(ours, 1, "a second call loaded a second card");

        remove().await.expect("remove");
        assert!(!exists().await.unwrap(), "removed but still found");
        remove().await.expect("removing twice is not an error");

        ensure().await.expect("create once more");
        let sinks = pactl(&["list", "sinks"]).await.unwrap();
        let ours = sinks
            .split("\n\n")
            .find(|sink| sink.contains(&format!("node.name = \"{SINK_NAME}\"")))
            .unwrap_or_default()
            .to_owned();
        if !was_there {
            remove()
                .await
                .expect("leave the machine without the card it did not have");
        }
        for property in [
            format!("device.description = \"{DESCRIPTION}\""),
            "biglinux.output.destination = \"true\"".to_owned(),
        ] {
            assert!(ours.contains(&property), "{property} missing from {ours:?}");
        }
    }
}
