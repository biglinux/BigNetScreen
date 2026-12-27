//! Keeping the computer awake while something is shared.
//!
//! The desktop's portal is asked: it is there under Flatpak too, and a service
//! that dies takes its request with it.

use ashpd::desktop::Request;
use ashpd::desktop::inhibit::{InhibitFlags, InhibitOptions, InhibitProxy};
use tokio::sync::watch;

use crate::engine::Snapshot;

/// Asks the desktop to hold off what would end each share, until the engine
/// behind `snapshots` stops. A refusal is logged and the share goes on.
pub async fn keep_awake(mut snapshots: watch::Receiver<Snapshot>) {
    let mut held = Vec::new();
    let mut asked = InhibitFlags::empty();
    while let Ok(wanted) = snapshots
        .wait_for(|snapshot| held_off(snapshot) != asked)
        .await
        .map(|snapshot| held_off(&snapshot))
    {
        asked = wanted;
        for request in held.drain(..) {
            release(request).await;
        }
        // One request each: a desktop refuses whole the one it cannot grant whole.
        for flag in wanted {
            held.extend(inhibit(flag).await);
        }
    }
}

/// What must not happen to the computer during `snapshot`.
///
/// A screen that turns off or locks is no longer worth sharing; files play on
/// behind it, and only a suspended computer stops sending them.
fn held_off(snapshot: &Snapshot) -> InhibitFlags {
    if snapshot.media.active {
        InhibitFlags::SUSPEND
    } else if snapshot.session.is_idle() {
        InhibitFlags::empty()
    } else {
        InhibitFlags::SUSPEND | InhibitFlags::IDLE
    }
}

async fn inhibit(flag: InhibitFlags) -> Option<Request<()>> {
    // The desktop shows the reason to the person, whose language the service
    // does not know: the program's name reads the same in all of them.
    let options = InhibitOptions::default().set_reason("BigNetScreen");
    let granted = async {
        let request = InhibitProxy::new()
            .await?
            .inhibit(None, flag, options)
            .await?;
        request.response()?;
        Ok::<_, ashpd::Error>(request)
    };
    granted
        .await
        .inspect(|_| tracing::info!(?flag, "held off for this share"))
        .inspect_err(|err| tracing::warn!(?flag, %err, "the desktop does not hold this off"))
        .ok()
}

async fn release(request: Request<()>) {
    match request.close().await {
        Ok(()) => tracing::info!("no longer held off"),
        Err(err) => tracing::warn!(%err, "could not stop holding off"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Media, Session};
    use nd_core::settings::Settings;

    #[test]
    fn screen_stays_on_only_when_it_is_shared() {
        let mut snapshot = Snapshot::initial(Settings::default());
        assert_eq!(held_off(&snapshot), InhibitFlags::empty());

        snapshot.session = Session {
            id: "tv".into(),
            ..Session::idle()
        };
        assert_eq!(
            held_off(&snapshot),
            InhibitFlags::SUSPEND | InhibitFlags::IDLE
        );

        // A film decoded here has a session as well.
        snapshot.media = Media {
            active: true,
            ..Media::idle()
        };
        assert_eq!(held_off(&snapshot), InhibitFlags::SUSPEND);
        snapshot.session = Session::idle();
        assert_eq!(held_off(&snapshot), InhibitFlags::SUSPEND);
    }
}
